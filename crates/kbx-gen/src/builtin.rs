//! The built-in search engine: BM25 and vectors over the vault's sections, kept
//! in `.kbx/search-index.sqlite`. See `docs/search-engine.md`.
//!
//! Rows are keyed by `sections.text_hash`, so a section is embedded when its
//! text is new and never again, however often its note is edited elsewhere.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use kbx_core::Graph;
use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::warn;

use crate::cache::hex;
use crate::embed::{EmbedError, Embedder};
use crate::search::{Hit, Query, Search, SearchError};

/// How long SQLite waits on a concurrent writer before returning `SQLITE_BUSY`.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Bumped when a row's meaning changes. A file of any other version is rebuilt.
const VERSION: i64 = 1;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS texts (id INTEGER PRIMARY KEY, text_hash TEXT NOT NULL UNIQUE,
    vector BLOB);
CREATE VIRTUAL TABLE IF NOT EXISTS terms USING fts5(text, tokenize = 'porter unicode61');
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
";

/// Sections embedded per transaction, so that stopping loses only this many.
const EMBED_BATCH: usize = 64;
/// Smaller batch size used when embedding under a short interactive/background
/// deadline (`<= 2s`) so slices stop promptly without blocking queued searches.
const EMBED_BATCH_SHORT: usize = 8;
/// Medium batch size used when embedding under a moderate deadline (`<= 5s`).
const EMBED_BATCH_MEDIUM: usize = 16;

fn embed_batch_size(deadline: Option<Instant>, now: Instant) -> usize {
    let Some(limit) = deadline else {
        return EMBED_BATCH;
    };
    let remaining = limit.saturating_duration_since(now);
    if remaining <= Duration::from_secs(2) {
        EMBED_BATCH_SHORT
    } else if remaining <= Duration::from_secs(5) {
        EMBED_BATCH_MEDIUM
    } else {
        EMBED_BATCH
    }
}

/// Rows taken from each ranking before they're fused.
const POOL: usize = 200;

/// Words of a query kept for BM25: each one costs time.
const QUERY_TERMS: usize = 32;

/// The usual constant of reciprocal rank fusion.
const FUSION_K: f64 = 60.0;

/// Rough character-to-token ratio for English markdown.
const CHARS_PER_TOKEN: f64 = 4.0;
const MIN_EST_TOKENS: f64 = 16.0;
const MAX_EST_TOKENS: f64 = 512.0;

/// Calibrated token-work units per second on CPU with Accelerate:
/// linear projection/FFN cost (`t`) plus quadratic attention (`t^2 / 512`).
/// Matches ~70–85 sections/s on short (~64-token) notes and ~24 sections/s on
/// multi-paragraph real notes (avg ~180 tokens, p99 512 tokens).
const WORK_UNITS_PER_SECOND: f64 = 6_500.0;

/// What [`SearchIndex::sync`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Synced {
    /// Texts added to the BM25 index.
    pub added: usize,
    /// Texts dropped, no section saying them any more.
    pub removed: usize,
    /// Texts embedded.
    pub embedded: usize,
    /// Texts still without a vector.
    pub unembedded: usize,
}

/// What mode [`BuiltinSearch::search_rich`] uses.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchMode {
    /// Keyword BM25 + phrase/AND + title/path/heading boost (zero model load).
    #[default]
    Keyword,
    /// Adaptive keyword-first + semantic hybrid: stays in fast keyword mode
    /// when vectors/model are absent or an exact/identifier query already has
    /// lexical hits, and blends local embeddings automatically on conceptual
    /// and multi-word queries once vectors exist (never triggers a download).
    Auto,
    /// Combines keyword signals with semantic vector similarity whenever
    /// vectors and a local embedder are available (falls back to keyword
    /// otherwise), pinning exact lexical/title matches.
    Hybrid,
}

/// Filters and ranking options for [`BuiltinSearch::search_rich`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchOptions {
    /// Maximum hits to return (default 10).
    pub limit: usize,
    /// Optional vault-relative path prefix filter (e.g. `"docs"` or `"specs/auth"`).
    pub path_prefix: Option<String>,
    /// Optional ontology class filter (case-insensitive).
    pub class: Option<String>,
    /// Optional top-level scope filter.
    pub scope: Option<String>,
    /// Keyword-first or hybrid ranking.
    pub mode: SearchMode,
}

impl Default for SearchOptions {
    fn default() -> SearchOptions {
        SearchOptions {
            limit: 10,
            path_prefix: None,
            class: None,
            scope: None,
            mode: SearchMode::Keyword,
        }
    }
}

/// One rich search result with path, title, class, section lines, snippet, and score.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RichHit {
    pub note_id: String,
    pub path: String,
    pub title: String,
    #[serde(rename = "type")]
    pub class: String,
    pub section: String,
    pub heading_path: String,
    pub line_start: usize,
    pub line_end: usize,
    pub snippet: String,
    pub score: f64,
}

/// Statistics describing the loaded [`BuiltinSearch`] index.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchStats {
    pub total_notes: usize,
    pub embedded_sections: usize,
    pub total_sections: usize,
}

/// Note metadata cached in [`BuiltinSearch`] for filtering and title/path boosts.
struct NoteMeta {
    path: String,
    class: String,
    title: String,
    scope: Option<String>,
    aliases: Vec<String>,
    first_section: Option<String>,
}

/// Section metadata cached in [`BuiltinSearch`] for line ranges, heading boost,
/// and snippet lookup.
struct SectionMeta {
    heading_path: String,
    start_line: usize,
    end_line: usize,
    text_id: Option<i64>,
}

/// Where a section is.
struct Place {
    note: String,
    key: String,
    path: String,
    /// The `content_hash` of the file as the graph read it.
    file_hash: String,
    heading_path: String,
    start: usize,
    end: usize,
    text_hash: String,
}

/// The index file, which like every index can be deleted at any time.
#[derive(Debug)]
pub struct SearchIndex {
    connection: Connection,
}

impl SearchIndex {
    /// Opens the index at `path`. A corrupt or non-SQLite file is replaced;
    /// transient errors such as `SQLITE_BUSY` or permission errors are
    /// propagated so concurrent processes never wipe existing embeddings.
    pub fn open(path: &Path) -> rusqlite::Result<SearchIndex> {
        let connection = match prepare(path) {
            Ok(connection) => connection,
            Err(error) if is_corrupt(&error) => {
                warn!(
                    "{}: {error}; rebuilding corrupt search index",
                    path.display()
                );
                remove_sqlite_files(path);
                prepare(path)?
            }
            Err(error) => return Err(error),
        };
        Ok(SearchIndex { connection })
    }

    /// Opens the index without changing it, if there's a usable one.
    pub fn open_read_only(path: &Path) -> Option<SearchIndex> {
        let connection =
            Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
        let _ = connection.busy_timeout(BUSY_TIMEOUT);
        let version = connection.query_row("PRAGMA user_version", [], |row| row.get(0));
        (version.ok() == Some(VERSION)).then_some(SearchIndex { connection })
    }

    /// How many texts have a vector from the model `model`, and how many
    /// there are, so that the difference is what
    /// [`sync`](SearchIndex::sync) has to embed.
    pub fn vectors(&self, model: &str) -> rusqlite::Result<(usize, usize)> {
        let count = |query: &str| -> rusqlite::Result<usize> {
            let count: i64 = self.connection.query_row(query, [], |row| row.get(0))?;
            Ok(count as usize)
        };
        let total = count("SELECT count(*) FROM texts")?;
        let embedded = match self.stored_model()?.as_deref() == Some(model) {
            true => count("SELECT count(*) FROM texts WHERE vector IS NOT NULL")?,
            false => 0,
        };
        Ok((embedded, total))
    }

    /// Estimated seconds to embed all sections currently lacking a vector for
    /// `model`, weighted by each section's text length (capped at 512 tokens).
    pub fn unembedded_seconds(&self, model: &str) -> rusqlite::Result<f64> {
        let query = match self.stored_model()?.as_deref() == Some(model) {
            true => {
                "SELECT length(terms.text) FROM texts JOIN terms ON terms.rowid = texts.id
                 WHERE texts.vector IS NULL"
            }
            false => "SELECT length(text) FROM terms",
        };
        let mut statement = self.connection.prepare(query)?;
        let mut rows = statement.query([])?;
        let mut work = 0.0;
        while let Some(row) = rows.next()? {
            let len: i64 = row.get(0)?;
            work += section_work(len.max(0) as usize);
        }
        Ok(work / WORK_UNITS_PER_SECOND)
    }

    /// Brings the index up to the graph. `embedder`'s vectors are kept next to
    /// the text, and those of another model are dropped first, so with none
    /// the keyword half is still up to date. `progress` hears `(done, total)`.
    pub fn sync(
        &self,
        g: &Graph,
        vault: &Path,
        embedder: Option<&dyn Embedder>,
        progress: &mut dyn FnMut(usize, usize),
    ) -> Result<Synced, SyncError> {
        self.sync_with_deadline(g, vault, embedder, None, progress)
    }

    /// As [`sync`](SearchIndex::sync), stopping cleanly between committed
    /// `EMBED_BATCH`-sized batches once `deadline` is reached so incremental
    /// embedding keeps all completed batches without losing work.
    pub fn sync_with_deadline(
        &self,
        g: &Graph,
        vault: &Path,
        embedder: Option<&dyn Embedder>,
        deadline: Option<Instant>,
        progress: &mut dyn FnMut(usize, usize),
    ) -> Result<Synced, SyncError> {
        let places = places(g)?;
        let (added, removed) = self.sync_texts(vault, &places)?;
        let mut synced = Synced {
            added,
            removed,
            ..Synced::default()
        };
        if let Some(embedder) = embedder {
            if self.stored_model()?.as_deref() != Some(embedder.id()) {
                let transaction = self.connection.unchecked_transaction()?;
                transaction.execute("UPDATE texts SET vector = NULL", [])?;
                transaction.execute(
                    "INSERT OR REPLACE INTO meta (key, value) VALUES ('model', ?)",
                    [embedder.id()],
                )?;
                transaction.commit()?;
            }
            synced.embedded = self.embed_missing(embedder, deadline, progress)?;
        }
        let count = "SELECT count(*) FROM texts WHERE vector IS NULL";
        let unembedded: i64 = self.connection.query_row(count, [], |row| row.get(0))?;
        synced.unembedded = unembedded as usize;
        Ok(synced)
    }

    fn stored_model(&self) -> rusqlite::Result<Option<String>> {
        let query = "SELECT value FROM meta WHERE key = 'model'";
        self.connection
            .query_row(query, [], |row| row.get(0))
            .optional()
    }

    /// Adds the texts of new sections and drops those nothing says any more.
    /// Each file is read once, however many of its sections changed. One
    /// edited since `kbx index` waits for the next: its lines no longer say
    /// what the graph's hashes do, and a row under the wrong hash would stay.
    fn sync_texts(&self, vault: &Path, places: &[Place]) -> Result<(usize, usize), SyncError> {
        let mut statement = self.connection.prepare("SELECT text_hash, id FROM texts")?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        let stored: HashMap<String, i64> = rows.collect::<rusqlite::Result<_>>()?;
        let wanted: HashSet<&str> = places.iter().map(|p| p.text_hash.as_str()).collect();

        let transaction = self.connection.unchecked_transaction()?;
        let mut removed = 0;
        for (hash, id) in &stored {
            if !wanted.contains(hash.as_str()) {
                transaction.execute("DELETE FROM texts WHERE id = ?", [id])?;
                transaction.execute("DELETE FROM terms WHERE rowid = ?", [id])?;
                removed += 1;
            }
        }

        let mut by_file: HashMap<&str, Vec<&Place>> = HashMap::new();
        let mut seen = HashSet::new();
        for place in places {
            if !stored.contains_key(&place.text_hash) && seen.insert(&place.text_hash) {
                by_file.entry(&place.path).or_default().push(place);
            }
        }
        let mut added = 0;
        for (file, sections) in by_file {
            let path = vault.join(file);
            let src = match fs::read_to_string(&path) {
                Ok(src) => src,
                Err(error) => {
                    warn!("{}: {error}", path.display());
                    continue;
                }
            };
            if hex(&Sha256::digest(&src)) != sections[0].file_hash {
                warn!("{}: changed since `kbx index`, left out", path.display());
                continue;
            }
            let lines: Vec<&str> = src.lines().collect();
            for place in sections {
                let text = section_text(&lines, place.start, place.end);
                transaction.execute(
                    "INSERT INTO texts (text_hash) VALUES (?)",
                    [&place.text_hash],
                )?;
                let id = transaction.last_insert_rowid();
                transaction.execute(
                    "INSERT INTO terms (rowid, text) VALUES (?, ?)",
                    params![id, text],
                )?;
                added += 1;
            }
        }
        transaction.commit()?;
        Ok((added, removed))
    }

    /// Longest last, so that a batch's texts are about the same length, which
    /// is what padding costs. Only row ids are held in memory; texts are read
    /// one `EMBED_BATCH` at a time and each batch is committed so stopping
    /// keeps the work.
    fn embed_missing(
        &self,
        embedder: &dyn Embedder,
        deadline: Option<Instant>,
        progress: &mut dyn FnMut(usize, usize),
    ) -> Result<usize, SyncError> {
        if deadline.is_some_and(|limit| Instant::now() >= limit) {
            return Ok(0);
        }
        let missing_ids: Vec<i64> = {
            let mut statement = self.connection.prepare(
                "SELECT texts.id FROM texts JOIN terms ON terms.rowid = texts.id
                 WHERE texts.vector IS NULL ORDER BY length(terms.text), texts.id",
            )?;
            let rows = statement.query_map([], |row| row.get(0))?;
            rows.collect::<rusqlite::Result<_>>()?
        };

        let batch_size = embed_batch_size(deadline, Instant::now());
        let mut done = 0;
        let mut batch_texts: Vec<String> = Vec::with_capacity(batch_size);
        for ids in missing_ids.chunks(batch_size) {
            if done > 0 && deadline.is_some_and(|limit| Instant::now() >= limit) {
                break;
            }
            batch_texts.clear();
            {
                let mut fetch = self
                    .connection
                    .prepare_cached("SELECT text FROM terms WHERE rowid = ?")?;
                for &id in ids {
                    let text: String = fetch.query_row([id], |row| row.get(0))?;
                    batch_texts.push(text);
                }
            }
            let refs: Vec<&str> = batch_texts.iter().map(String::as_str).collect();
            let vectors = embedder.embed(&refs)?;
            let transaction = self.connection.unchecked_transaction()?;
            for (&id, vector) in ids.iter().zip(&vectors) {
                transaction.execute(
                    "UPDATE texts SET vector = ? WHERE id = ?",
                    params![bytes(vector), id],
                )?;
            }
            transaction.commit()?;
            done += ids.len();
            progress(done, missing_ids.len());
            if deadline.is_some_and(|limit| Instant::now() >= limit) {
                break;
            }
        }
        Ok(done)
    }

    /// A [`Search`] over the index as it is. `embedder` is only for free text:
    /// a note's neighbours come from the vectors stored here.
    pub fn searcher(
        self,
        g: &Graph,
        embedder: Option<Box<dyn Embedder>>,
    ) -> rusqlite::Result<BuiltinSearch> {
        let mut ids = HashMap::new();
        let mut vectors = Vec::new();
        let mut rows_of: Vec<i64> = Vec::new();
        let mut width = 0;
        {
            let mut statement = self
                .connection
                .prepare("SELECT id, text_hash, vector FROM texts")?;
            let rows =
                statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
            for row in rows {
                let (id, hash, vector): (i64, String, Option<Vec<u8>>) = row?;
                ids.insert(hash, id);
                if let Some(vector) = vector {
                    let vector = floats(&vector);
                    width = vector.len();
                    vectors.extend(vector);
                    rows_of.push(id);
                }
            }
        }

        let mut sections: HashMap<i64, Vec<(String, String)>> = HashMap::new();
        let mut notes: HashMap<String, Vec<i64>> = HashMap::new();
        let mut section_meta: HashMap<(String, String), SectionMeta> = HashMap::new();
        let mut note_meta = load_note_meta(g)?;
        let all_places = places(g)?;
        let total_sections = all_places.len();
        for place in all_places {
            let text_id = ids.get(&place.text_hash).copied();
            if let Some(meta) = note_meta.get_mut(&place.note)
                && meta.first_section.is_none()
            {
                meta.first_section = Some(place.key.clone());
            }
            section_meta.insert(
                (place.note.clone(), place.key.clone()),
                SectionMeta {
                    heading_path: place.heading_path,
                    start_line: place.start,
                    end_line: place.end,
                    text_id,
                },
            );
            if let Some(id) = text_id {
                sections
                    .entry(id)
                    .or_default()
                    .push((place.note.clone(), place.key));
                notes.entry(place.note).or_default().push(id);
            }
        }
        let row_of = rows_of
            .iter()
            .enumerate()
            .map(|(row, &id)| (id, row))
            .collect();
        Ok(BuiltinSearch {
            connection: self.connection,
            sections,
            notes,
            note_meta,
            section_meta,
            total_sections,
            vectors,
            width,
            rows_of,
            row_of,
            embedder,
        })
    }
}

fn is_corrupt(error: &rusqlite::Error) -> bool {
    matches!(
        error.sqlite_error_code(),
        Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
    )
}

fn remove_sqlite_files(path: &Path) {
    let _ = fs::remove_file(path);
    for suffix in ["-wal", "-shm"] {
        let mut sidecar = path.as_os_str().to_os_string();
        sidecar.push(suffix);
        let _ = fs::remove_file(sidecar);
    }
}

fn prepare(path: &Path) -> rusqlite::Result<Connection> {
    let connection = Connection::open(path)?;
    connection.busy_timeout(BUSY_TIMEOUT)?;
    let version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version != VERSION {
        connection.pragma_update(None, "journal_mode", "WAL")?;
        connection.execute_batch(
            "DROP TABLE IF EXISTS texts; DROP TABLE IF EXISTS terms; DROP TABLE IF EXISTS meta;",
        )?;
        connection.execute_batch(SCHEMA)?;
        connection.pragma_update(None, "user_version", VERSION)?;
    } else {
        let mode: String = connection.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            connection.pragma_update(None, "journal_mode", "WAL")?;
        }
    }
    Ok(connection)
}

/// Why the index couldn't be brought up to date.
#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    /// A database failed.
    #[error("database: {0}")]
    Database(#[from] rusqlite::Error),
    /// The model failed.
    #[error(transparent)]
    Embed(#[from] EmbedError),
}

fn places(g: &Graph) -> rusqlite::Result<Vec<Place>> {
    let mut statement = g.connection().prepare(
        "SELECT sections.id, sections.key, files.path, files.content_hash, sections.heading_path,
                sections.start_line, sections.end_line, sections.text_hash
         FROM sections JOIN files ON files.id = sections.id
         ORDER BY sections.id, sections.start_line",
    )?;
    let rows = statement.query_map([], |row| {
        Ok(Place {
            note: row.get(0)?,
            key: row.get(1)?,
            path: row.get(2)?,
            file_hash: row.get(3)?,
            heading_path: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
            start: row.get::<_, i64>(5)? as usize,
            end: row.get::<_, i64>(6)? as usize,
            text_hash: row.get(7)?,
        })
    })?;
    rows.collect()
}

fn load_note_meta(g: &Graph) -> rusqlite::Result<HashMap<String, NoteMeta>> {
    let mut map = HashMap::new();
    let mut stmt = g
        .connection()
        .prepare("SELECT id, path, type, title, scope FROM files")?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            NoteMeta {
                path: row.get(1)?,
                class: row.get(2)?,
                title: row.get(3)?,
                scope: row.get(4)?,
                aliases: Vec::new(),
                first_section: None,
            },
        ))
    })?;
    for row in rows {
        let (id, meta) = row?;
        map.insert(id, meta);
    }
    let mut alias_stmt = g.connection().prepare("SELECT id, alias FROM aliases")?;
    let alias_rows = alias_stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    for row in alias_rows {
        let (id, alias) = row?;
        if let Some(meta) = map.get_mut(&id) {
            meta.aliases.push(alias);
        }
    }
    Ok(map)
}

/// Lines `start` to `end`, 1-based and inclusive, as one line.
fn section_text(lines: &[&str], start: usize, end: usize) -> String {
    let end = end.min(lines.len());
    let section = lines.get(start.saturating_sub(1)..end).unwrap_or_default();
    let words = section.iter().flat_map(|line| line.split_whitespace());
    words.collect::<Vec<_>>().join(" ")
}

fn bytes(vector: &[f32]) -> Vec<u8> {
    vector.iter().flat_map(|x| x.to_le_bytes()).collect()
}

fn floats(bytes: &[u8]) -> Vec<f32> {
    let (chunks, _) = bytes.as_chunks::<4>();
    chunks.iter().map(|c| f32::from_le_bytes(*c)).collect()
}

/// A BM25 query matching any of `text`'s words. If there are too many the
/// longest stay, as a long word tends to be a rare one, and a rare one says the
/// most. Quoting keeps FTS5 from reading a word as its query syntax.
fn match_query(text: &str) -> Option<String> {
    let lower = text.to_lowercase();
    let words = lower.split(|c: char| !c.is_alphanumeric());
    let mut words: Vec<&str> = words.filter(|word| word.chars().count() > 1).collect();
    words.sort_unstable();
    words.dedup();
    words.sort_by_key(|word| std::cmp::Reverse(word.chars().count()));
    words.truncate(QUERY_TERMS);
    let quoted: Vec<String> = words.iter().map(|word| format!("\"{word}\"")).collect();
    (!quoted.is_empty()).then(|| quoted.join(" OR "))
}

/// A [`Search`] over a [`SearchIndex`], with the vectors in memory: a search
/// reads them all, which at this size takes milliseconds.
pub struct BuiltinSearch {
    connection: Connection,
    /// Each text's sections, as `(note, key)`.
    sections: HashMap<i64, Vec<(String, String)>>,
    /// Each note's texts.
    notes: HashMap<String, Vec<i64>>,
    /// Note metadata for filtering, title/path boosts, and rich hits.
    note_meta: HashMap<String, NoteMeta>,
    /// Section metadata keyed by `(note_id, section_key)`.
    section_meta: HashMap<(String, String), SectionMeta>,
    total_sections: usize,
    /// Every vector, one after another.
    vectors: Vec<f32>,
    width: usize,
    /// The text of each vector.
    rows_of: Vec<i64>,
    /// The vector of each text.
    row_of: HashMap<i64, usize>,
    embedder: Option<Box<dyn Embedder>>,
}

impl BuiltinSearch {
    /// Whether this loaded search index holds at least one embedding vector.
    pub fn has_vectors(&self) -> bool {
        !self.rows_of.is_empty() && self.width > 0
    }

    /// Summary counts of notes and embedded/total sections.
    pub fn stats(&self) -> SearchStats {
        SearchStats {
            total_notes: self.note_meta.len(),
            embedded_sections: self.rows_of.len(),
            total_sections: self.total_sections,
        }
    }

    /// SQLite `PRAGMA data_version` of the open `search-index.sqlite` handle,
    /// allowing resident servers to detect concurrent updates without reloading.
    pub fn data_version(&self) -> rusqlite::Result<i64> {
        self.connection
            .query_row("PRAGMA data_version", [], |row| row.get(0))
    }

    /// Whether `query` looks like an exact phrase or code/symbol identifier
    /// (quoted phrase, `snake_case`, `CamelCase`, or short dotted/slashed/flag
    /// token), used by [`SearchMode::Auto`] and exact-match pinning.
    pub fn is_exact_query(query: &str) -> bool {
        parse_user_query(query).is_exact_or_identifier()
    }

    fn is_note_eligible(&self, note_id: &str, options: &SearchOptions) -> bool {
        let Some(meta) = self.note_meta.get(note_id) else {
            return false;
        };
        if let Some(prefix) = &options.path_prefix {
            let norm = prefix.trim().trim_start_matches("./").trim_end_matches('/');
            if !norm.is_empty()
                && !meta
                    .path
                    .strip_prefix(norm)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
                && !meta.path.starts_with(norm)
            {
                return false;
            }
        }
        if let Some(class) = &options.class
            && !meta.class.eq_ignore_ascii_case(class.trim())
        {
            return false;
        }
        if let Some(scope) = &options.scope {
            let wanted = scope.trim().trim_matches('/');
            let matches_scope = meta
                .scope
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case(wanted))
                || meta
                    .path
                    .strip_prefix(wanted)
                    .is_some_and(|rest| rest.starts_with('/'));
            if !matches_scope {
                return false;
            }
        }
        true
    }

    /// Whether executing `query` with `options` will actually invoke an
    /// embedder. Callers can use this to avoid loading the local model from
    /// disk when [`SearchMode::Auto`] resolves to fast keyword-only search.
    pub fn needs_embedder(
        &self,
        query: &str,
        options: &SearchOptions,
    ) -> Result<bool, SearchError> {
        match options.mode {
            SearchMode::Keyword => Ok(false),
            SearchMode::Hybrid => Ok(self.has_vectors()),
            SearchMode::Auto => {
                if !self.has_vectors() {
                    return Ok(false);
                }
                let parsed = parse_user_query(query);
                if parsed.tokens.is_empty() && parsed.phrases.is_empty() {
                    return Ok(false);
                }
                if parsed.natural_language && !parsed.is_exact_or_identifier() {
                    return Ok(true);
                }
                let Some(fts_and) = parsed.fts_and_query() else {
                    return Ok(true);
                };
                let ids = self
                    .fts_match(&fts_and, None)
                    .map_err(|e| SearchError::Failed(format!("the search index: {e}")))?;
                let has_fts_and = !self
                    .by_note_filtered(&ids, &|id| self.is_note_eligible(id, options))
                    .is_empty();
                Ok(!has_fts_and)
            }
        }
    }

    /// Rich user/agent search with quoted phrases, all-term AND boost,
    /// title/path/heading/alias boost, optional filters, contextual snippets,
    /// and adaptive or explicit hybrid vector fusion.
    pub fn search_rich(
        &self,
        query: &str,
        options: &SearchOptions,
    ) -> Result<(Vec<RichHit>, SearchMode), SearchError> {
        self.search_rich_with_embedder(query, options, self.embedder.as_deref())
    }

    /// As [`search_rich`](BuiltinSearch::search_rich), allowing a resident
    /// server to pass a shared embedder across multiple warm clusters.
    pub fn search_rich_with_embedder(
        &self,
        query: &str,
        options: &SearchOptions,
        embedder: Option<&dyn Embedder>,
    ) -> Result<(Vec<RichHit>, SearchMode), SearchError> {
        let failed = |error: String| SearchError::Failed(format!("the search index: {error}"));
        let parsed = parse_user_query(query);
        let limit = options.limit.max(1);
        if parsed.tokens.is_empty() && parsed.phrases.is_empty() {
            return Ok((Vec::new(), SearchMode::Keyword));
        }

        let eligible = |note_id: &str| self.is_note_eligible(note_id, options);

        let exact_query = parsed.is_exact_or_identifier();
        let mut weighted_rankings: Vec<(f64, Vec<(&str, &str)>)> = Vec::new();

        // 1. Strict all-terms / phrase BM25 ranking (strongest precision signal).
        let fts_and_ranked = if let Some(fts_and) = parsed.fts_and_query() {
            let ids = self
                .fts_match(&fts_and, None)
                .map_err(|e| failed(e.to_string()))?;
            self.by_note_filtered(&ids, &eligible)
        } else {
            Vec::new()
        };
        let has_fts_and = !fts_and_ranked.is_empty();
        if has_fts_and {
            weighted_rankings.push((2.0, fts_and_ranked));
        }

        // 2. Broad OR BM25 ranking (recall for multi-word natural-language
        //    queries; skipped for single-phrase or single-identifier queries so
        //    exact lookups like `"foo bar"` or `MY_TOKEN_B` stay precise).
        if let Some(fts_or) = parsed.fts_or_query() {
            let ids = self
                .fts_match(&fts_or, None)
                .map_err(|e| failed(e.to_string()))?;
            let ranked = self.by_note_filtered(&ids, &eligible);
            if !ranked.is_empty() {
                weighted_rankings.push((1.0, ranked));
            }
        }

        // 3. Title, path, alias, and heading lexical boost ranking.
        let metadata_ranked = self.rank_metadata(&parsed, &eligible);
        let has_metadata = !metadata_ranked.is_empty();
        if has_metadata {
            weighted_rankings.push((2.2, metadata_ranked));
        }

        // 4. Adaptive / explicit semantic vector similarity when both vectors
        //    and a local embedder are available.
        //    - In `Auto` mode, stay in fast keyword mode (~5 ms) for exact,
        //      identifier, and short technical queries where strict all-term
        //      `fts_and` already matched. Automatically promote to hybrid when
        //      `fts_and` found nothing OR the query is a natural-language
        //      conceptual question (not an exact/identifier lookup).
        //    - When vectors run, scale weight inversely with lexical precision:
        //      light (0.35) when `fts_and` already matched (protecting Top-1
        //      precision), and strong (1.35) when `fts_and` is empty.
        let mut effective_mode = SearchMode::Keyword;
        let run_vectors = match options.mode {
            SearchMode::Keyword => false,
            SearchMode::Auto => {
                self.has_vectors()
                    && embedder.is_some()
                    && (!has_fts_and || (parsed.natural_language && !exact_query))
            }
            SearchMode::Hybrid => self.has_vectors() && embedder.is_some(),
        };
        if run_vectors && let Some(model) = embedder {
            let vector = model
                .embed_query(query)
                .map_err(|e| failed(e.to_string()))?;
            let ids = self.nearest(&vector, None);
            let ranked = self.by_note_filtered(&ids, &eligible);
            if !ranked.is_empty() {
                let vector_weight = if has_fts_and { 0.35 } else { 1.35 };
                weighted_rankings.push((vector_weight, ranked));
            }
            effective_mode = SearchMode::Hybrid;
        }

        if weighted_rankings.is_empty() {
            return Ok((Vec::new(), effective_mode));
        }

        let max_weight_sum: f64 = weighted_rankings.iter().map(|(w, _)| *w).sum();
        let best = max_weight_sum / (FUSION_K + 1.0);
        // Track (total_rrf_score, best_single_share, best_section_key) so the
        // highest-ranked signal chooses the displayed section.
        let mut fused: HashMap<&str, (f64, f64, &str)> = HashMap::new();
        for (weight, ranking) in &weighted_rankings {
            for (rank, &(note, section)) in ranking.iter().enumerate() {
                let share = weight / (FUSION_K + rank as f64 + 1.0);
                let entry = fused.entry(note).or_insert((0.0, -1.0, section));
                entry.0 += share;
                if share > entry.1 {
                    entry.1 = share;
                    entry.2 = section;
                }
            }
        }

        let mut ranked_notes: Vec<(&str, &str, f64)> = fused
            .into_iter()
            .map(|(note, (score, _, section))| (note, section, (score / best).min(1.0)))
            .collect();
        ranked_notes.sort_by(|a, b| b.2.total_cmp(&a.2).then(a.0.cmp(b.0)));
        ranked_notes.truncate(limit);

        let mut hits = Vec::with_capacity(ranked_notes.len());
        for (note_id, section_key, score) in ranked_notes {
            let Some(meta) = self.note_meta.get(note_id) else {
                continue;
            };
            let sec = self
                .section_meta
                .get(&(note_id.to_string(), section_key.to_string()));
            let (heading_path, line_start, line_end, text_id) = match sec {
                Some(s) => (s.heading_path.clone(), s.start_line, s.end_line, s.text_id),
                None => (String::new(), 1, 1, None),
            };
            let body = text_id
                .and_then(|id| self.fetch_term_text(id).ok())
                .unwrap_or_default();
            let snippet = build_snippet(&body, &parsed, 220);
            hits.push(RichHit {
                note_id: note_id.to_string(),
                path: meta.path.clone(),
                title: meta.title.clone(),
                class: meta.class.clone(),
                section: section_key.to_string(),
                heading_path,
                line_start,
                line_end,
                snippet,
                score,
            });
        }
        Ok((hits, effective_mode))
    }

    fn fetch_term_text(&self, rowid: i64) -> rusqlite::Result<String> {
        let mut stmt = self
            .connection
            .prepare_cached("SELECT text FROM terms WHERE rowid = ?")?;
        stmt.query_row([rowid], |row| row.get(0))
    }

    fn fts_match(&self, fts_query: &str, skip: Option<&str>) -> rusqlite::Result<Vec<i64>> {
        let mut statement = self
            .connection
            .prepare_cached("SELECT rowid FROM terms WHERE terms MATCH ? ORDER BY rank")?;
        let mut rows = statement.query([fts_query])?;
        let mut ids = Vec::new();
        while ids.len() < POOL
            && let Some(row) = rows.next()?
        {
            let id = row.get(0)?;
            if self.elsewhere(id, skip) {
                ids.push(id);
            }
        }
        Ok(ids)
    }

    fn by_note_filtered<'a>(
        &'a self,
        ranking: &[i64],
        eligible: &impl Fn(&str) -> bool,
    ) -> Vec<(&'a str, &'a str)> {
        let mut seen = HashSet::new();
        let mut notes = Vec::new();
        for id in ranking {
            for (note, key) in self.sections.get(id).into_iter().flatten() {
                if eligible(note.as_str()) && seen.insert(note.as_str()) {
                    notes.push((note.as_str(), key.as_str()));
                }
            }
        }
        notes
    }

    /// Scores notes by exact phrase and token matches in title, aliases, path,
    /// and section headings so exact-name lookups jump straight to the top.
    fn rank_metadata<'a>(
        &'a self,
        parsed: &ParsedQuery,
        eligible: &impl Fn(&str) -> bool,
    ) -> Vec<(&'a str, &'a str)> {
        let mut best_heading: HashMap<&str, (f64, &str)> = HashMap::new();
        for ((note_id, sec_key), sec) in &self.section_meta {
            if sec.heading_path.is_empty() || !eligible(note_id.as_str()) {
                continue;
            }
            let h_score = field_match_score(&sec.heading_path, parsed, 3.0, 4.0);
            if h_score > 0.0 {
                let entry = best_heading
                    .entry(note_id.as_str())
                    .or_insert((0.0, sec_key.as_str()));
                if h_score > entry.0 {
                    *entry = (h_score, sec_key.as_str());
                }
            }
        }

        let mut scored: Vec<(f64, &str, &str)> = Vec::new();
        for (note_id, meta) in &self.note_meta {
            if !eligible(note_id.as_str()) {
                continue;
            }
            let mut total = 0.0;
            total += field_match_score(&meta.title, parsed, 4.0, 6.0);
            total += field_match_score(&meta.path, parsed, 2.5, 3.5);
            for alias in &meta.aliases {
                total += field_match_score(alias, parsed, 3.5, 5.0);
            }
            let mut section_key = meta.first_section.as_deref().unwrap_or("");
            if let Some(&(h_score, h_sec)) = best_heading.get(note_id.as_str()) {
                total += h_score;
                section_key = h_sec;
            }
            if total > 0.0 {
                scored.push((total, note_id.as_str(), section_key));
            }
        }
        scored.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(b.1)));
        scored.truncate(POOL);
        scored.into_iter().map(|(_, n, s)| (n, s)).collect()
    }
    fn row(&self, row: usize) -> &[f32] {
        &self.vectors[row * self.width..(row + 1) * self.width]
    }

    /// The mean of a note's section vectors: what the note as a whole is about.
    fn note_vector(&self, note: &str) -> Option<Vec<f32>> {
        let rows = self
            .notes
            .get(note)?
            .iter()
            .filter_map(|id| self.row_of.get(id));
        let mut mean = vec![0.0; self.width];
        let mut any = false;
        for &row in rows {
            any = true;
            for (sum, x) in mean.iter_mut().zip(self.row(row)) {
                *sum += x;
            }
        }
        any.then_some(mean)
    }

    /// Whether a text is in some note other than `skip`. Only such texts take
    /// a place in a ranking: a note of many sections would otherwise fill it
    /// with itself, and hide its neighbours.
    fn elsewhere(&self, id: i64, skip: Option<&str>) -> bool {
        let mut sections = self.sections.get(&id).into_iter().flatten();
        sections.any(|(note, _)| Some(note.as_str()) != skip)
    }

    /// The texts nearest `vector`, best first.
    fn nearest(&self, vector: &[f32], skip: Option<&str>) -> Vec<i64> {
        let mut scored: Vec<(f32, i64)> = (0..self.rows_of.len())
            .filter(|&row| self.elsewhere(self.rows_of[row], skip))
            .map(|row| {
                let dot = self.row(row).iter().zip(vector).map(|(a, b)| a * b).sum();
                (dot, self.rows_of[row])
            })
            .collect();
        let by_score = |a: &(f32, i64), b: &(f32, i64)| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1));
        if scored.len() > POOL {
            scored.select_nth_unstable_by(POOL - 1, by_score);
            scored.truncate(POOL);
        }
        scored.sort_unstable_by(by_score);
        scored.into_iter().map(|(_, id)| id).collect()
    }

    /// The texts BM25 ranks best for `text`, best first.
    fn keywords(&self, text: &str, skip: Option<&str>) -> rusqlite::Result<Vec<i64>> {
        let Some(query) = match_query(text) else {
            return Ok(Vec::new());
        };
        let mut statement = self
            .connection
            .prepare_cached("SELECT rowid FROM terms WHERE terms MATCH ? ORDER BY rank")?;
        let mut rows = statement.query([query])?;
        let mut ids = Vec::new();
        while ids.len() < POOL
            && let Some(row) = rows.next()?
        {
            let id = row.get(0)?;
            if self.elsewhere(id, skip) {
                ids.push(id);
            }
        }
        Ok(ids)
    }

    /// Each note's first section in `ranking`, in order, without `skip`.
    fn by_note<'a>(&'a self, ranking: &[i64], skip: Option<&str>) -> Vec<(&'a str, &'a str)> {
        let mut seen = HashSet::new();
        let mut notes = Vec::new();
        for id in ranking {
            for (note, key) in self.sections.get(id).into_iter().flatten() {
                if Some(note.as_str()) != skip && seen.insert(note.as_str()) {
                    notes.push((note.as_str(), key.as_str()));
                }
            }
        }
        notes
    }
}

impl Search for BuiltinSearch {
    fn search(&self, query: &Query<'_>, limit: usize) -> Result<Vec<Hit>, SearchError> {
        let failed = |error: String| SearchError::Failed(format!("the search index: {error}"));
        let (text, skip, vector) = match query {
            Query::Note { note, text } => (*text, Some(*note), self.note_vector(note)),
            Query::Text(text) => {
                let embedded = self.embedder.as_ref().map(|model| model.embed_query(text));
                (
                    *text,
                    None,
                    embedded.transpose().map_err(|e| failed(e.to_string()))?,
                )
            }
        };
        let keywords = self
            .keywords(text, skip)
            .map_err(|e| failed(e.to_string()))?;
        let nearest = vector.map(|vector| self.nearest(&vector, skip));

        let mut rankings = vec![self.by_note(&keywords, skip)];
        rankings.extend(nearest.map(|ids| self.by_note(&ids, skip)));
        let best = rankings.len() as f64 / (FUSION_K + 1.0);
        // Track (total_score, best_rank_share, best_section) so whichever
        // ranking placed the note highest determines its matched section.
        let mut fused: HashMap<&str, (f64, f64, &str)> = HashMap::new();
        for ranking in &rankings {
            for (rank, (note, section)) in ranking.iter().enumerate() {
                let share = 1.0 / (FUSION_K + rank as f64 + 1.0);
                let entry = fused.entry(note).or_insert((0.0, -1.0, section));
                entry.0 += share;
                if share > entry.1 {
                    entry.1 = share;
                    entry.2 = section;
                }
            }
        }
        let mut hits: Vec<Hit> = fused
            .into_iter()
            .map(|(note, (score, _, section))| Hit {
                note: note.to_string(),
                section: section.to_string(),
                score: score / best,
            })
            .collect();
        hits.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.note.cmp(&b.note)));
        hits.truncate(limit);
        Ok(hits)
    }
}

/// Relative embedding work for a section of `bytes` characters, combining
/// linear token work and quadratic self-attention up to [`MAX_EST_TOKENS`].
fn section_work(bytes: usize) -> f64 {
    let tokens = (bytes as f64 / CHARS_PER_TOKEN).clamp(MIN_EST_TOKENS, MAX_EST_TOKENS);
    tokens + (tokens * tokens) / MAX_EST_TOKENS
}

/// Parsed user search query split into quoted phrases and unquoted word tokens.
struct ParsedQuery {
    phrases: Vec<String>,
    tokens: Vec<String>,
    /// True when the raw query contains explicit `"..."` quotes, a `snake_case`
    /// or `CamelCase` code identifier, or a short symbol/path/flag token.
    exact_or_identifier: bool,
    /// True when the query reads like a natural-language question or sentence
    /// (question lead-in, English function words, or >= 6 words).
    natural_language: bool,
}

impl ParsedQuery {
    fn is_exact_or_identifier(&self) -> bool {
        self.exact_or_identifier
    }

    fn fts_and_query(&self) -> Option<String> {
        let mut clauses: Vec<String> = self
            .phrases
            .iter()
            .map(|p| format!("\"{}\"", p.replace('"', "")))
            .collect();
        let mut tokens = self.tokens.clone();
        tokens.sort_by(|a, b| b.chars().count().cmp(&a.chars().count()).then(a.cmp(b)));
        tokens.truncate(12);
        for token in tokens {
            clauses.push(format!("\"{token}\""));
        }
        (!clauses.is_empty()).then(|| clauses.join(" AND "))
    }

    fn fts_or_query(&self) -> Option<String> {
        // Pure phrase / compound-identifier queries with no loose words rely on
        // the exact phrase AND query so `SERVE_MARKER_B` never matches `SERVE_MARKER_A`.
        if self.tokens.is_empty() && !self.phrases.is_empty() {
            return None;
        }
        let mut clauses: Vec<String> = self
            .phrases
            .iter()
            .map(|p| format!("\"{}\"", p.replace('"', "")))
            .collect();
        let mut tokens = self.tokens.clone();
        tokens.sort_by(|a, b| b.chars().count().cmp(&a.chars().count()).then(a.cmp(b)));
        tokens.truncate(QUERY_TERMS);
        for token in tokens {
            clauses.push(format!("\"{token}\""));
        }
        (!clauses.is_empty()).then(|| clauses.join(" OR "))
    }
}

fn parse_user_query(raw: &str) -> ParsedQuery {
    let mut phrases = Vec::new();
    let mut rest = String::with_capacity(raw.len());
    let mut in_quotes = false;
    let mut has_quoted_phrase = false;
    let mut current = String::new();
    for ch in raw.chars() {
        if ch == '"' {
            if in_quotes {
                let cleaned = current
                    .split(|c: char| !c.is_alphanumeric())
                    .filter(|w| !w.is_empty())
                    .map(str::to_lowercase)
                    .collect::<Vec<_>>()
                    .join(" ");
                if !cleaned.is_empty() {
                    phrases.push(cleaned);
                    has_quoted_phrase = true;
                }
                current.clear();
                in_quotes = false;
            } else {
                in_quotes = true;
            }
        } else if in_quotes {
            current.push(ch);
        } else {
            rest.push(ch);
        }
    }
    if in_quotes && !current.is_empty() {
        rest.push(' ');
        rest.push_str(&current);
    }

    let raw_chunks: Vec<&str> = rest.split_whitespace().collect();
    let mut has_identifier = false;
    let mut all_words: Vec<String> = Vec::new();
    for chunk in &raw_chunks {
        let trimmed = chunk.trim_matches(|c: char| !c.is_alphanumeric() && c != '_');
        if is_identifier_chunk(chunk, raw_chunks.len()) {
            has_identifier = true;
        }
        if trimmed.contains('_') {
            let parts: Vec<String> = trimmed
                .split(|c: char| !c.is_alphanumeric())
                .filter(|w| !w.is_empty())
                .map(str::to_lowercase)
                .collect();
            if parts.len() >= 2 {
                phrases.push(parts.join(" "));
                continue;
            }
        }
        for w in chunk
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
        {
            all_words.push(w.to_lowercase());
        }
    }

    let mut long_words: Vec<String> = all_words
        .iter()
        .filter(|w| w.chars().count() > 1)
        .cloned()
        .collect();
    let content_words: Vec<String> = long_words
        .iter()
        .filter(|w| !is_query_stopword(w))
        .cloned()
        .collect();
    let had_stopwords = content_words.len() < long_words.len();
    let starts_question = raw_chunks.first().is_some_and(|first| {
        matches!(
            first.to_ascii_lowercase().as_str(),
            "how" | "what" | "why" | "who" | "where" | "when" | "which" | "can" | "does" | "do"
        )
    });
    let tokens = if !content_words.is_empty() {
        let mut t = content_words;
        t.sort();
        t.dedup();
        t
    } else if !long_words.is_empty() {
        long_words.sort();
        long_words.dedup();
        long_words
    } else if !all_words.is_empty() {
        all_words.sort();
        all_words.dedup();
        all_words
    } else {
        Vec::new()
    };
    phrases.sort();
    phrases.dedup();
    // Long natural-language questions (e.g. "how do static websites get hosted on
    // teammesh.io") should stay conceptual unless explicitly quoted.
    let exact_or_identifier = has_quoted_phrase || (has_identifier && raw_chunks.len() <= 3);
    let natural_language = !has_quoted_phrase
        && (starts_question || raw_chunks.len() >= 6 || (had_stopwords && raw_chunks.len() >= 4));
    ParsedQuery {
        phrases,
        tokens,
        exact_or_identifier,
        natural_language,
    }
}

/// High-frequency English function words omitted from unquoted FTS5/metadata
/// tokens when content words are present (never stripped inside `"..."` phrases).
fn is_query_stopword(word: &str) -> bool {
    matches!(
        word,
        "an" | "and"
            | "are"
            | "as"
            | "at"
            | "be"
            | "being"
            | "by"
            | "can"
            | "do"
            | "does"
            | "for"
            | "from"
            | "get"
            | "has"
            | "have"
            | "how"
            | "if"
            | "in"
            | "into"
            | "is"
            | "it"
            | "its"
            | "of"
            | "on"
            | "or"
            | "our"
            | "that"
            | "the"
            | "their"
            | "them"
            | "they"
            | "this"
            | "to"
            | "we"
            | "what"
            | "when"
            | "where"
            | "which"
            | "who"
            | "why"
            | "with"
    )
}

/// True when `chunk` looks like a code identifier, config key, filename, or CLI
/// flag (`CamelCase`, `snake_case`, `foo.toml`, `a::b`, `--flag`, `ALLCAPS_ID`).
fn is_identifier_chunk(chunk: &str, total_words: usize) -> bool {
    let trimmed =
        chunk.trim_matches(|c: char| matches!(c, ',' | ';' | '(' | ')' | '[' | ']' | '`'));
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.contains('_') && trimmed.chars().any(char::is_alphanumeric) {
        return true;
    }
    // True CamelCase / PascalCase: a lowercase letter followed by an uppercase
    // letter (e.g. `FileProviderExt`, `KbHub`), avoiding false positives on
    // common acronyms like `OAuth`.
    let has_camel_transition = trimmed
        .chars()
        .zip(trimmed.chars().skip(1))
        .any(|(a, b)| a.is_lowercase() && b.is_uppercase());
    if has_camel_transition {
        return true;
    }
    // Short symbol/file/path/flag queries (e.g. `kbx.toml`, `a/b.rs`, `--hybrid`, `kb::tests`).
    if total_words <= 3
        && (trimmed.starts_with("--")
            || trimmed.contains("::")
            || trimmed.contains('/')
            || (trimmed.contains('.')
                && trimmed.chars().next().is_some_and(char::is_alphanumeric)
                && trimmed.chars().last().is_some_and(char::is_alphanumeric)))
    {
        return true;
    }
    // Single-word ALL_CAPS acronym/constant of length >= 4 (e.g. `SQLITE`, `BM25`).
    total_words == 1
        && trimmed.chars().count() >= 4
        && trimmed.chars().any(|c| c.is_ascii_uppercase())
        && !trimmed.chars().any(char::is_lowercase)
}

fn field_match_score(
    field: &str,
    parsed: &ParsedQuery,
    token_weight: f64,
    phrase_weight: f64,
) -> f64 {
    if field.is_empty() {
        return 0.0;
    }
    let lower = field.to_lowercase();
    let normalized = lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let field_words: HashSet<&str> = normalized.split(' ').filter(|w| !w.is_empty()).collect();
    let mut score = 0.0;
    for phrase in &parsed.phrases {
        if normalized.contains(phrase.as_str()) {
            score += phrase_weight;
        }
    }
    let mut matched = 0usize;
    for token in &parsed.tokens {
        if field_words.contains(token.as_str()) {
            score += token_weight;
            matched += 1;
        } else if token.chars().count() >= 4 && lower.contains(token.as_str()) {
            score += token_weight * 0.6;
            matched += 1;
        }
    }
    if !parsed.tokens.is_empty() && matched == parsed.tokens.len() && parsed.tokens.len() > 1 {
        score += phrase_weight * 0.75;
    }
    score
}

/// Extracts a bounded contextual snippet around the first query match in `body`.
fn build_snippet(body: &str, parsed: &ParsedQuery, max_chars: usize) -> String {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= max_chars {
        return trimmed.to_string();
    }
    let lower = trimmed.to_lowercase();
    let mut match_byte: Option<usize> = None;
    for needle in parsed.phrases.iter().chain(&parsed.tokens) {
        if let Some(pos) = lower.find(needle.as_str()) {
            match_byte = Some(match_byte.map_or(pos, |best| best.min(pos)));
        }
    }
    let match_char = match_byte.map(|b| lower[..b].chars().count()).unwrap_or(0);
    let half = max_chars / 2;
    let mut start = match_char.saturating_sub(half);
    let mut end = (start + max_chars).min(chars.len());
    if end - start < max_chars {
        start = end.saturating_sub(max_chars);
    }
    // Snap start forward to a whitespace boundary when truncating the left edge.
    if start > 0
        && let Some(offset) = chars[start..end].iter().position(|c| c.is_whitespace())
        && offset < 24
    {
        start = (start + offset + 1).min(end);
    }
    // Snap end backward to a whitespace boundary when truncating the right edge.
    if end < chars.len()
        && let Some(offset) = chars[start..end].iter().rposition(|c| c.is_whitespace())
        && (end - (start + offset)) < 24
    {
        end = start + offset;
    }
    let slice: String = chars[start..end].iter().collect();
    let slice = slice.trim();
    match (start > 0, end < chars.len()) {
        (true, true) => format!("…{slice}…"),
        (true, false) => format!("…{slice}"),
        (false, true) => format!("{slice}…"),
        (false, false) => slice.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::{QUERY_TERMS, WORK_UNITS_PER_SECOND, match_query, section_work};

    #[test]
    fn length_weighted_estimate_scales_up_for_long_sections() {
        let short_1000 = 1000.0 * section_work(200) / WORK_UNITS_PER_SECOND;
        let long_1000 = 1000.0 * section_work(2_500) / WORK_UNITS_PER_SECOND;
        // 512-token sections take far longer than ~50-token sections.
        assert!(short_1000 < 15.0, "short_1000={short_1000}");
        assert!(long_1000 > 120.0, "long_1000={long_1000}");
        // Beyond 512 tokens (~2048 chars), truncation caps the cost.
        assert_eq!(section_work(2_500), section_work(200_000));
    }

    #[test]
    fn a_long_query_keeps_its_longest_words() {
        let short = (0..100)
            .map(|n| format!("w{n}"))
            .collect::<Vec<_>>()
            .join(" ");
        let query = match_query(&format!("{short} distinctive")).unwrap();
        assert!(query.starts_with("\"distinctive\""), "{query}");
        assert_eq!(query.matches(" OR ").count(), QUERY_TERMS - 1);
    }

    #[test]
    fn a_query_with_no_words_is_none() {
        assert_eq!(match_query("a ! ?"), None);
    }

    #[test]
    fn exact_query_detector_separates_identifiers_from_natural_language() {
        use super::BuiltinSearch;
        assert!(BuiltinSearch::is_exact_query("FileProviderExt"));
        assert!(BuiltinSearch::is_exact_query("SERVE_MARKER_B"));
        assert!(BuiltinSearch::is_exact_query("\"sync engine\""));
        assert!(BuiltinSearch::is_exact_query("kbx.toml"));
        assert!(BuiltinSearch::is_exact_query("kb::tests"));
        assert!(BuiltinSearch::is_exact_query("--keyword-only"));
        assert!(!BuiltinSearch::is_exact_query(
            "Go Rust condition parser parity"
        ));
        assert!(!BuiltinSearch::is_exact_query(
            "how do we isolate AI agents running on Windows without containers"
        ));
        assert!(!BuiltinSearch::is_exact_query(
            "how do static websites get published and hosted on teammesh.io"
        ));
    }

    #[test]
    fn parse_user_query_strips_stopwords_but_preserves_quotes_and_stopword_only() {
        use super::parse_user_query;

        let nl = parse_user_query("how do we isolate AI agents on Windows");
        assert!(nl.natural_language);
        assert!(!nl.exact_or_identifier);
        assert!(nl.tokens.contains(&"isolate".to_string()));
        assert!(nl.tokens.contains(&"windows".to_string()));
        assert!(!nl.tokens.contains(&"how".to_string()));
        assert!(!nl.tokens.contains(&"we".to_string()));
        assert!(!nl.tokens.contains(&"on".to_string()));

        // Quoted phrases retain stopwords verbatim and stay exact.
        let quoted = parse_user_query("\"how do we\"");
        assert!(quoted.exact_or_identifier);
        assert!(!quoted.natural_language);
        assert_eq!(quoted.phrases, vec!["how do we".to_string()]);

        // A query consisting solely of stopwords falls back to keeping them
        // instead of producing an empty query.
        let only_stops = parse_user_query("to be or not");
        assert!(!only_stops.tokens.is_empty());
        assert!(only_stops.tokens.contains(&"not".to_string()));
    }

    #[test]
    fn embed_batch_size_shrinks_for_short_background_deadlines() {
        use std::time::{Duration, Instant};

        use super::{EMBED_BATCH, EMBED_BATCH_MEDIUM, EMBED_BATCH_SHORT, embed_batch_size};

        let now = Instant::now();
        assert_eq!(embed_batch_size(None, now), EMBED_BATCH);
        assert_eq!(
            embed_batch_size(Some(now + Duration::from_millis(500)), now),
            EMBED_BATCH_SHORT
        );
        assert_eq!(
            embed_batch_size(Some(now + Duration::from_secs(2)), now),
            EMBED_BATCH_SHORT
        );
        assert_eq!(
            embed_batch_size(Some(now + Duration::from_secs(4)), now),
            EMBED_BATCH_MEDIUM
        );
        assert_eq!(
            embed_batch_size(Some(now + Duration::from_secs(30)), now),
            EMBED_BATCH
        );
    }
}

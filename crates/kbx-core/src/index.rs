use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::env;
use std::fmt::Display;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use sha2::{Digest, Sha256};
use tracing::{debug, warn};

use crate::exclude::{ExcludeError, Excluded, Exclusions, visible_folders};
use crate::graph::{Graph, has_type_tables};
use crate::infer::TypeDefaults;
use crate::note::{Cause, Note, extract_property_links, parse_note_with, split_frontmatter};
use crate::ontology::{Ontology, OntologyError, ValueFormat};
use crate::path::{canonical_path, plain_path};
use crate::vault::{Resolver, duplicate_rank};
use crate::writer::{reviewed, user_content};

/// The `rel` of an edge from an inline `[[link]]`.
pub const MENTIONS: &str = "mentions";

/// Bump when the same file should compile to different rows, which makes the
/// next run rebuild.
const PIPELINE_VERSION: &str = "6";

const FRONTMATTER: &str = "frontmatter";
const INLINE: &str = "inline";
const DERIVED: &str = "derived";
/// The `origin` of a relation accepted but in no note.
const KBX: &str = "kbx";

/// The `meta` key holding [`defaults_hash`] of the last run.
const TYPE_DEFAULTS: &str = "type_defaults_hash";

/// The `meta` key holding the hash of [`Ontology::extraction_fingerprint`] of
/// the last run, so adding class aliases or plain-ID edge adapters triggers
/// re-extraction while changing weights/inverses/descriptions still relinks in
/// place without reparsing files.
const EXTRACTION_HASH: &str = "extraction_hash";

/// Optimistic pre-lock preparation attempts before falling back to preparing
/// inside the `Immediate` write transaction to guarantee progress under heavy
/// writer contention.
const MAX_OPTIMISTIC_ATTEMPTS: usize = 3;

/// How many paths a run keeps for each cause.
const EXAMPLES: usize = 3;

/// What to index.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndexOptions {
    /// Ignore the stored hashes. With no `paths`, rebuilds every table that
    /// comes from the files; `candidates`, `verdicts`, `reviews` and `accepted`
    /// don't.
    pub full: bool,
    /// Limit the run to these files and folders, relative to the working
    /// directory. Empty means the whole vault.
    pub paths: Vec<PathBuf>,
    /// Pass over a path that's gone and was never indexed, as a file a watcher
    /// saw come and go is, instead of failing the run.
    pub missing_ok: bool,
}

/// What a run did. A file is counted once among `indexed`, `unchanged`,
/// `skipped` and `failed`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndexReport {
    /// Files compiled, because they are new or changed.
    pub indexed: usize,
    /// Files whose `content_hash` matched, which were left alone.
    pub unchanged: usize,
    /// Files whose rows were dropped: deleted, or no longer notes.
    pub removed: usize,
    /// Files that claim an id another note kept.
    pub skipped: usize,
    /// Files that could not be read or parsed.
    pub failed: usize,
    /// How many of `indexed` don't state all of `id`, `type` and `title`.
    pub inferred: usize,
    /// Links in the whole index that resolve to nothing (§8).
    pub hidden: usize,
    /// The paths behind `indexed` and `removed`, from the vault root.
    pub changed: BTreeSet<String>,
    /// The notes in the whole index once the run ended.
    pub notes: usize,
    /// What's behind `skipped` and `failed`, and what `exclude` or `.gitignore`
    /// kept out when nothing else explains a whole-vault run with no notes.
    pub left_out: BTreeMap<Cause, LeftOut>,
    /// Duplicate `id`s seen in this run, with the winning path kept and the
    /// losing paths skipped.
    pub duplicates: BTreeMap<String, DuplicateId>,
    /// True when the run rebuilt the whole index because `pipeline_version`
    /// changed after a kbx upgrade (not on first build or `--full` alone).
    pub rebuilt_for_upgrade: bool,
}

/// Files sharing one `id`: the winner kept in the index and the paths skipped.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DuplicateId {
    /// The winning path kept in the index.
    pub kept: String,
    /// The losing paths skipped during this run, in path order.
    pub skipped: BTreeSet<String>,
}

impl IndexReport {
    /// Files kept out of the index, whatever the cause.
    pub fn left_out_count(&self) -> usize {
        self.left_out.values().map(|files| files.count).sum()
    }

    fn leave_out(&mut self, path: &str, cause: Cause) {
        let files = self.left_out.entry(cause).or_default();
        files.count += 1;
        if files.examples.len() < EXAMPLES {
            files.examples.push(path.to_string());
        }
    }

    fn record_duplicate(&mut self, id: &str, kept: &str, skipped: &str) {
        let entry = self
            .duplicates
            .entry(id.to_string())
            .or_insert_with(|| DuplicateId {
                kept: kept.to_string(),
                skipped: BTreeSet::new(),
            });
        if entry.kept != kept {
            let old_kept = std::mem::replace(&mut entry.kept, kept.to_string());
            entry.skipped.insert(old_kept);
            entry.skipped.remove(kept);
        }
        entry.skipped.insert(skipped.to_string());
    }

    /// What was left out, most common first. Equal counts keep the order of
    /// [`Cause`], failures before skips, so the same vault always reads the same.
    pub fn causes(&self) -> Vec<(&Cause, &LeftOut)> {
        let mut causes: Vec<_> = self.left_out.iter().collect();
        causes.sort_by_key(|(_, files)| std::cmp::Reverse(files.count));
        causes
    }

    /// Markdown was found and the index holds no note. This looks at the whole
    /// index, not the run: `kbx index bad.md` in a vault with notes in it
    /// stored nothing, and the graph is still fine.
    pub fn stored_nothing(&self) -> bool {
        self.notes == 0 && self.left_out_count() > 0
    }
}

/// The files a run left out for one cause.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LeftOut {
    /// How many.
    pub count: usize,
    /// The first few, from the vault root, in path order.
    pub examples: Vec<String>,
}

/// Why a run stopped. One bad note never does this: it counts as `failed`.
#[derive(Debug, thiserror::Error)]
pub enum IndexError {
    /// The ontology is not valid.
    #[error(transparent)]
    Ontology(#[from] OntologyError),
    /// The database failed.
    #[error("database: {0}")]
    Database(#[from] rusqlite::Error),
    /// A given path is not inside the vault.
    #[error("{0} is outside the vault")]
    OutsideVault(PathBuf),
    /// A given path is not on disk and nothing was indexed from it.
    #[error("{0} does not exist")]
    NotFound(PathBuf),
    /// The working directory could not be read.
    #[error("{0}: {1}")]
    Io(PathBuf, io::Error),
    /// `exclude` could not be read.
    #[error(transparent)]
    Exclude(#[from] ExcludeError),
    /// Too many indexed notes vanished in a single incremental run (guard
    /// against transient mounts / File Provider errors wiping the graph).
    #[error(
        "refusing to remove {gone} of {existing} indexed notes in one incremental run; pass `--full` if intentional"
    )]
    MassDeletion { gone: usize, existing: usize },
}

/// How the index compares with what a run would build from now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexState {
    /// No run has finished.
    Unbuilt,
    /// Built by this pipeline, from this ontology and these default types.
    Current,
    /// Built by another pipeline, or from another ontology or default types.
    Stale,
}

/// Reads the state of the index from `meta`. Files changed since the last run
/// don't show here: finding them takes the walk `kbx index` does.
pub fn index_state(
    graph: &Graph,
    ontology_yaml: &str,
    defaults: &TypeDefaults,
) -> rusqlite::Result<IndexState> {
    let Some(pipeline) = meta(&graph.conn, "pipeline_version")? else {
        return Ok(IndexState::Unbuilt);
    };
    let ontology = meta(&graph.conn, "ontology_hash")?;
    let types = meta(&graph.conn, TYPE_DEFAULTS)?;
    if pipeline == PIPELINE_VERSION
        && ontology == Some(sha256(ontology_yaml.as_bytes()))
        && types == Some(defaults_hash(defaults))
    {
        Ok(IndexState::Current)
    } else {
        Ok(IndexState::Stale)
    }
}

/// The paths in `graph` that `exclusions` has since ruled out. Until they're
/// indexed again they're still there for anything that reads the graph.
pub fn excluded_notes(graph: &Graph, exclusions: &Exclusions) -> rusqlite::Result<Vec<String>> {
    let mut statement = graph.conn.prepare("SELECT path FROM files")?;
    let paths = statement.query_map([], |row| row.get::<_, String>(0))?;
    let paths = paths.collect::<rusqlite::Result<Vec<_>>>()?;
    let excluded = paths.into_iter();
    Ok(excluded
        .filter(|path| exclusions.why(path, false).is_some())
        .collect())
}

/// Compiles the markdown files under `vault` into `graph`, in one transaction.
/// What `exclusions` rules out is treated as gone, even when named in `options`.
///
/// A file whose `content_hash` matches is not parsed or written. Links are
/// stored as written, and `edges` is compared with what they now resolve to, so
/// a run only writes the rows that differ. A note's class can come from
/// `defaults` rather than from its file, so new defaults make a rebuild.
pub fn index_vault(
    graph: &mut Graph,
    vault: &Path,
    ontology_yaml: &str,
    exclusions: &Exclusions,
    defaults: &TypeDefaults,
    options: &IndexOptions,
) -> Result<IndexReport, IndexError> {
    index_vault_with_hook(
        graph,
        vault,
        ontology_yaml,
        exclusions,
        defaults,
        options,
        |_| {},
    )
}

fn index_vault_with_hook(
    graph: &mut Graph,
    vault: &Path,
    ontology_yaml: &str,
    exclusions: &Exclusions,
    defaults: &TypeDefaults,
    options: &IndexOptions,
    mut after_prepare: impl FnMut(usize),
) -> Result<IndexReport, IndexError> {
    let ontology = Ontology::parse(ontology_yaml)?;
    let ontology_hash = sha256(ontology_yaml.as_bytes());
    let types_hash = defaults_hash(defaults);
    let extraction_hash = sha256(ontology.extraction_fingerprint().as_bytes());

    let mut attempt = 0;
    let (mut report, whole_vault, unreadable_dirs) = loop {
        if attempt >= MAX_OPTIMISTIC_ATTEMPTS {
            // Contention fallback: serialize snapshot, walk, and parsing inside
            // the write transaction so repeated concurrent writers cannot livelock.
            let tx = graph
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            let snapshot = read_snapshot(&tx, &types_hash, &extraction_hash)?;
            let prep = prepare_vault_batch(vault, exclusions, defaults, options, &snapshot)?;
            let whole_vault = prep.whole_vault;
            let unreadable_dirs = prep.unreadable_dirs.clone();
            let report = apply_vault_batch(
                &tx,
                vault,
                &ontology,
                &ontology_hash,
                &extraction_hash,
                &types_hash,
                &snapshot,
                prep,
            )?;
            tx.commit()?;
            break (report, whole_vault, unreadable_dirs);
        }

        // Optimistic path: capture a consistent read snapshot and SQLite's
        // cross-connection `data_version` BEFORE taking a write lock so the
        // filesystem walk, stat checks, and file parsing never block writers.
        let (gen_before, snapshot) = {
            let rtx = graph
                .conn
                .transaction_with_behavior(TransactionBehavior::Deferred)?;
            let generation = read_generation(&rtx)?;
            let snap = read_snapshot(&rtx, &types_hash, &extraction_hash)?;
            (generation, snap)
        };

        let prep = prepare_vault_batch(vault, exclusions, defaults, options, &snapshot)?;
        after_prepare(attempt);

        let tx = graph
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let gen_now = read_generation(&tx)?;
        if gen_now != gen_before {
            // Another writer committed while we prepared outside the lock;
            // discard our snapshot and retry so stale parsed content can never
            // overwrite newer committed rows.
            drop(tx);
            attempt += 1;
            continue;
        }

        let whole_vault = prep.whole_vault;
        let unreadable_dirs = prep.unreadable_dirs.clone();
        let report = apply_vault_batch(
            &tx,
            vault,
            &ontology,
            &ontology_hash,
            &extraction_hash,
            &types_hash,
            &snapshot,
            prep,
        )?;
        tx.commit()?;
        break (report, whole_vault, unreadable_dirs);
    };

    // Excluded files are no news in a vault with notes, and the walk is only
    // worth its cost here. A real failure is what to fix, however many are out.
    if whole_vault && report.notes == 0 && report.left_out.is_empty() && unreadable_dirs.is_empty()
    {
        let mut files = Vec::new();
        visible_notes(vault, "", &mut files);
        files.sort();
        for path in files {
            if let Some(why) = exclusions.why(&path, false) {
                report.leave_out(&path, Cause::Excluded(why.to_string()));
            }
        }
    }
    Ok(report)
}

struct Snapshot {
    pipeline_changed: bool,
    stale: bool,
    existing_by_path: BTreeMap<String, Indexed>,
}

struct PreparedBatch {
    whole_vault: bool,
    rebuild: bool,
    force: bool,
    unreadable_dirs: BTreeSet<String>,
    gone: Vec<String>,
    prepared: Vec<(String, PreparedFile)>,
}

fn read_generation(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row("PRAGMA data_version", [], |row| row.get(0))
}

fn read_snapshot(
    conn: &Connection,
    types_hash: &str,
    extraction_hash: &str,
) -> rusqlite::Result<Snapshot> {
    let pipeline_changed = meta(conn, "pipeline_version")?.is_some_and(|v| v != PIPELINE_VERSION);
    let stale = pipeline_changed
        || meta(conn, TYPE_DEFAULTS)?.is_some_and(|v| v != types_hash)
        || meta(conn, EXTRACTION_HASH)?.is_some_and(|v| v != extraction_hash);
    let existing_by_path = load_indexed(conn)?;
    Ok(Snapshot {
        pipeline_changed,
        stale,
        existing_by_path,
    })
}

fn prepare_vault_batch(
    vault: &Path,
    exclusions: &Exclusions,
    defaults: &TypeDefaults,
    options: &IndexOptions,
    snapshot: &Snapshot,
) -> Result<PreparedBatch, IndexError> {
    let selection = if snapshot.stale {
        vec![Selected::whole_vault(vault)]
    } else {
        select(vault, &options.paths)?
    };
    let whole_vault = selection
        .iter()
        .any(|selected| selected.relative.is_empty());
    let rebuild = snapshot.stale || (options.full && whole_vault);

    let mut on_disk = BTreeSet::new();
    let mut unreadable_dirs = BTreeSet::new();
    for selected in &selection {
        match fs::metadata(&selected.absolute) {
            Ok(metadata)
                if exclusions
                    .why(&selected.relative, metadata.is_dir())
                    .is_some() =>
            {
                debug!("{}: excluded", selected.relative);
            }
            Ok(metadata) if metadata.is_dir() => {
                walk_tracking(
                    vault,
                    &selected.relative,
                    exclusions,
                    &mut on_disk,
                    &mut unreadable_dirs,
                );
            }
            Ok(_) if is_note_path(&selected.relative) => {
                on_disk.insert(selected.relative.clone());
            }
            Ok(_) => {}
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                warn!("{}: {error}", selected.absolute.display());
                unreadable_dirs.insert(selected.relative.clone());
            }
            Err(_)
                if options.missing_ok
                    || knows_under_map(&snapshot.existing_by_path, &selected.relative) => {}
            Err(_) => return Err(IndexError::NotFound(selected.absolute.clone())),
        }
    }

    if rebuild && unreadable_dirs.contains("") {
        return Err(IndexError::Io(
            vault.to_path_buf(),
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                "vault root could not be read; refusing to rebuild",
            ),
        ));
    }

    let selects = |path: &str| selection.iter().any(|s| s.contains(path));
    let gone: Vec<String> = snapshot
        .existing_by_path
        .keys()
        .filter(|path| {
            selects(path)
                && !on_disk.contains(*path)
                && !covered_by_unreadable(path, &unreadable_dirs)
        })
        .cloned()
        .collect();

    if whole_vault
        && !rebuild
        && !options.full
        && snapshot.existing_by_path.len() >= 50
        && gone.len() * 2 >= snapshot.existing_by_path.len()
    {
        return Err(IndexError::MassDeletion {
            gone: gone.len(),
            existing: snapshot.existing_by_path.len(),
        });
    }

    // Process live paths before underscore and backup/archive paths so a live
    // note claims its id first rather than writing and immediately forgetting a
    // backup copy.
    let mut ordered: Vec<String> = on_disk.into_iter().collect();
    ordered.sort_by(|a, b| duplicate_rank(a).cmp(&duplicate_rank(b)));
    let force = options.full || rebuild;
    let prepared: Vec<(String, PreparedFile)> = ordered
        .into_iter()
        .map(|path| {
            let known = (!rebuild)
                .then(|| snapshot.existing_by_path.get(&path))
                .flatten();
            let outcome = prepare_file(vault, &path, known, force, defaults);
            (path, outcome)
        })
        .collect();

    Ok(PreparedBatch {
        whole_vault,
        rebuild,
        force,
        unreadable_dirs,
        gone,
        prepared,
    })
}

#[allow(clippy::too_many_arguments)]
fn apply_vault_batch(
    tx: &Transaction<'_>,
    vault: &Path,
    ontology: &Ontology,
    ontology_hash: &str,
    extraction_hash: &str,
    types_hash: &str,
    snapshot: &Snapshot,
    batch: PreparedBatch,
) -> Result<IndexReport, IndexError> {
    if batch.rebuild {
        tx.execute_batch(
            "DELETE FROM files; DELETE FROM aliases; DELETE FROM sections;
             DELETE FROM blocks; DELETE FROM links; DELETE FROM edges;",
        )?;
    }

    let mut run = Run::new(tx, batch.force, ontology)?;
    if !batch.rebuild {
        for path in batch.gone {
            run.forget(&path)?;
        }
    }
    for (path, item) in batch.prepared {
        run.apply_prepared(vault, &path, item)?;
    }

    let dirty = run.dirty;
    let mut report = run.report;
    report.rebuilt_for_upgrade = snapshot.pipeline_changed;
    if dirty || batch.rebuild || meta(tx, "ontology_hash")?.as_deref() != Some(ontology_hash) {
        relink(tx, ontology)?;
    }
    set_meta(tx, "ontology_hash", ontology_hash)?;
    set_meta(tx, EXTRACTION_HASH, extraction_hash)?;
    set_meta(tx, TYPE_DEFAULTS, types_hash)?;
    set_meta(tx, "pipeline_version", PIPELINE_VERSION)?;
    let hidden: i64 = tx.query_row("SELECT COUNT(*) FROM links WHERE dst IS NULL", [], |row| {
        row.get(0)
    })?;
    report.hidden = hidden as usize;
    let notes: i64 = tx.query_row("SELECT COUNT(*) FROM files", [], |row| row.get(0))?;
    report.notes = notes as usize;
    Ok(report)
}

/// The cause of a file that never reached the parser.
fn unreadable() -> Cause {
    Cause::Invalid("the file can't be read as UTF-8 text".to_string())
}

/// A file or folder the run covers.
pub(crate) struct Selected {
    pub(crate) absolute: PathBuf,
    /// From the vault root with `/` separators, empty for the root itself.
    pub(crate) relative: String,
}

impl Selected {
    fn whole_vault(vault: &Path) -> Selected {
        Selected {
            absolute: vault.to_path_buf(),
            relative: String::new(),
        }
    }

    pub(crate) fn contains(&self, path: &str) -> bool {
        self.relative.is_empty()
            || path
                .strip_prefix(&self.relative)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    }
}

pub(crate) fn select(vault: &Path, paths: &[PathBuf]) -> Result<Vec<Selected>, IndexError> {
    if paths.is_empty() {
        return Ok(vec![Selected::whole_vault(vault)]);
    }
    let cwd = env::current_dir().map_err(|e| IndexError::Io(".".into(), e))?;
    let cwd = canonical_path(&cwd).unwrap_or(cwd);
    // A caller's own `canonicalize` may have left the Windows prefix on this.
    let vault = plain_path(vault);
    let mut selection = Vec::new();
    for path in paths {
        // A deleted file can't be canonicalized, and is still a valid argument.
        let absolute = canonical_path(path).unwrap_or_else(|_| normalize(&cwd.join(path)));
        let relative = absolute
            .strip_prefix(&vault)
            .map_err(|_| IndexError::OutsideVault(path.clone()))?;
        selection.push(Selected {
            relative: slash_path(relative),
            absolute,
        });
    }
    Ok(selection)
}

/// Removes `.` and `..` without touching the disk.
fn normalize(path: &Path) -> PathBuf {
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                clean.pop();
            }
            other => clean.push(other),
        }
    }
    clean
}

pub(crate) fn slash_path(path: &Path) -> String {
    let parts: Vec<_> = path
        .components()
        .map(|part| part.as_os_str().to_string_lossy())
        .collect();
    parts.join("/")
}

/// Collects the notes under `folder`, which isn't excluded itself. What
/// `exclusions` rules out is left out, and symlinks aren't followed, so a link
/// back up the tree can't loop.
pub(crate) fn walk(
    vault: &Path,
    folder: &str,
    exclusions: &Exclusions,
    found: &mut BTreeSet<String>,
) {
    walk_tracking(vault, folder, exclusions, found, &mut BTreeSet::new());
}

/// As [`walk`], also recording folders that failed to read (for errors other
/// than `NotFound`) so an incremental index preserves previously indexed notes
/// under temporarily unreadable subtrees (e.g. File Provider `EPERM`/`EDEADLK`).
fn walk_tracking(
    vault: &Path,
    folder: &str,
    exclusions: &Exclusions,
    found: &mut BTreeSet<String>,
    unreadable_dirs: &mut BTreeSet<String>,
) {
    let entries = match fs::read_dir(vault.join(folder)) {
        Ok(entries) => entries,
        Err(error) => {
            warn!("{folder}: {error}");
            if error.kind() != io::ErrorKind::NotFound {
                unreadable_dirs.insert(folder.to_string());
            }
            return;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                warn!("{folder}: {error}");
                unreadable_dirs.insert(folder.to_string());
                continue;
            }
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = match folder {
            "" => name.clone(),
            _ => format!("{folder}/{name}"),
        };
        match entry.file_type() {
            Ok(kind) if kind.is_dir() && exclusions.entry(&path, true).is_none() => {
                walk_tracking(vault, &path, exclusions, found, unreadable_dirs);
            }
            Ok(kind)
                if kind.is_file()
                    && is_note_path(&path)
                    && exclusions.entry(&path, false).is_none() =>
            {
                found.insert(path);
            }
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                warn!("{path}: {error}");
                unreadable_dirs.insert(path);
            }
            _ => {}
        }
    }
}

fn covered_by_unreadable(path: &str, unreadable_dirs: &BTreeSet<String>) -> bool {
    unreadable_dirs.iter().any(|dir| {
        dir.is_empty()
            || path == dir
            || path
                .strip_prefix(dir.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

fn knows_under_map(by_path: &BTreeMap<String, Indexed>, folder: &str) -> bool {
    let prefix = format!("{folder}/");
    by_path
        .keys()
        .any(|path| path == folder || path.starts_with(&prefix))
}

/// What `.gitignore` files do to a vault's notes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GitignoreCounts {
    /// Notes they'd take out. What's hidden or in `exclude` is out anyway, so
    /// it doesn't count.
    pub removed: usize,
    /// Those of them that `include` brings back.
    pub restored: usize,
}

/// Counts what [`walk`] finds or misses because of `.gitignore`, in one pass.
/// It goes where `walk` doesn't, into ignored folders, to see what's in them.
pub fn gitignore_counts(vault: &Path, exclusions: &Exclusions) -> GitignoreCounts {
    let mut counts = GitignoreCounts::default();
    count_ignored(vault, "", false, exclusions, &mut counts);
    counts
}

/// `ignored` is whether `folder` is, which goes for everything in it.
fn count_ignored(
    vault: &Path,
    folder: &str,
    ignored: bool,
    exclusions: &Exclusions,
    counts: &mut GitignoreCounts,
) {
    let Ok(entries) = fs::read_dir(vault.join(folder)) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = match folder {
            "" => name.clone(),
            _ => format!("{folder}/{name}"),
        };
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if exclusions.barred(&path, kind.is_dir()).is_some() {
            continue;
        }
        let ignored = ignored || exclusions.gitignored(&path, kind.is_dir()).is_some();
        if kind.is_dir() {
            count_ignored(vault, &path, ignored, exclusions, counts);
        } else if kind.is_file() && is_note_path(&path) && ignored {
            counts.removed += 1;
            counts.restored += usize::from(exclusions.includes(&path, false));
        }
    }
}

/// A top-level folder that isn't excluded itself, yet holds markdown and no
/// note kbx reads: `kbx init` makes a scope of it, and nothing says it's empty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmptiedFolder {
    pub folder: String,
    /// Its markdown files outside hidden folders, from the vault root.
    pub files: Vec<String>,
    /// Why they're left out, with how many each, the commonest first.
    pub reasons: Vec<(Excluded, usize)>,
    /// Some that `exclude` keeps out are ignored by a `.gitignore` too, which
    /// `exclude` is checked before: taking them out of `exclude` isn't enough.
    pub ignored_beneath: bool,
}

/// The [`EmptiedFolder`]s of `vault`, by name.
pub fn emptied_folders(vault: &Path, exclusions: &Exclusions) -> Vec<EmptiedFolder> {
    let folders = visible_folders(vault).into_iter();
    let folders = folders.filter(|folder| exclusions.why(folder, true).is_none());
    folders
        .filter_map(|folder| emptied_folder(vault, exclusions, &folder))
        .collect()
}

/// `folder` as an [`EmptiedFolder`], if it is one. A folder with a note kbx
/// reads costs only the walk to that note.
pub fn emptied_folder(
    vault: &Path,
    exclusions: &Exclusions,
    folder: &str,
) -> Option<EmptiedFolder> {
    if reads_a_note(vault, folder, exclusions) {
        return None;
    }
    let mut found = Vec::new();
    excluded_in(vault, folder, None, exclusions, &mut found);
    if found.is_empty() {
        return None;
    }
    let mut reasons: Vec<(Excluded, usize)> = Vec::new();
    for (_, why) in &found {
        match reasons.iter_mut().find(|(seen, _)| seen == why) {
            Some((_, count)) => *count += 1,
            None => reasons.push((why.clone(), 1)),
        }
    }
    reasons.sort_by_key(|(why, count)| (usize::MAX - count, why.to_string()));
    let ignored_beneath = found.iter().any(|(path, why)| {
        matches!(why, Excluded::Listed(_)) && exclusions.ignored_beneath(path, false)
    });
    Some(EmptiedFolder {
        folder: folder.to_string(),
        files: found.into_iter().map(|(path, _)| path).collect(),
        reasons,
        ignored_beneath,
    })
}

/// Whether [`walk`] would find a note under `folder`, stopping at the first.
fn reads_a_note(vault: &Path, folder: &str, exclusions: &Exclusions) -> bool {
    let Ok(entries) = fs::read_dir(vault.join(folder)) else {
        return false;
    };
    for entry in entries.flatten() {
        let path = format!("{folder}/{}", entry.file_name().to_string_lossy());
        let found = match entry.file_type() {
            Ok(kind) if kind.is_dir() => {
                exclusions.entry(&path, true).is_none() && reads_a_note(vault, &path, exclusions)
            }
            Ok(kind) => {
                kind.is_file() && is_note_path(&path) && exclusions.entry(&path, false).is_none()
            }
            Err(_) => false,
        };
        if found {
            return true;
        }
    }
    false
}

/// Collects the markdown under `folder` outside hidden folders that kbx leaves
/// out, with why. `why` is the folder's own reason, which goes for all of it.
fn excluded_in(
    vault: &Path,
    folder: &str,
    why: Option<&Excluded>,
    exclusions: &Exclusions,
    found: &mut Vec<(String, Excluded)>,
) {
    let Ok(entries) = fs::read_dir(vault.join(folder)) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = format!("{folder}/{name}");
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() && !name.starts_with('.') {
            let why = why.cloned().or_else(|| exclusions.entry(&path, true));
            excluded_in(vault, &path, why.as_ref(), exclusions, found);
        } else if kind.is_file() && is_note_path(&path) {
            let why = why.cloned().or_else(|| exclusions.entry(&path, false));
            found.extend(why.map(|why| (path, why)));
        }
    }
}

/// How many markdown files `vault` holds outside hidden folders, whether or not
/// `exclude` and `.gitignore` let the index read them.
pub fn count_note_files(vault: &Path) -> usize {
    let mut found = Vec::new();
    visible_notes(vault, "", &mut found);
    found.len()
}

/// Collects what [`walk`] would with nothing excluded but hidden paths.
fn visible_notes(vault: &Path, folder: &str, found: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(vault.join(folder)) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = match folder {
            "" => name.clone(),
            _ => format!("{folder}/{name}"),
        };
        match entry.file_type() {
            Ok(kind) if kind.is_dir() && !name.starts_with('.') => {
                visible_notes(vault, &path, found);
            }
            Ok(kind) if kind.is_file() && is_note_path(&path) => found.push(path),
            _ => {}
        }
    }
}

/// Whether a path from the vault root, with `/` separators, is one the index
/// reads: a markdown file outside hidden folders.
pub fn is_note_path(path: &str) -> bool {
    let visible = path.split('/').all(|part| !part.starts_with('.'));
    let extension = path.rsplit_once('.').map(|(_, extension)| extension);
    visible && extension.is_some_and(|e| e.eq_ignore_ascii_case("md"))
}

/// A `files` row, as far as deciding what to do with a file needs it.
struct Indexed {
    id: String,
    content_hash: String,
    fm_hash: String,
    mtime_ns: Option<i64>,
    size: Option<i64>,
    indexed_at: i64,
}

fn load_indexed(conn: &Connection) -> rusqlite::Result<BTreeMap<String, Indexed>> {
    let mut statement = conn
        .prepare("SELECT path, id, content_hash, fm_hash, mtime_ns, size, indexed_at FROM files")?;
    let rows = statement.query_map([], |row| {
        let file = Indexed {
            id: row.get(1)?,
            content_hash: row.get(2)?,
            fm_hash: row.get(3)?,
            mtime_ns: row.get(4)?,
            size: row.get(5)?,
            indexed_at: row.get::<_, Option<i64>>(6)?.unwrap_or(0),
        };
        Ok((row.get::<_, String>(0)?, file))
    })?;
    rows.collect()
}

/// Outcome of reading, stat-checking, hashing, and parsing one file outside
/// the SQLite write transaction.
enum PreparedFile {
    Unchanged,
    Gone,
    /// Transient OS/IO read failure (e.g. `EPERM`/`EDEADLK`): keep existing rows.
    UnreadablePreserve {
        error: String,
    },
    /// Readable file that is invalid UTF-8 or fails frontmatter/note parsing.
    InvalidDrop {
        error: String,
        cause: Cause,
    },
    Parsed {
        note: Box<Note>,
        src: String,
        content_hash: String,
        mtime: i64,
        mtime_ns: i64,
        size: i64,
    },
}

fn prepare_file(
    vault: &Path,
    path: &str,
    known: Option<&Indexed>,
    force: bool,
    defaults: &TypeDefaults,
) -> PreparedFile {
    let full = vault.join(path);
    let metadata = match fs::metadata(&full) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return PreparedFile::Gone,
        Err(error) => {
            return PreparedFile::UnreadablePreserve {
                error: error.to_string(),
            };
        }
    };
    let size = metadata.len() as i64;
    let modified = metadata.modified().ok();
    let mtime = modified.map_or(0, unix_seconds);
    let mtime_ns = modified.map_or(0, unix_nanos);

    // Classic racy-clean stat fast path: skip reading/hashing when (mtime_ns,
    // size) match and the file's mtime is strictly older than `indexed_at`.
    if !force
        && let Some(known) = known
        && mtime > 0
        && mtime < known.indexed_at
        && known.mtime_ns == Some(mtime_ns)
        && known.size == Some(size)
    {
        return PreparedFile::Unchanged;
    }

    let bytes = match fs::read(&full) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return PreparedFile::Gone,
        Err(error) => {
            return PreparedFile::UnreadablePreserve {
                error: error.to_string(),
            };
        }
    };
    let content_hash = sha256(&bytes);
    if !force && known.is_some_and(|file| file.content_hash == content_hash) {
        return PreparedFile::Unchanged;
    }
    let src = match String::from_utf8(bytes) {
        Ok(src) => src,
        Err(error) => {
            return PreparedFile::InvalidDrop {
                error: error.to_string(),
                cause: unreadable(),
            };
        }
    };
    match parse_note_with(path, &src, defaults) {
        Ok(note) => PreparedFile::Parsed {
            note: Box::new(note),
            src,
            content_hash,
            mtime,
            mtime_ns,
            size,
        },
        Err(error) => {
            let cause = error.cause();
            PreparedFile::InvalidDrop {
                error: error.to_string(),
                cause,
            }
        }
    }
}

/// The state of a run. `by_path` and `by_id` mirror `files` as it changes.
struct Run<'a> {
    tx: &'a Transaction<'a>,
    force: bool,
    ontology: &'a Ontology,
    now: i64,
    by_path: BTreeMap<String, Indexed>,
    by_id: HashMap<String, String>,
    accepted_types: HashMap<String, String>,
    report: IndexReport,
    /// Something links resolve against, or a link itself, changed.
    dirty: bool,
}

impl<'a> Run<'a> {
    fn new(
        tx: &'a Transaction<'a>,
        force: bool,
        ontology: &'a Ontology,
    ) -> rusqlite::Result<Run<'a>> {
        let by_path = load_indexed(tx)?;
        let by_id = by_path
            .iter()
            .map(|(path, file)| (file.id.clone(), path.clone()))
            .collect();
        let accepted_types = if has_type_tables(tx)? {
            let mut stmt = tx.prepare("SELECT note_id, class FROM accepted_types")?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            rows.collect::<rusqlite::Result<HashMap<_, _>>>()?
        } else {
            HashMap::new()
        };
        Ok(Run {
            tx,
            force,
            ontology,
            now: unix_seconds(SystemTime::now()),
            by_path,
            by_id,
            accepted_types,
            report: IndexReport::default(),
            dirty: false,
        })
    }

    fn apply_prepared(
        &mut self,
        vault: &Path,
        path: &str,
        item: PreparedFile,
    ) -> rusqlite::Result<()> {
        match item {
            PreparedFile::Unchanged => {
                self.report.unchanged += 1;
                Ok(())
            }
            PreparedFile::Gone => self.forget(path),
            PreparedFile::UnreadablePreserve { error } => {
                warn!("{path}: {error}; preserving previously indexed rows");
                self.report.failed += 1;
                self.report.leave_out(
                    path,
                    Cause::Invalid(format!("the file can't be read: {error}")),
                );
                Ok(())
            }
            PreparedFile::InvalidDrop { error, cause } => self.fail(path, error, cause),
            PreparedFile::Parsed {
                note,
                src,
                content_hash,
                mtime,
                mtime_ns,
                size,
            } => self.write_note(vault, &note, &src, &content_hash, mtime, mtime_ns, size),
        }
    }

    /// A note that cannot be parsed has no rows, as if its file weren't there.
    fn fail(&mut self, path: &str, error: impl Display, cause: Cause) -> rusqlite::Result<()> {
        warn!("{path}: {error}");
        self.report.failed += 1;
        self.report.leave_out(path, cause);
        self.forget(path)
    }

    /// Drops a file's rows. Its edges go when [`relink`] runs.
    fn forget(&mut self, path: &str) -> rusqlite::Result<()> {
        let Some(file) = self.by_path.remove(path) else {
            return Ok(());
        };
        self.by_id.remove(&file.id);
        self.tx
            .execute("DELETE FROM files WHERE path = ?", [path])?;
        for table in ["aliases", "sections", "blocks"] {
            let sql = format!("DELETE FROM {table} WHERE id = ?");
            self.tx.execute(&sql, [&file.id])?;
        }
        self.tx
            .execute("DELETE FROM links WHERE src = ?", [&file.id])?;
        self.report.removed += 1;
        self.report.changed.insert(path.to_string());
        self.dirty = true;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn write_note(
        &mut self,
        vault: &Path,
        note: &Note,
        src: &str,
        content_hash: &str,
        mtime: i64,
        mtime_ns: i64,
        size: i64,
    ) -> rusqlite::Result<()> {
        let path = note.path.to_string_lossy().into_owned();
        if self.by_path.get(&path).is_some_and(|f| f.id != note.id) {
            self.forget(&path)?;
        }
        // `files.id` is unique. Live paths beat underscore folders and
        // backup/archive/copy paths, with the lowest path breaking ties, so an
        // incremental run agrees with a rebuild and with `Vault::new`. A holder
        // that's gone from disk, outside the paths of this run, has no claim.
        if let Some(holder) = self.by_id.get(&note.id).filter(|h| **h != path).cloned() {
            let on_disk = vault.join(&holder).is_file();
            if on_disk && duplicate_rank(&holder) <= duplicate_rank(&path) {
                warn!(
                    "{path}: id {} is already kept by {holder}, skipping",
                    note.id
                );
                self.report.skipped += 1;
                self.report.leave_out(&path, Cause::DuplicateId);
                self.report.record_duplicate(&note.id, &holder, &path);
                return Ok(());
            }
            if on_disk {
                warn!("{holder}: id {} is now kept by {path}, skipping", note.id);
                self.report.skipped += 1;
                self.report.leave_out(&holder, Cause::DuplicateId);
                self.report.record_duplicate(&note.id, &path, &holder);
            }
            self.forget(&holder)?;
        }

        let fm_hash = match split_frontmatter(src) {
            Ok(Some(frontmatter)) => sha256(frontmatter.yaml.as_bytes()),
            _ => String::new(),
        };
        let known = self.by_path.get(&path);
        let fm_changed = self.force || known.is_none_or(|file| file.fm_hash != fm_hash);
        if known.is_none() {
            self.dirty = true;
        }

        let scope = path.split_once('/').map(|(scope, _)| scope);
        let effective_class = if note.inferred.class {
            self.accepted_types
                .get(&note.id)
                .map(String::as_str)
                .unwrap_or(note.class.as_str())
        } else {
            if self.accepted_types.remove(&note.id).is_some() {
                self.tx
                    .execute("DELETE FROM accepted_types WHERE note_id = ?", [&note.id])?;
            }
            note.class.as_str()
        };
        let stored_class = self
            .ontology
            .resolve_class(effective_class)
            .unwrap_or(effective_class);
        self.tx.execute(
            "INSERT INTO files (path, id, type, title, content_hash, fm_hash, mtime, mtime_ns, size, scope, indexed_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(path) DO UPDATE SET type = excluded.type, title = excluded.title,
                 content_hash = excluded.content_hash, fm_hash = excluded.fm_hash,
                 mtime = excluded.mtime, mtime_ns = excluded.mtime_ns, size = excluded.size,
                 scope = excluded.scope, indexed_at = excluded.indexed_at",
            params![path, note.id, stored_class, note.title, content_hash, fm_hash, mtime, mtime_ns, size, scope, self.now],
        )?;
        if fm_changed {
            self.sync_aliases(note)?;
            let links = frontmatter_links(note, self.ontology);
            self.sync_links(&note.id, FRONTMATTER, &links)?;
        }
        self.sync_sections(note, src)?;
        self.sync_blocks(note)?;
        self.sync_links(&note.id, INLINE, &inline_links(note))?;
        self.sync_lock(note, src)?;

        self.by_id.insert(note.id.clone(), path.clone());
        self.report.changed.insert(path.clone());
        self.by_path.insert(
            path,
            Indexed {
                id: note.id.clone(),
                content_hash: content_hash.to_string(),
                fm_hash,
                mtime_ns: Some(mtime_ns),
                size: Some(size),
                indexed_at: self.now,
            },
        );
        self.report.indexed += 1;
        self.report.inferred += usize::from(note.inferred.any());
        Ok(())
    }

    /// Keeps `locks` in line with `kbx.reviewed`. A date it hasn't seen sets the
    /// baseline; the same date keeps it, so that a rebuild can't relock a note.
    /// A lock held in `.kbx/` has no date in the note, and follows its content;
    /// a date in the note takes it over.
    fn sync_lock(&self, note: &Note, src: &str) -> rusqlite::Result<()> {
        let Some(date) = reviewed(note) else {
            self.tx
                .execute("DELETE FROM locks WHERE id = ? AND held = 0", [&note.id])?;
            self.tx.execute(
                "UPDATE locks SET current = ? WHERE id = ?",
                params![user_content(src), note.id],
            )?;
            return Ok(());
        };
        self.tx.execute(
            "INSERT INTO locks (id, reviewed, baseline, current) VALUES (?1, ?2, ?3, ?3)
             ON CONFLICT(id) DO UPDATE SET current = excluded.current,
                 baseline = CASE WHEN reviewed = excluded.reviewed THEN baseline
                     ELSE excluded.baseline END,
                 reviewed = excluded.reviewed, held = 0",
            params![note.id, date, user_content(src)],
        )?;
        Ok(())
    }

    fn sync_aliases(&mut self, note: &Note) -> rusqlite::Result<()> {
        let wanted: BTreeSet<&String> = note.aliases.iter().collect();
        let mut statement = self.tx.prepare("SELECT alias FROM aliases WHERE id = ?")?;
        let rows = statement.query_map([&note.id], |row| row.get::<_, String>(0))?;
        let stored = rows.collect::<rusqlite::Result<BTreeSet<_>>>()?;
        if wanted.iter().copied().eq(stored.iter()) {
            return Ok(());
        }
        self.tx
            .execute("DELETE FROM aliases WHERE id = ?", [&note.id])?;
        for alias in wanted {
            self.tx.execute(
                "INSERT INTO aliases (alias, id) VALUES (?, ?)",
                [alias, &note.id],
            )?;
        }
        self.dirty = true;
        Ok(())
    }

    /// Writes only the sections that differ, so an edit to one section leaves
    /// the rows of the others alone.
    fn sync_sections(&self, note: &Note, src: &str) -> rusqlite::Result<()> {
        let mut statement = self.tx.prepare(
            "SELECT key, heading_path, block_id, start_line, end_line, text_hash, tokens
             FROM sections WHERE id = ?",
        )?;
        let rows = statement.query_map([&note.id], |row| {
            let section = SectionRow {
                heading_path: row.get(1)?,
                block_id: row.get(2)?,
                start_line: row.get(3)?,
                end_line: row.get(4)?,
                text_hash: row.get(5)?,
                tokens: row.get(6)?,
            };
            Ok((row.get::<_, String>(0)?, section))
        })?;
        let mut stored = rows.collect::<rusqlite::Result<HashMap<_, _>>>()?;

        for section in &note.sections {
            let key = section.key.to_string();
            let text = &src[section.byte_range.clone()];
            let row = SectionRow {
                heading_path: section.slug_path.clone(),
                block_id: section.heading_block().map(|block| block.id.clone()),
                start_line: section.start_line as i64,
                end_line: section.end_line as i64,
                text_hash: sha256(text.as_bytes()),
                tokens: estimate_tokens(text),
            };
            if stored.remove(&key).as_ref() == Some(&row) {
                continue;
            }
            self.tx.execute(
                "INSERT INTO sections (key, id, heading_path, block_id, start_line, end_line, text_hash, tokens)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT(key) DO UPDATE SET heading_path = excluded.heading_path,
                     block_id = excluded.block_id, start_line = excluded.start_line,
                     end_line = excluded.end_line, text_hash = excluded.text_hash,
                     tokens = excluded.tokens",
                params![
                    key, note.id, row.heading_path, row.block_id, row.start_line, row.end_line,
                    row.text_hash, row.tokens
                ],
            )?;
        }
        for key in stored.keys() {
            self.tx
                .execute("DELETE FROM sections WHERE key = ?", [key])?;
        }
        Ok(())
    }

    fn sync_blocks(&self, note: &Note) -> rusqlite::Result<()> {
        // An anchor can only mean one block, so the first with an id keeps it.
        let mut wanted: BTreeMap<String, (String, i64, i64)> = BTreeMap::new();
        for section in &note.sections {
            for block in &section.blocks {
                wanted.entry(block.id.clone()).or_insert((
                    section.key.to_string(),
                    block.start_line as i64,
                    block.end_line as i64,
                ));
            }
        }
        let mut statement = self.tx.prepare(
            "SELECT block_id, section_key, start_line, end_line FROM blocks WHERE id = ?",
        )?;
        let rows = statement.query_map([&note.id], |row| {
            Ok((row.get(0)?, (row.get(1)?, row.get(2)?, row.get(3)?)))
        })?;
        let stored = rows.collect::<rusqlite::Result<BTreeMap<_, _>>>()?;
        if stored == wanted {
            return Ok(());
        }
        self.tx
            .execute("DELETE FROM blocks WHERE id = ?", [&note.id])?;
        for (block_id, (section_key, start_line, end_line)) in &wanted {
            self.tx.execute(
                "INSERT INTO blocks (id, block_id, section_key, start_line, end_line)
                 VALUES (?, ?, ?, ?, ?)",
                params![note.id, block_id, section_key, start_line, end_line],
            )?;
        }
        Ok(())
    }

    fn sync_links(&mut self, src: &str, origin: &str, wanted: &[LinkRow]) -> rusqlite::Result<()> {
        let mut statement = self.tx.prepare(
            "SELECT key, target, fragment, src_section, line FROM links
             WHERE src = ? AND origin = ? ORDER BY rowid",
        )?;
        let rows = statement.query_map([src, origin], |row| {
            Ok(LinkRow {
                key: row.get(0)?,
                target: row.get(1)?,
                fragment: row.get(2)?,
                src_section: row.get(3)?,
                line: row.get(4)?,
            })
        })?;
        let stored = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        if stored == wanted {
            return Ok(());
        }
        self.tx.execute(
            "DELETE FROM links WHERE src = ? AND origin = ?",
            [src, origin],
        )?;
        for link in wanted {
            self.tx.execute(
                "INSERT INTO links (src, key, target, fragment, origin, src_section, line)
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
                params![
                    src,
                    link.key,
                    link.target,
                    link.fragment,
                    origin,
                    link.src_section,
                    link.line
                ],
            )?;
        }
        self.dirty = true;
        Ok(())
    }
}

#[derive(PartialEq)]
struct SectionRow {
    heading_path: String,
    block_id: Option<String>,
    start_line: i64,
    end_line: i64,
    text_hash: String,
    tokens: i64,
}

#[derive(PartialEq)]
struct LinkRow {
    key: String,
    target: String,
    fragment: Option<String>,
    src_section: Option<String>,
    line: i64,
}

fn frontmatter_links(note: &Note, ontology: &Ontology) -> Vec<LinkRow> {
    let mut rows = Vec::new();
    for entry in &note.relations {
        if ontology
            .lookup(&entry.key)
            .is_some_and(|r| r.relation.value_format == ValueFormat::Id)
        {
            continue;
        }
        for link in &entry.links {
            rows.push(LinkRow {
                key: entry.key.clone(),
                target: link.target.clone(),
                fragment: link.fragment.clone(),
                src_section: None,
                line: link.line as i64,
            });
        }
    }
    for property in &note.properties {
        let Some(relation) = ontology.lookup(&property.key) else {
            continue;
        };
        if relation.relation.value_format == ValueFormat::Wikilink {
            continue;
        }
        let Some(links) = extract_property_links(
            &property.value,
            property.line,
            relation.relation.value_format,
        ) else {
            continue;
        };
        for link in links {
            rows.push(LinkRow {
                key: property.key.clone(),
                target: link.target,
                fragment: link.fragment,
                src_section: None,
                line: link.line as i64,
            });
        }
    }
    rows
}

fn inline_links(note: &Note) -> Vec<LinkRow> {
    let links = note.sections.iter().flat_map(|section| {
        section.mentions.iter().map(|link| LinkRow {
            key: MENTIONS.to_string(),
            target: link.target.clone(),
            fragment: link.fragment.clone(),
            src_section: Some(section.key.to_string()),
            line: link.line as i64,
        })
    });
    links.collect()
}

type EdgeKey = (String, String, String, &'static str);

#[derive(PartialEq)]
struct EdgeRow {
    inverse_of: Option<String>,
    weight: Option<f64>,
    src_section: Option<String>,
    line: Option<i64>,
}

/// Resolves every stored link again and brings `edges` in line with the
/// result. Resolution depends on the whole vault, so this can't be limited to
/// the files that changed.
fn relink(tx: &Transaction<'_>, ontology: &Ontology) -> rusqlite::Result<()> {
    let (resolver, ids) = load_resolver(tx)?;
    let mut wanted: BTreeMap<EdgeKey, EdgeRow> = BTreeMap::new();
    let mut moved = Vec::new();

    let mut statement = tx.prepare(
        "SELECT rowid, src, key, target, origin, src_section, line, dst FROM links
         ORDER BY src, line, rowid",
    )?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let (rowid, src, key): (i64, String, String) = (row.get(0)?, row.get(1)?, row.get(2)?);
        let target: String = row.get(3)?;
        let origin: String = row.get(4)?;
        let src_section: Option<String> = row.get(5)?;
        let line: i64 = row.get(6)?;
        let stored: Option<String> = row.get(7)?;

        let dst = resolver.resolve(&target).map(|(index, _)| &ids[index]);
        if dst != stored.as_ref() {
            moved.push((rowid, dst.cloned()));
        }
        let Some(dst) = dst else { continue };

        let (origin, rel_key, inverse_of, weight) = if origin == INLINE {
            (INLINE, key, None, None)
        } else {
            let relation = ontology.lookup(&key);
            let canonical_rel = match relation {
                Some(r) if r.inverted => key,
                Some(r) => r.name.to_string(),
                None => key,
            };
            let inverse_of = relation.filter(|r| r.inverted).map(|r| r.name.to_string());
            (
                FRONTMATTER,
                canonical_rel,
                inverse_of,
                relation.map(|r| r.relation.weight),
            )
        };
        // Several links to one note are one edge; the first says where.
        wanted
            .entry((src, dst.clone(), rel_key, origin))
            .or_insert(EdgeRow {
                inverse_of,
                weight,
                src_section,
                line: Some(line),
            });
    }
    drop(rows);
    drop(statement);
    for (rowid, dst) in moved {
        tx.execute(
            "UPDATE links SET dst = ? WHERE rowid = ?",
            params![dst, rowid],
        )?;
    }

    fold_accepted(tx, &mut wanted, ontology, &ids)?;
    derive_inverses(&mut wanted, ontology);
    write_edges(tx, &wanted)
}

/// Adds the relations accepted in `.kbx/` to the frontmatter's. A note that
/// states one, from either end, wins: its row goes, and from then on the note
/// is all there is to the relation, so taking the link out takes the relation
/// out. Its candidate goes too, or that decision would hide the pair if it's
/// proposed again. One with a note missing from the index waits there and has no edge.
fn fold_accepted(
    tx: &Transaction<'_>,
    wanted: &mut BTreeMap<EdgeKey, EdgeRow>,
    ontology: &Ontology,
    ids: &[String],
) -> rusqlite::Result<()> {
    let notes: BTreeSet<&String> = ids.iter().collect();
    let mut statement = tx.prepare("SELECT src, dst, rel FROM accepted")?;
    let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
    let rows = rows.collect::<rusqlite::Result<Vec<(String, String, String)>>>()?;
    for (src, dst, rel) in rows {
        if !notes.contains(&src) || !notes.contains(&dst) {
            continue;
        }
        let forward = (src.clone(), dst.clone(), rel.clone(), FRONTMATTER);
        let backward = mirror(ontology, &rel)
            .map(|name| (dst.clone(), src.clone(), name.to_string(), FRONTMATTER));
        if wanted.contains_key(&forward) || backward.is_some_and(|key| wanted.contains_key(&key)) {
            tx.execute(
                "DELETE FROM candidates WHERE cid IN
                     (SELECT cid FROM accepted WHERE src = ?1 AND dst = ?2 AND rel = ?3)",
                [&src, &dst, &rel],
            )?;
            tx.execute(
                "DELETE FROM accepted WHERE src = ? AND dst = ? AND rel = ?",
                [&src, &dst, &rel],
            )?;
            continue;
        }
        let (key, row) = accepted_edge(ontology, src, dst, rel);
        wanted.insert(key, row);
    }
    Ok(())
}

fn accepted_edge(ontology: &Ontology, src: String, dst: String, rel: String) -> (EdgeKey, EdgeRow) {
    let relation = ontology.lookup(&rel);
    let row = EdgeRow {
        inverse_of: relation.filter(|r| r.inverted).map(|r| r.name.to_string()),
        weight: relation.map(|r| r.relation.weight),
        src_section: None,
        line: None,
    };
    ((src, dst, rel, KBX), row)
}

/// The key that reads `rel` from the other end.
pub(crate) fn mirror<'a>(ontology: &'a Ontology, rel: &str) -> Option<&'a str> {
    let relation = ontology.lookup(rel)?;
    Some(match relation.inverted {
        true => relation.name,
        false => relation.relation.inverse.as_str(),
    })
}

/// Adds the edges of one accepted relation as [`relink`] would, which a run
/// that finds nothing changed doesn't get to.
pub(crate) fn link_accepted(
    tx: &Transaction<'_>,
    ontology: &Ontology,
    src: &str,
    dst: &str,
    rel: &str,
) -> rusqlite::Result<()> {
    let (key, row) = accepted_edge(ontology, src.into(), dst.into(), rel.into());
    let mut wanted = BTreeMap::from([(key, row)]);
    derive_inverses(&mut wanted, ontology);
    for ((src, dst, rel, origin), edge) in &wanted {
        // The note at the other end may state the mirror itself.
        let stated: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM edges WHERE src = ?1 AND dst = ?2 AND rel = ?3
                 AND origin IN ('frontmatter', 'kbx'))",
            [src, dst, rel],
            |row| row.get(0),
        )?;
        if *origin == DERIVED && stated {
            continue;
        }
        tx.execute(
            "INSERT OR IGNORE INTO edges (src, dst, rel, inverse_of, weight, origin) VALUES (?, ?, ?, ?, ?, ?)",
            params![src, dst, rel, edge.inverse_of, edge.weight, origin],
        )?;
    }
    Ok(())
}

/// Takes out what [`link_accepted`] put in. A mirror the frontmatter holds up
/// stays.
pub(crate) fn unlink_accepted(
    tx: &Transaction<'_>,
    ontology: &Ontology,
    src: &str,
    dst: &str,
    rel: &str,
) -> rusqlite::Result<()> {
    tx.execute(
        "DELETE FROM edges WHERE src = ? AND dst = ? AND rel = ? AND origin = 'kbx'",
        [src, dst, rel],
    )?;
    if let Some(name) = mirror(ontology, rel) {
        tx.execute(
            "DELETE FROM edges WHERE src = ?1 AND dst = ?2 AND rel = ?3 AND origin = 'derived'
             AND NOT EXISTS (SELECT 1 FROM edges WHERE src = ?2 AND dst = ?1 AND rel = ?4
                 AND origin = 'frontmatter')",
            [dst, src, name, rel],
        )?;
    }
    Ok(())
}

pub(crate) fn load_resolver(conn: &Connection) -> rusqlite::Result<(Resolver, Vec<String>)> {
    let mut aliases: HashMap<String, Vec<String>> = HashMap::new();
    let mut statement = conn.prepare("SELECT id, alias FROM aliases")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        aliases.entry(row.get(0)?).or_default().push(row.get(1)?);
    }
    drop(rows);

    let mut resolver = Resolver::default();
    let mut ids = Vec::new();
    let mut statement = conn.prepare("SELECT id, path FROM files")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let (id, path): (String, String) = (row.get(0)?, row.get(1)?);
        let names = aliases.get(&id).map_or(&[][..], Vec::as_slice);
        resolver.add(ids.len(), &id, Path::new(&path), names);
        ids.push(id);
    }
    Ok((resolver, ids))
}

/// Adds the mirror of each stated edge, unless the target note states it itself
/// or it's accepted that way too. `inverse_of` is set on a row that reads a
/// relation backwards.
fn derive_inverses(wanted: &mut BTreeMap<EdgeKey, EdgeRow>, ontology: &Ontology) {
    let mut derived = Vec::new();
    for ((src, dst, rel, origin), row) in wanted.iter() {
        let stated = *origin == FRONTMATTER || *origin == KBX;
        let Some(relation) = ontology.lookup(rel).filter(|_| stated) else {
            continue;
        };
        let (mirror, inverse_of) = if relation.inverted {
            (relation.name, None)
        } else {
            (relation.relation.inverse.as_str(), Some(relation.name))
        };
        let stated = |origin| (dst.clone(), src.clone(), mirror.to_string(), origin);
        if !wanted.contains_key(&stated(FRONTMATTER)) && !wanted.contains_key(&stated(KBX)) {
            let edge = EdgeRow {
                inverse_of: inverse_of.map(str::to_string),
                weight: row.weight,
                src_section: None,
                line: None,
            };
            derived.push((
                (dst.clone(), src.clone(), mirror.to_string(), DERIVED),
                edge,
            ));
        }
    }
    wanted.extend(derived);
}

/// Writes the difference between `wanted` and `edges`.
fn write_edges(tx: &Transaction<'_>, wanted: &BTreeMap<EdgeKey, EdgeRow>) -> rusqlite::Result<()> {
    let mut statement = tx.prepare(
        "SELECT src, dst, rel, origin, inverse_of, weight, src_section, line FROM edges",
    )?;
    let rows = statement.query_map([], |row| {
        let edge = EdgeRow {
            inverse_of: row.get(4)?,
            weight: row.get(5)?,
            src_section: row.get(6)?,
            line: row.get(7)?,
        };
        let key: (String, String, String, String) =
            (row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?);
        Ok((key, edge))
    })?;
    let mut stored = rows.collect::<rusqlite::Result<BTreeMap<_, _>>>()?;

    for ((src, dst, rel, origin), edge) in wanted {
        let key = (src.clone(), dst.clone(), rel.clone(), origin.to_string());
        if stored.remove(&key).as_ref() == Some(edge) {
            continue;
        }
        tx.execute(
            "INSERT INTO edges (src, dst, rel, inverse_of, weight, origin, src_section, line)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(src, dst, rel, origin) DO UPDATE SET inverse_of = excluded.inverse_of,
                 weight = excluded.weight, src_section = excluded.src_section, line = excluded.line",
            params![src, dst, rel, edge.inverse_of, edge.weight, origin, edge.src_section, edge.line],
        )?;
    }
    for (src, dst, rel, origin) in stored.keys() {
        tx.execute(
            "DELETE FROM edges WHERE src = ? AND dst = ? AND rel = ? AND origin = ?",
            [src, dst, rel, origin],
        )?;
    }
    Ok(())
}

/// What says whether a note's inferred class could differ from the last run's.
fn defaults_hash(defaults: &TypeDefaults) -> String {
    sha256(format!("{defaults:?}").as_bytes())
}

fn meta(conn: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row("SELECT v FROM meta WHERE k = ?", [key], |row| row.get(0))
        .optional()
}

fn set_meta(tx: &Transaction<'_>, key: &str, value: &str) -> rusqlite::Result<()> {
    if meta(tx, key)?.as_deref() != Some(value) {
        tx.execute(
            "INSERT INTO meta (k, v) VALUES (?, ?)
             ON CONFLICT(k) DO UPDATE SET v = excluded.v",
            [key, value],
        )?;
    }
    Ok(())
}

pub(crate) fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// About four characters to a token, which is close enough for budgets.
fn estimate_tokens(text: &str) -> i64 {
    text.chars().count().div_ceil(4) as i64
}

fn unix_seconds(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as i64)
}

fn unix_nanos(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_nanos()).ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::EXAMPLE_ONTOLOGY;

    #[test]
    fn concurrent_writer_commit_invalidates_stale_prepared_snapshot() {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join(".kbx/graph.sqlite");
        fs::create_dir_all(db.parent().unwrap()).unwrap();
        let note_path = dir.path().join("alpha.md");
        fs::write(
            &note_path,
            "---\nid: alpha\ntype: Note\ntitle: Version 1\n---\nBody 1\n",
        )
        .unwrap();

        let exclusions = Exclusions::new(dir.path(), &[]).unwrap();
        let defaults = TypeDefaults::default();
        let mut graph_a = Graph::open(&db).unwrap();
        index_vault(
            &mut graph_a,
            dir.path(),
            EXAMPLE_ONTOLOGY,
            &exclusions,
            &defaults,
            &IndexOptions::default(),
        )
        .unwrap();

        // Edit to Version 2 so indexer A prepares Version 2 outside the lock.
        fs::write(
            &note_path,
            "---\nid: alpha\ntype: Note\ntitle: Version 2\n---\nBody 2\n",
        )
        .unwrap();

        let mut attempts = 0usize;
        index_vault_with_hook(
            &mut graph_a,
            dir.path(),
            EXAMPLE_ONTOLOGY,
            &exclusions,
            &defaults,
            &IndexOptions::default(),
            |attempt| {
                attempts += 1;
                if attempt == 0 {
                    // Before A acquires the write lock, a newer edit lands and
                    // concurrent indexer B commits Version 3.
                    fs::write(
                        &note_path,
                        "---\nid: alpha\ntype: Note\ntitle: Version 3\n---\nBody 3\n",
                    )
                    .unwrap();
                    let mut graph_b = Graph::open(&db).unwrap();
                    index_vault(
                        &mut graph_b,
                        dir.path(),
                        EXAMPLE_ONTOLOGY,
                        &exclusions,
                        &defaults,
                        &IndexOptions::default(),
                    )
                    .unwrap();
                }
            },
        )
        .unwrap();

        assert!(
            attempts >= 2,
            "indexer A must detect B's commit and retry preparation instead of writing stale v2"
        );
        let node = graph_a.node("alpha").unwrap().unwrap();
        assert_eq!(node.title, "Version 3");
    }
}

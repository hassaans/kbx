//! Mergeable shared team state stored as one canonical JSON file per decision
//! under `<cluster>/.tm/kb/` (or `--shared-dir`).
//!
//! Because every accepted relation, accepted type, relation review, and type
//! review lives in its own content-keyed file, concurrent edits by different
//! teammates merge cleanly under file sync or git without conflicts, and the
//! device-local SQLite database (`--state-dir` / `.kbx/graph.sqlite`) remains
//! 100% disposable and rebuildable.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use tracing::warn;

use crate::export::Review;
use crate::graph::{Graph, has_accepted_table, has_column, has_type_tables};
use crate::index::{link_accepted, sha256, unlink_accepted};
use crate::infer::DEFAULT_CLASS;
use crate::ontology::Ontology;
use crate::review::AcceptedRelation;

const RELATIONS_DIR: &str = "relations";
const TYPES_DIR: &str = "types";
const REVIEWS_DIR: &str = "reviews";
const TYPE_REVIEWS_DIR: &str = "type-reviews";
const ONTOLOGY_FILE: &str = "ontology.yaml";

/// A mergeable record for an accepted relation stored in `<shared_dir>/relations/`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedAcceptedRelation {
    pub cid: String,
    pub src: String,
    pub dst: String,
    pub rel: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub src_section: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dst_section: Option<String>,
    pub decided_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewer: Option<String>,
}

/// A mergeable record for an accepted note type stored in `<shared_dir>/types/`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedAcceptedType {
    pub note_id: String,
    pub class: String,
    pub decided_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewer: Option<String>,
}

/// A mergeable record for a type review stored in `<shared_dir>/type-reviews/`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedTypeReview {
    pub note_id: String,
    pub class: String,
    pub decision: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub decided_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewer: Option<String>,
}

/// Summary of what [`export_shared_state`] or [`import_shared_state`] processed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SharedSyncReport {
    pub relations: usize,
    pub types: usize,
    pub reviews: usize,
    pub type_reviews: usize,
    pub ontology_copied: bool,
}

/// Why reading or writing shared team state failed.
#[derive(Debug, thiserror::Error)]
pub enum SharedStateError {
    #[error("{0}: {1}")]
    Io(PathBuf, #[source] io::Error),
    #[error("{0}: {1}")]
    Json(PathBuf, #[source] serde_json::Error),
    #[error("database: {0}")]
    Database(#[from] rusqlite::Error),
}

/// Exports accepted relations, accepted types, relation reviews, type reviews
/// (and optionally `ontology.yaml`) from `graph` into mergeable per-record JSON
/// files under `shared_dir`.
///
/// Uses last-write-wins (`decided_at`) against any existing file on disk so an
/// older local cache never overwrites a newer synced teammate decision, and only
/// rewrites files whose bytes actually changed.
pub fn export_shared_state(
    graph: &Graph,
    shared_dir: &Path,
    ontology_path: Option<&Path>,
) -> Result<SharedSyncReport, SharedStateError> {
    let mut report = SharedSyncReport::default();
    let conn = graph.connection();

    if let Some(ont) = ontology_path
        && ont.is_file()
    {
        let target = shared_dir.join(ONTOLOGY_FILE);
        if target != ont {
            let bytes = fs::read(ont).map_err(|e| SharedStateError::Io(ont.to_path_buf(), e))?;
            if write_if_changed(&target, &bytes)? {
                report.ontology_copied = true;
            }
        }
    }

    // 1. Reviews (relation decisions).
    let reviews = graph.reviews()?;
    let mut review_by_key: HashMap<(String, String, String), &Review> = HashMap::new();
    for review in &reviews {
        review_by_key.insert(
            (review.src.clone(), review.dst.clone(), review.rel.clone()),
            review,
        );
        let path = shared_dir.join(REVIEWS_DIR).join(relation_filename(
            &review.src,
            &review.dst,
            &review.rel,
        ));
        if should_write_review(&path, review) {
            let bytes = canonical_json(review, &path)?;
            write_if_changed(&path, &bytes)?;
            report.reviews += 1;
        }
    }

    // 2. Accepted relations.
    let accepted = load_accepted_relations(conn)?;
    let mut active_rel_files: HashMap<String, &SharedAcceptedRelation> = HashMap::new();
    for item in &accepted {
        let filename = relation_filename(&item.src, &item.dst, &item.rel);
        let path = shared_dir.join(RELATIONS_DIR).join(&filename);
        active_rel_files.insert(filename, item);
        if should_write_timestamped::<SharedAcceptedRelation>(&path, item.decided_at, |r| {
            r.decided_at
        }) {
            let bytes = canonical_json(item, &path)?;
            write_if_changed(&path, &bytes)?;
            report.relations += 1;
        }
    }
    // Prune relation files whose latest review decision is no longer `accept`
    // (withdrawn via `reject`/`defer`).
    let relations_dir = shared_dir.join(RELATIONS_DIR);
    if relations_dir.is_dir() {
        for entry in read_json_files::<SharedAcceptedRelation>(&relations_dir)? {
            let (path, existing) = entry;
            let key = (
                existing.src.clone(),
                existing.dst.clone(),
                existing.rel.clone(),
            );
            let filename = relation_filename(&existing.src, &existing.dst, &existing.rel);
            if !active_rel_files.contains_key(&filename)
                && let Some(rev) = review_by_key.get(&key)
                && rev.decision != "accept"
                && rev.decided_at.unwrap_or(0) >= existing.decided_at
            {
                let _ = fs::remove_file(&path);
            }
        }
    }

    // 3. Type reviews.
    let type_reviews = load_type_reviews(conn)?;
    let mut type_review_by_key: HashMap<(String, String), &SharedTypeReview> = HashMap::new();
    for tr in &type_reviews {
        type_review_by_key.insert((tr.note_id.clone(), tr.class.clone()), tr);
        let path = shared_dir
            .join(TYPE_REVIEWS_DIR)
            .join(type_review_filename(&tr.note_id, &tr.class));
        if should_write_timestamped::<SharedTypeReview>(&path, tr.decided_at, |r| r.decided_at) {
            let bytes = canonical_json(tr, &path)?;
            write_if_changed(&path, &bytes)?;
            report.type_reviews += 1;
        }
    }

    // 4. Accepted types.
    let accepted_types = load_accepted_types(conn)?;
    let mut active_type_notes: HashMap<String, &SharedAcceptedType> = HashMap::new();
    for item in &accepted_types {
        let filename = note_filename(&item.note_id);
        let path = shared_dir.join(TYPES_DIR).join(&filename);
        active_type_notes.insert(item.note_id.clone(), item);
        if should_write_timestamped::<SharedAcceptedType>(&path, item.decided_at, |r| r.decided_at)
        {
            let bytes = canonical_json(item, &path)?;
            write_if_changed(&path, &bytes)?;
            report.types += 1;
        }
    }
    let types_dir = shared_dir.join(TYPES_DIR);
    if types_dir.is_dir() {
        for (path, existing) in read_json_files::<SharedAcceptedType>(&types_dir)? {
            if !active_type_notes.contains_key(&existing.note_id)
                && let Some(tr) =
                    type_review_by_key.get(&(existing.note_id.clone(), existing.class.clone()))
                && tr.decision == "reject"
                && tr.decided_at >= existing.decided_at
            {
                let _ = fs::remove_file(&path);
            }
        }
    }

    Ok(report)
}

/// Imports mergeable shared team state from `shared_dir` into `graph`,
/// reconciling with LWW by `decided_at` and re-materializing accepted edges
/// and accepted note types into local SQLite.
pub fn import_shared_state(
    graph: &Graph,
    ontology: &Ontology,
    shared_dir: &Path,
) -> Result<SharedSyncReport, SharedStateError> {
    let mut report = SharedSyncReport::default();
    if !shared_dir.is_dir() {
        return Ok(report);
    }

    let reviews: Vec<Review> = read_json_files::<Review>(&shared_dir.join(REVIEWS_DIR))?
        .into_iter()
        .map(|(_, r)| r)
        .collect();
    if !reviews.is_empty() {
        graph.import_reviews(&reviews)?;
        report.reviews = reviews.len();
    }

    let relations: Vec<SharedAcceptedRelation> =
        read_json_files::<SharedAcceptedRelation>(&shared_dir.join(RELATIONS_DIR))?
            .into_iter()
            .map(|(_, r)| r)
            .collect();
    let type_reviews: Vec<SharedTypeReview> =
        read_json_files::<SharedTypeReview>(&shared_dir.join(TYPE_REVIEWS_DIR))?
            .into_iter()
            .map(|(_, r)| r)
            .collect();
    let accepted_types: Vec<SharedAcceptedType> =
        read_json_files::<SharedAcceptedType>(&shared_dir.join(TYPES_DIR))?
            .into_iter()
            .map(|(_, r)| r)
            .collect();

    let tx = Transaction::new_unchecked(&graph.conn, TransactionBehavior::Immediate)?;

    // Track latest review decision per (src, dst, rel) so stale relation files
    // cannot resurrect withdrawn/rejected relations.
    let mut latest_review: HashMap<(String, String, String), (String, i64)> = HashMap::new();
    {
        let mut stmt = tx.prepare("SELECT src, dst, rel, decision, decided_at FROM reviews")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<i64>>(4)?.unwrap_or(0),
            ))
        })?;
        for row in rows {
            let (src, dst, rel, decision, decided_at) = row?;
            latest_review.insert((src, dst, rel), (decision, decided_at));
        }
    }

    let with_acc_reviewer = has_column(&tx, "accepted", "reviewer")?;
    for rel in &relations {
        if let Some((decision, rev_at)) =
            latest_review.get(&(rel.src.clone(), rel.dst.clone(), rel.rel.clone()))
            && decision != "accept"
            && *rev_at >= rel.decided_at
        {
            unlink_accepted(&tx, ontology, &rel.src, &rel.dst, &rel.rel)?;
            tx.execute(
                "DELETE FROM accepted WHERE src = ? AND dst = ? AND rel = ?",
                params![rel.src, rel.dst, rel.rel],
            )?;
            continue;
        }
        let existing_at: Option<i64> = tx
            .query_row(
                "SELECT decided_at FROM accepted WHERE src = ? AND dst = ? AND rel = ?",
                params![rel.src, rel.dst, rel.rel],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        if existing_at.is_some_and(|at| at > rel.decided_at) {
            continue;
        }
        let relation = AcceptedRelation {
            cid: rel.cid.clone(),
            src: rel.src.clone(),
            dst: rel.dst.clone(),
            rel: rel.rel.clone(),
            src_section: rel.src_section.clone(),
            dst_section: rel.dst_section.clone(),
        };
        if with_acc_reviewer {
            tx.execute(
                "INSERT INTO accepted (cid, src, dst, rel, src_section, dst_section, decided_at, reviewer)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT(src, dst, rel) DO UPDATE SET cid = excluded.cid,
                     src_section = excluded.src_section, dst_section = excluded.dst_section,
                     decided_at = excluded.decided_at,
                     reviewer = coalesce(excluded.reviewer, accepted.reviewer)",
                params![
                    relation.cid,
                    relation.src,
                    relation.dst,
                    relation.rel,
                    relation.src_section,
                    relation.dst_section,
                    rel.decided_at,
                    rel.reviewer
                ],
            )?;
        } else {
            tx.execute(
                "INSERT INTO accepted (cid, src, dst, rel, src_section, dst_section, decided_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT(src, dst, rel) DO UPDATE SET cid = excluded.cid,
                     src_section = excluded.src_section, dst_section = excluded.dst_section,
                     decided_at = excluded.decided_at",
                params![
                    relation.cid,
                    relation.src,
                    relation.dst,
                    relation.rel,
                    relation.src_section,
                    relation.dst_section,
                    rel.decided_at
                ],
            )?;
        }
        // Only materialize edges when both endpoints are currently indexed.
        let both_present: i64 = tx.query_row(
            "SELECT COUNT(*) FROM files WHERE id IN (?1, ?2)",
            params![relation.src, relation.dst],
            |row| row.get(0),
        )?;
        if both_present == 2 || (relation.src == relation.dst && both_present == 1) {
            link_accepted(&tx, ontology, &relation.src, &relation.dst, &relation.rel)?;
        }
        report.relations += 1;
    }

    // Reconcile imported tombstones (reject/defer reviews) against ALL local
    // accepted relations, including ones whose shared relation JSON file was
    // already deleted by the rejecting device.
    let local_accepted: Vec<(String, String, String, i64)> = {
        let mut stmt = tx.prepare("SELECT src, dst, rel, coalesce(decided_at, 0) FROM accepted")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    for (src, dst, rel, acc_at) in local_accepted {
        if let Some((decision, rev_at)) =
            latest_review.get(&(src.clone(), dst.clone(), rel.clone()))
            && decision != "accept"
            && *rev_at >= acc_at
        {
            unlink_accepted(&tx, ontology, &src, &dst, &rel)?;
            tx.execute(
                "DELETE FROM accepted WHERE src = ? AND dst = ? AND rel = ?",
                params![src, dst, rel],
            )?;
        }
    }

    if has_type_tables(&tx)? {
        let with_tr_reviewer = has_column(&tx, "type_reviews", "reviewer")?;
        for tr in &type_reviews {
            if tr.decision != "accept" && tr.decision != "reject" {
                continue;
            }
            if with_tr_reviewer {
                tx.execute(
                    "INSERT INTO type_reviews (note_id, class, decision, reason, decided_at, reviewer)
                     VALUES (?, ?, ?, ?, ?, ?)
                     ON CONFLICT(note_id, class) DO UPDATE SET decision = excluded.decision,
                         reason = excluded.reason, decided_at = excluded.decided_at,
                         reviewer = coalesce(excluded.reviewer, type_reviews.reviewer)
                     WHERE excluded.decided_at >= type_reviews.decided_at",
                    params![
                        tr.note_id,
                        tr.class,
                        tr.decision,
                        tr.reason,
                        tr.decided_at,
                        tr.reviewer
                    ],
                )?;
            } else {
                tx.execute(
                    "INSERT INTO type_reviews (note_id, class, decision, reason, decided_at)
                     VALUES (?, ?, ?, ?, ?)
                     ON CONFLICT(note_id, class) DO UPDATE SET decision = excluded.decision,
                         reason = excluded.reason, decided_at = excluded.decided_at
                     WHERE excluded.decided_at >= type_reviews.decided_at",
                    params![tr.note_id, tr.class, tr.decision, tr.reason, tr.decided_at],
                )?;
            }
            report.type_reviews += 1;
        }

        let mut rejected_types: HashMap<(String, String), i64> = HashMap::new();
        {
            let mut stmt = tx.prepare(
                "SELECT note_id, class, decided_at FROM type_reviews WHERE decision = 'reject'",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })?;
            for row in rows {
                let (note_id, class, decided_at) = row?;
                let canonical = ontology.resolve_class(&class).unwrap_or(&class).to_string();
                let entry = rejected_types
                    .entry((note_id, canonical))
                    .or_insert(i64::MIN);
                if decided_at > *entry {
                    *entry = decided_at;
                }
            }
        }

        let with_at_reviewer = has_column(&tx, "accepted_types", "reviewer")?;
        for item in &accepted_types {
            let canonical = ontology
                .resolve_class(&item.class)
                .unwrap_or(&item.class)
                .to_string();
            if rejected_types
                .get(&(item.note_id.clone(), canonical.clone()))
                .is_some_and(|&rej_at| rej_at >= item.decided_at)
            {
                continue;
            }
            let existing: Option<(String, i64)> = tx
                .query_row(
                    "SELECT class, decided_at FROM accepted_types WHERE note_id = ?",
                    [&item.note_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            if existing
                .as_ref()
                .is_some_and(|(_, at)| *at > item.decided_at)
            {
                continue;
            }
            let prev_class = existing.map(|(c, _)| c);
            if with_at_reviewer {
                tx.execute(
                    "INSERT INTO accepted_types (note_id, class, decided_at, reviewer)
                     VALUES (?, ?, ?, ?)
                     ON CONFLICT(note_id) DO UPDATE SET class = excluded.class,
                         decided_at = excluded.decided_at,
                         reviewer = coalesce(excluded.reviewer, accepted_types.reviewer)
                     WHERE excluded.decided_at >= accepted_types.decided_at",
                    params![item.note_id, canonical, item.decided_at, item.reviewer],
                )?;
            } else {
                tx.execute(
                    "INSERT INTO accepted_types (note_id, class, decided_at)
                     VALUES (?, ?, ?)
                     ON CONFLICT(note_id) DO UPDATE SET class = excluded.class,
                         decided_at = excluded.decided_at
                     WHERE excluded.decided_at >= accepted_types.decided_at",
                    params![item.note_id, canonical, item.decided_at],
                )?;
            }
            // Materialize into `files.type` when the note currently holds the untyped
            // default or the previous accepted type, preserving explicit frontmatter types.
            match prev_class.as_deref() {
                Some(prev) => {
                    tx.execute(
                        "UPDATE files SET type = ?1 WHERE id = ?2 AND (type = ?3 OR type = '' OR type = ?4)",
                        params![canonical, item.note_id, DEFAULT_CLASS, prev],
                    )?;
                }
                None => {
                    tx.execute(
                        "UPDATE files SET type = ?1 WHERE id = ?2 AND (type = ?3 OR type = '')",
                        params![canonical, item.note_id, DEFAULT_CLASS],
                    )?;
                }
            }
            report.types += 1;
        }

        // Reconcile imported type rejections against ALL existing local accepted_types
        // rows, including ones whose shared accepted-type JSON file was deleted.
        let local_types: Vec<(String, String, i64)> = {
            let mut stmt = tx.prepare("SELECT note_id, class, decided_at FROM accepted_types")?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        for (note_id, class, acc_at) in local_types {
            let canonical = ontology.resolve_class(&class).unwrap_or(&class).to_string();
            if rejected_types
                .get(&(note_id.clone(), canonical))
                .is_some_and(|&rej_at| rej_at >= acc_at)
            {
                tx.execute("DELETE FROM accepted_types WHERE note_id = ?", [&note_id])?;
                tx.execute(
                    "UPDATE files SET type = ?1 WHERE id = ?2 AND type = ?3",
                    params![DEFAULT_CLASS, note_id, class],
                )?;
            }
        }
    }

    tx.commit()?;
    Ok(report)
}

fn load_accepted_relations(
    conn: &rusqlite::Connection,
) -> rusqlite::Result<Vec<SharedAcceptedRelation>> {
    if !has_accepted_table(conn)? {
        return Ok(Vec::new());
    }
    let with_reviewer = has_column(conn, "accepted", "reviewer")?;
    let sql = if with_reviewer {
        "SELECT cid, src, dst, rel, src_section, dst_section, decided_at, reviewer
         FROM accepted ORDER BY src, dst, rel"
    } else {
        "SELECT cid, src, dst, rel, src_section, dst_section, decided_at, NULL
         FROM accepted ORDER BY src, dst, rel"
    };
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map([], |row| {
        Ok(SharedAcceptedRelation {
            cid: row.get(0)?,
            src: row.get(1)?,
            dst: row.get(2)?,
            rel: row.get(3)?,
            src_section: row.get(4)?,
            dst_section: row.get(5)?,
            decided_at: row.get::<_, Option<i64>>(6)?.unwrap_or(0),
            reviewer: row.get(7)?,
        })
    })?;
    rows.collect()
}

fn load_accepted_types(conn: &rusqlite::Connection) -> rusqlite::Result<Vec<SharedAcceptedType>> {
    if !has_type_tables(conn)? {
        return Ok(Vec::new());
    }
    let with_reviewer = has_column(conn, "accepted_types", "reviewer")?;
    let sql = if with_reviewer {
        "SELECT note_id, class, decided_at, reviewer FROM accepted_types ORDER BY note_id"
    } else {
        "SELECT note_id, class, decided_at, NULL FROM accepted_types ORDER BY note_id"
    };
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map([], |row| {
        Ok(SharedAcceptedType {
            note_id: row.get(0)?,
            class: row.get(1)?,
            decided_at: row.get(2)?,
            reviewer: row.get(3)?,
        })
    })?;
    rows.collect()
}

fn load_type_reviews(conn: &rusqlite::Connection) -> rusqlite::Result<Vec<SharedTypeReview>> {
    if !has_type_tables(conn)? {
        return Ok(Vec::new());
    }
    let with_reviewer = has_column(conn, "type_reviews", "reviewer")?;
    let sql = if with_reviewer {
        "SELECT note_id, class, decision, reason, decided_at, reviewer
         FROM type_reviews ORDER BY note_id, class"
    } else {
        "SELECT note_id, class, decision, reason, decided_at, NULL
         FROM type_reviews ORDER BY note_id, class"
    };
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map([], |row| {
        Ok(SharedTypeReview {
            note_id: row.get(0)?,
            class: row.get(1)?,
            decision: row.get(2)?,
            reason: row.get(3)?,
            decided_at: row.get(4)?,
            reviewer: row.get(5)?,
        })
    })?;
    rows.collect()
}

fn relation_filename(src: &str, dst: &str, rel: &str) -> String {
    let key = sha256(format!("{src}\0{dst}\0{rel}").as_bytes());
    format!("{}.json", &key[..24])
}

fn type_review_filename(note_id: &str, class: &str) -> String {
    let key = sha256(format!("{note_id}\0{class}").as_bytes());
    format!("{}.json", &key[..24])
}

fn note_filename(note_id: &str) -> String {
    let key = sha256(note_id.as_bytes());
    format!("{}.json", &key[..24])
}

fn should_write_review(path: &Path, incoming: &Review) -> bool {
    let Ok(text) = fs::read_to_string(path) else {
        return true;
    };
    let Ok(existing) = serde_json::from_str::<Review>(&text) else {
        return true;
    };
    incoming.decided_at.unwrap_or(0) >= existing.decided_at.unwrap_or(0)
}

fn should_write_timestamped<T: for<'de> Deserialize<'de>>(
    path: &Path,
    incoming_at: i64,
    timestamp: impl Fn(&T) -> i64,
) -> bool {
    let Ok(text) = fs::read_to_string(path) else {
        return true;
    };
    let Ok(existing) = serde_json::from_str::<T>(&text) else {
        return true;
    };
    incoming_at >= timestamp(&existing)
}

fn canonical_json<T: Serialize>(value: &T, path: &Path) -> Result<Vec<u8>, SharedStateError> {
    let mut text = serde_json::to_string_pretty(value)
        .map_err(|e| SharedStateError::Json(path.to_path_buf(), e))?;
    text.push('\n');
    Ok(text.into_bytes())
}

fn write_if_changed(path: &Path, bytes: &[u8]) -> Result<bool, SharedStateError> {
    if let Ok(existing) = fs::read(path)
        && existing == bytes
    {
        return Ok(false);
    }
    let parent = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(parent).map_err(|e| SharedStateError::Io(parent.to_path_buf(), e))?;
    let mut tmp =
        NamedTempFile::new_in(parent).map_err(|e| SharedStateError::Io(path.to_path_buf(), e))?;
    tmp.write_all(bytes)
        .map_err(|e| SharedStateError::Io(path.to_path_buf(), e))?;
    tmp.persist(path)
        .map_err(|e| SharedStateError::Io(path.to_path_buf(), e.error))?;
    Ok(true)
}

fn read_json_files<T: for<'de> Deserialize<'de>>(
    dir: &Path,
) -> Result<Vec<(PathBuf, T)>, SharedStateError> {
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut entries: BTreeMap<String, PathBuf> = BTreeMap::new();
    for entry in fs::read_dir(dir).map_err(|e| SharedStateError::Io(dir.to_path_buf(), e))? {
        let entry = entry.map_err(|e| SharedStateError::Io(dir.to_path_buf(), e))?;
        let path = entry.path();
        if path.is_file() && path.extension().is_some_and(|e| e == "json") {
            let name = entry.file_name().to_string_lossy().into_owned();
            entries.insert(name, path);
        }
    }
    let mut items = Vec::with_capacity(entries.len());
    for (_, path) in entries {
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) => {
                warn!("{}: {error}; skipping shared record", path.display());
                continue;
            }
        };
        match serde_json::from_str::<T>(&text) {
            Ok(value) => items.push((path, value)),
            Err(error) => {
                warn!(
                    "{}: invalid shared JSON ({error}); skipping",
                    path.display()
                );
            }
        }
    }
    Ok(items)
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::{
        Decision, EXAMPLE_ONTOLOGY, Exclusions, IndexOptions, Preview, TypeDefaults,
        accept_type_with_reviewer, accept_unwritten_with_reviewer, accepted_relations,
        accepted_types, cid, index_vault,
    };

    #[test]
    fn shared_state_round_trips_and_rebuilds_disposable_sqlite() {
        let dir = TempDir::new().unwrap();
        let vault = dir.path().join("vault");
        let state_a = dir.path().join("state-a");
        let state_b = dir.path().join("state-b");
        let shared = vault.join(".tm/kb");
        fs::create_dir_all(&vault).unwrap();
        fs::create_dir_all(&state_a).unwrap();
        fs::create_dir_all(&state_b).unwrap();

        fs::write(
            vault.join("a.md"),
            "---\nid: n1\ntype: Concept\ntitle: Rate Limiting\n---\nToken buckets.\n",
        )
        .unwrap();
        fs::write(
            vault.join("b.md"),
            "---\nid: n2\ntype: Procedure\ntitle: API Gateway\n---\nGateway config.\n",
        )
        .unwrap();
        fs::write(
            vault.join("c.md"),
            "---\nid: n3\ntitle: Untyped Doc\n---\nSome doc.\n",
        )
        .unwrap();

        let ontology = Ontology::parse(EXAMPLE_ONTOLOGY).unwrap();
        let exclusions = Exclusions::new(&vault, &[]).unwrap();
        let defaults = TypeDefaults::default();

        // Device A indexes, accepts a relation (attributed to alice) and a type (attributed to bob).
        let mut graph_a = Graph::open(&state_a.join("graph.sqlite")).unwrap();
        index_vault(
            &mut graph_a,
            &vault,
            EXAMPLE_ONTOLOGY,
            &exclusions,
            &defaults,
            &IndexOptions::default(),
        )
        .unwrap();

        let pair_cid = cid("n2", "n1");
        let h2: String = graph_a
            .connection()
            .query_row("SELECT content_hash FROM files WHERE id = 'n2'", [], |r| {
                r.get(0)
            })
            .unwrap();
        let h1: String = graph_a
            .connection()
            .query_row("SELECT content_hash FROM files WHERE id = 'n1'", [], |r| {
                r.get(0)
            })
            .unwrap();
        graph_a
            .connection()
            .execute(
                "INSERT INTO candidates (cid, src, dst, generators, features, score, created_at, src_hash, dst_hash)
                 VALUES (?1, 'n2', 'n1', '[]', '{}', 0.9, 100, ?2, ?3)",
                params![pair_cid, h2, h1],
            )
            .unwrap();

        let mut preview = Preview::default();
        accept_unwritten_with_reviewer(
            &graph_a,
            &vault,
            &ontology,
            &pair_cid,
            Decision {
                rel: Some("depends_on"),
                reason: Some("gateway uses rate limits"),
            },
            Some("alice@example.com"),
            &mut preview,
        )
        .unwrap();
        accept_type_with_reviewer(
            &graph_a,
            &vault,
            &ontology,
            "n3",
            Some("Concept"),
            Some("clearly a concept"),
            Some("bob@example.com"),
            false,
        )
        .unwrap();

        let exported = export_shared_state(&graph_a, &shared, None).unwrap();
        assert_eq!(exported.relations, 1);
        assert_eq!(exported.types, 1);
        assert_eq!(exported.reviews, 1);
        assert_eq!(exported.type_reviews, 1);

        // Device B starts from an empty disposable SQLite DB, indexes vault, and imports shared state.
        let mut graph_b = Graph::open(&state_b.join("graph.sqlite")).unwrap();
        index_vault(
            &mut graph_b,
            &vault,
            EXAMPLE_ONTOLOGY,
            &exclusions,
            &defaults,
            &IndexOptions::default(),
        )
        .unwrap();
        let imported = import_shared_state(&graph_b, &ontology, &shared).unwrap();
        assert_eq!(imported.relations, 1);
        assert_eq!(imported.types, 1);

        // Accepted relation + kbx edge + reviewer attribution survived 100% rebuild.
        let held = accepted_relations(graph_b.connection()).unwrap();
        assert_eq!(held.len(), 1);
        assert_eq!(held[0].src, "n2");
        assert_eq!(held[0].dst, "n1");
        assert_eq!(held[0].rel, "depends_on");
        let neighbors = graph_b.neighbors("n2").unwrap();
        assert!(
            neighbors
                .iter()
                .any(|n| n.node.id == "n1" && n.rel == "depends_on" && n.origin == "kbx")
        );

        let reviews = graph_b.reviews().unwrap();
        assert_eq!(reviews.len(), 1);
        assert_eq!(reviews[0].reviewer.as_deref(), Some("alice@example.com"));

        // Accepted type + files.type survived 100% rebuild.
        let types = accepted_types(&graph_b).unwrap();
        assert_eq!(types.len(), 1);
        assert_eq!(types[0].note_id, "n3");
        assert_eq!(types[0].class, "Concept");
        assert_eq!(graph_b.node("n3").unwrap().unwrap().class, "Concept");
    }

    #[test]
    fn shared_import_applies_tombstones_for_deleted_relation_and_type_files_and_updates_materialized_types()
     {
        let dir = TempDir::new().unwrap();
        let vault = dir.path().join("vault");
        let state_a = dir.path().join("state-a");
        let state_b = dir.path().join("state-b");
        let shared = vault.join(".tm/kb");
        fs::create_dir_all(&vault).unwrap();
        fs::create_dir_all(&state_a).unwrap();
        fs::create_dir_all(&state_b).unwrap();

        fs::write(
            vault.join("a.md"),
            "---\nid: n1\ntype: Concept\ntitle: Rate Limiting\n---\nToken buckets.\n",
        )
        .unwrap();
        fs::write(
            vault.join("b.md"),
            "---\nid: n2\ntype: Procedure\ntitle: API Gateway\n---\nGateway config.\n",
        )
        .unwrap();
        fs::write(
            vault.join("c.md"),
            "---\nid: n3\ntitle: Untyped Doc\n---\nSome doc.\n",
        )
        .unwrap();
        fs::write(
            vault.join("d.md"),
            "---\nid: n4\ntitle: Another Untyped Doc\n---\nAnother doc.\n",
        )
        .unwrap();

        let ontology = Ontology::parse(EXAMPLE_ONTOLOGY).unwrap();
        let exclusions = Exclusions::new(&vault, &[]).unwrap();
        let defaults = TypeDefaults::default();

        let mut graph_a = Graph::open(&state_a.join("graph.sqlite")).unwrap();
        let mut graph_b = Graph::open(&state_b.join("graph.sqlite")).unwrap();
        for g in [&mut graph_a, &mut graph_b] {
            index_vault(
                g,
                &vault,
                EXAMPLE_ONTOLOGY,
                &exclusions,
                &defaults,
                &IndexOptions::default(),
            )
            .unwrap();
        }

        // Device A accepts a relation and two untyped notes, then exports.
        let pair_cid = cid("n2", "n1");
        let h2: String = graph_a
            .connection()
            .query_row("SELECT content_hash FROM files WHERE id = 'n2'", [], |r| {
                r.get(0)
            })
            .unwrap();
        let h1: String = graph_a
            .connection()
            .query_row("SELECT content_hash FROM files WHERE id = 'n1'", [], |r| {
                r.get(0)
            })
            .unwrap();
        graph_a
            .connection()
            .execute(
                "INSERT INTO candidates (cid, src, dst, generators, features, score, created_at, src_hash, dst_hash)
                 VALUES (?1, 'n2', 'n1', '[]', '{}', 0.9, 100, ?2, ?3)",
                params![pair_cid, h2, h1],
            )
            .unwrap();
        let mut preview = Preview::default();
        accept_unwritten_with_reviewer(
            &graph_a,
            &vault,
            &ontology,
            &pair_cid,
            Decision {
                rel: Some("depends_on"),
                reason: Some("initial"),
            },
            Some("alice"),
            &mut preview,
        )
        .unwrap();
        accept_type_with_reviewer(
            &graph_a,
            &vault,
            &ontology,
            "n3",
            Some("Concept"),
            None,
            Some("alice"),
            false,
        )
        .unwrap();
        accept_type_with_reviewer(
            &graph_a,
            &vault,
            &ontology,
            "n4",
            Some("Concept"),
            None,
            Some("alice"),
            false,
        )
        .unwrap();
        export_shared_state(&graph_a, &shared, None).unwrap();

        // Device B imports initial acceptances.
        import_shared_state(&graph_b, &ontology, &shared).unwrap();
        assert_eq!(accepted_relations(graph_b.connection()).unwrap().len(), 1);
        assert_eq!(graph_b.node("n3").unwrap().unwrap().class, "Concept");
        assert_eq!(graph_b.node("n4").unwrap().unwrap().class, "Concept");

        // Device A later:
        //  1) rejects the relation (removing relations/*.json on export)
        //  2) rejects n3's accepted type (removing types/n3.json on export)
        //  3) changes n4's accepted type from Concept -> Procedure
        //  4) tries to overwrite explicit-frontmatter n1 (Concept) -> must preserve explicit frontmatter!
        let later = 9_999_999_999i64;
        graph_a
            .connection()
            .execute(
                "DELETE FROM accepted WHERE src = 'n2' AND dst = 'n1' AND rel = 'depends_on'",
                [],
            )
            .unwrap();
        graph_a
            .connection()
            .execute(
                "UPDATE reviews SET decision = 'reject', decided_at = ?1
                 WHERE src = 'n2' AND dst = 'n1' AND rel = 'depends_on'",
                [later],
            )
            .unwrap();
        graph_a
            .connection()
            .execute("DELETE FROM accepted_types WHERE note_id = 'n3'", [])
            .unwrap();
        graph_a
            .connection()
            .execute(
                "UPDATE type_reviews SET decision = 'reject', decided_at = ?1
                 WHERE note_id = 'n3' AND class = 'Concept'",
                [later],
            )
            .unwrap();
        graph_a
            .connection()
            .execute(
                "UPDATE accepted_types SET class = 'Procedure', decided_at = ?1 WHERE note_id = 'n4'",
                [later],
            )
            .unwrap();
        graph_a
            .connection()
            .execute(
                "INSERT INTO accepted_types (note_id, class, decided_at, reviewer)
                 VALUES ('n1', 'Procedure', ?1, 'alice')",
                [later],
            )
            .unwrap();
        export_shared_state(&graph_a, &shared, None).unwrap();

        // Verify Device A deleted the rejected relation and rejected type JSON files.
        assert!(
            read_json_files::<SharedAcceptedRelation>(&shared.join(RELATIONS_DIR))
                .unwrap()
                .is_empty()
        );

        // Device B pulls again:
        import_shared_state(&graph_b, &ontology, &shared).unwrap();

        // 1) Relation acceptance and kbx edge were withdrawn on Device B despite deleted relation file.
        assert!(
            accepted_relations(graph_b.connection()).unwrap().is_empty(),
            "rejected relation must be removed from local accepted table"
        );
        assert!(
            !graph_b
                .neighbors("n2")
                .unwrap()
                .iter()
                .any(|n| n.origin == "kbx"),
            "kbx edge must be unlinked on tombstone import"
        );

        // 2) n3's accepted type was withdrawn and files.type reset to Note.
        let b_types = accepted_types(&graph_b).unwrap();
        assert!(!b_types.iter().any(|t| t.note_id == "n3"));
        assert_eq!(graph_b.node("n3").unwrap().unwrap().class, DEFAULT_CLASS);

        // 3) n4's materialized files.type updated from Concept -> Procedure.
        assert_eq!(graph_b.node("n4").unwrap().unwrap().class, "Procedure");

        // 4) n1's explicit frontmatter type (Concept) was NOT overwritten by a shared acceptance.
        assert_eq!(graph_b.node("n1").unwrap().unwrap().class, "Concept");
    }
}

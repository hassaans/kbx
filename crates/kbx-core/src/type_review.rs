//! Review decisions and `.kbx/` storage for node class proposals (`kbx suggest
//! --types`, `kbx review --types`, `kbx accept-type`, `kbx reject-type`).

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use similar::TextDiff;

use crate::graph::{Graph, has_type_tables};
use crate::infer::DEFAULT_CLASS;
use crate::ontology::Ontology;
use crate::writer::{WriteError, set_type, write_atomic};

/// Signals supporting a proposed class assignment for an untyped note.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TypeEvidence {
    /// Class vote shares from typed graph neighbor edges and ontology
    /// domain/range constraints.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub neighbor_votes: BTreeMap<String, f64>,
    /// Class distribution in the note's folder or top-level scope.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub folder_votes: BTreeMap<String, f64>,
    /// Class vote shares from local embedding / search kNN neighbors.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub vector_votes: BTreeMap<String, f64>,
    /// Optional judge-confirmed class when a judge backend ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judge_class: Option<String>,
    /// Optional judge rationale when a judge backend ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judge_rationale: Option<String>,
}

/// A pending node type proposal stored in `type_proposals`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TypeProposal {
    pub note_id: String,
    pub path: String,
    pub title: String,
    pub current_class: String,
    pub proposed_class: String,
    pub score: f64,
    pub evidence: TypeEvidence,
}

/// A note class accepted and stored in `.kbx/` without editing the note file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AcceptedType {
    pub note_id: String,
    pub path: String,
    pub title: String,
    pub class: String,
}

/// Outcome of `accept_type`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeAcceptOutcome {
    pub note_id: String,
    pub class: String,
    /// Relative path written when `[write] frontmatter = true`; `None` when
    /// kept in `.kbx/`.
    pub written: Option<PathBuf>,
    /// Unified diff showing the frontmatter edit written or previewed.
    pub diff: Option<String>,
}

/// Why a type review decision was refused.
#[derive(Debug, thiserror::Error)]
pub enum TypeReviewError {
    #[error("no note `{0}` in the index; run `kbx index`")]
    UnknownNote(String),
    #[error(
        "no pending type proposal for `{0}`; pass `--class <CLASS>` or run `kbx suggest --types`"
    )]
    NoProposal(String),
    #[error("`{0}` is not a class in the ontology")]
    UnknownClass(String),
    #[error("{0}: {1}")]
    Write(PathBuf, #[source] WriteError),
    #[error("{0}: {1}")]
    Io(PathBuf, #[source] io::Error),
    #[error("database: {0}")]
    Database(#[from] rusqlite::Error),
}

/// Replaces pending `type_proposals` in one transaction.
pub fn store_type_proposals(
    g: &Graph,
    proposals: &[(String, String, f64, TypeEvidence)],
) -> rusqlite::Result<usize> {
    let conn = g.connection();
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    tx.execute("DELETE FROM type_proposals", [])?;
    let now = unix_now();
    let mut stored = 0usize;
    for (note_id, class, score, evidence) in proposals {
        let evidence_json = serde_json::to_string(evidence).unwrap_or_else(|_| "{}".to_string());
        tx.execute(
            "INSERT OR REPLACE INTO type_proposals (note_id, proposed_class, score, evidence, created_at)
             VALUES (?, ?, ?, ?, ?)",
            params![note_id, class, score, evidence_json, now],
        )?;
        stored += 1;
    }
    tx.commit()?;
    Ok(stored)
}

/// Loads all pending type proposals ordered by confidence score descending.
pub fn pending_type_proposals(
    g: &Graph,
    ontology: &Ontology,
) -> rusqlite::Result<Vec<TypeProposal>> {
    let conn = g.connection();
    if !has_type_tables(conn)? {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(
        "SELECT tp.note_id, f.path, f.title, f.type, tp.proposed_class, tp.score, tp.evidence
         FROM type_proposals tp
         JOIN files f ON f.id = tp.note_id
         LEFT JOIN accepted_types at ON at.note_id = tp.note_id
         WHERE at.note_id IS NULL
         ORDER BY tp.score DESC, tp.note_id ASC",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, f64>(5)?,
            row.get::<_, String>(6)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (note_id, path, title, current_class, proposed_class, score, evidence_str) = row?;
        // Skip notes that are already typed to a known non-Note class.
        if let Some(canon) = ontology.resolve_class(&current_class)
            && canon != DEFAULT_CLASS
        {
            continue;
        }
        let evidence: TypeEvidence = serde_json::from_str(&evidence_str).unwrap_or_default();
        out.push(TypeProposal {
            note_id,
            path,
            title,
            current_class,
            proposed_class,
            score,
            evidence,
        });
    }
    Ok(out)
}

/// Lists note types accepted and stored in `.kbx/graph.sqlite`.
pub fn accepted_types(g: &Graph) -> rusqlite::Result<Vec<AcceptedType>> {
    let conn = g.connection();
    if !has_type_tables(conn)? {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(
        "SELECT at.note_id, f.path, f.title, at.class
         FROM accepted_types at
         JOIN files f ON f.id = at.note_id
         ORDER BY at.note_id ASC",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(AcceptedType {
            note_id: row.get(0)?,
            path: row.get(1)?,
            title: row.get(2)?,
            class: row.get(3)?,
        })
    })?;
    rows.collect()
}

/// Returns `(note_id, canonical_class)` pairs previously rejected in
/// `type_reviews` so deterministic generators do not re-propose them.
pub fn rejected_type_pairs(
    g: &Graph,
    ontology: &Ontology,
) -> rusqlite::Result<HashSet<(String, String)>> {
    let conn = g.connection();
    if !has_type_tables(conn)? {
        return Ok(HashSet::new());
    }
    let mut stmt =
        conn.prepare("SELECT note_id, class FROM type_reviews WHERE decision = 'reject'")?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut set = HashSet::new();
    for row in rows {
        let (note_id, class) = row?;
        let canonical = ontology.resolve_class(&class).unwrap_or(&class).to_string();
        set.insert((note_id, canonical));
    }
    Ok(set)
}

/// Accepts a proposed (or explicitly supplied) class for `note_id`.
///
/// When `write_frontmatter` is false (default), updates `files.type`, stores
/// the decision in `accepted_types` and `type_reviews`, leaves the markdown
/// file untouched, and returns the unified preview diff.
/// When `write_frontmatter` is true, atomically writes `type: <CLASS>` into
/// the note's frontmatter, updates `files.type`, and records `type_reviews`.
pub fn accept_type(
    g: &Graph,
    vault: &Path,
    ontology: &Ontology,
    note_id: &str,
    class_override: Option<&str>,
    reason: Option<&str>,
    write_frontmatter: bool,
) -> Result<TypeAcceptOutcome, TypeReviewError> {
    accept_type_with_reviewer(
        g,
        vault,
        ontology,
        note_id,
        class_override,
        reason,
        None,
        write_frontmatter,
    )
}

/// As [`accept_type`], attributing the decision to `reviewer`.
#[allow(clippy::too_many_arguments)]
pub fn accept_type_with_reviewer(
    g: &Graph,
    vault: &Path,
    ontology: &Ontology,
    note_id: &str,
    class_override: Option<&str>,
    reason: Option<&str>,
    reviewer: Option<&str>,
    write_frontmatter: bool,
) -> Result<TypeAcceptOutcome, TypeReviewError> {
    let conn = g.connection();
    let path: String = conn
        .query_row("SELECT path FROM files WHERE id = ?", [note_id], |r| {
            r.get(0)
        })
        .optional()?
        .ok_or_else(|| TypeReviewError::UnknownNote(note_id.to_string()))?;

    let raw_class = match class_override {
        Some(c) => c.to_string(),
        None => conn
            .query_row(
                "SELECT proposed_class FROM type_proposals WHERE note_id = ?",
                [note_id],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .ok_or_else(|| TypeReviewError::NoProposal(note_id.to_string()))?,
    };
    let canonical = ontology
        .resolve_class(&raw_class)
        .ok_or_else(|| TypeReviewError::UnknownClass(raw_class.clone()))?
        .to_string();

    let rel_path = PathBuf::from(&path);
    let full_path = vault.join(&rel_path);
    let before =
        fs::read_to_string(&full_path).map_err(|e| TypeReviewError::Io(rel_path.clone(), e))?;
    let edited =
        set_type(&before, &canonical).map_err(|e| TypeReviewError::Write(rel_path.clone(), e))?;
    let diff = edited.as_ref().map(|after| {
        let old = format!("a/{path}");
        let new = format!("b/{path}");
        TextDiff::from_lines(before.as_str(), after.as_str())
            .unified_diff()
            .header(&old, &new)
            .to_string()
    });

    let written = if write_frontmatter {
        if let Some(after) = &edited {
            write_atomic(&full_path, after.as_bytes())
                .map_err(|e| TypeReviewError::Io(rel_path.clone(), e))?;
            Some(rel_path)
        } else {
            None
        }
    } else {
        None
    };

    let now = unix_now();
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    tx.execute(
        "INSERT OR REPLACE INTO type_reviews (note_id, class, decision, reason, decided_at, reviewer)
         VALUES (?, ?, 'accept', ?, ?, ?)",
        params![note_id, canonical, reason, now, reviewer],
    )?;
    tx.execute("DELETE FROM type_proposals WHERE note_id = ?", [note_id])?;
    if write_frontmatter {
        tx.execute("DELETE FROM accepted_types WHERE note_id = ?", [note_id])?;
    } else {
        tx.execute(
            "INSERT OR REPLACE INTO accepted_types (note_id, class, decided_at, reviewer)
             VALUES (?, ?, ?, ?)",
            params![note_id, canonical, now, reviewer],
        )?;
    }
    tx.execute(
        "UPDATE files SET type = ? WHERE id = ?",
        params![canonical, note_id],
    )?;
    tx.commit()?;

    Ok(TypeAcceptOutcome {
        note_id: note_id.to_string(),
        class: canonical,
        written,
        diff,
    })
}

/// Rejects a proposed (or previously accepted) class for `note_id`, recording
/// the rejection in `type_reviews` so it is not re-proposed.
pub fn reject_type(
    g: &Graph,
    ontology: &Ontology,
    note_id: &str,
    class_override: Option<&str>,
    reason: Option<&str>,
) -> Result<(String, String), TypeReviewError> {
    reject_type_with_reviewer(g, ontology, note_id, class_override, reason, None)
}

/// As [`reject_type`], attributing the decision to `reviewer`.
pub fn reject_type_with_reviewer(
    g: &Graph,
    ontology: &Ontology,
    note_id: &str,
    class_override: Option<&str>,
    reason: Option<&str>,
    reviewer: Option<&str>,
) -> Result<(String, String), TypeReviewError> {
    let conn = g.connection();
    let exists: Option<String> = conn
        .query_row("SELECT path FROM files WHERE id = ?", [note_id], |r| {
            r.get(0)
        })
        .optional()?;
    if exists.is_none() {
        return Err(TypeReviewError::UnknownNote(note_id.to_string()));
    }

    let raw_class = match class_override {
        Some(c) => c.to_string(),
        None => {
            let from_prop: Option<String> = conn
                .query_row(
                    "SELECT proposed_class FROM type_proposals WHERE note_id = ?",
                    [note_id],
                    |r| r.get(0),
                )
                .optional()?;
            let from_acc: Option<String> = conn
                .query_row(
                    "SELECT class FROM accepted_types WHERE note_id = ?",
                    [note_id],
                    |r| r.get(0),
                )
                .optional()?;
            from_prop
                .or(from_acc)
                .ok_or_else(|| TypeReviewError::NoProposal(note_id.to_string()))?
        }
    };
    let canonical = ontology
        .resolve_class(&raw_class)
        .unwrap_or(&raw_class)
        .to_string();

    let now = unix_now();
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    tx.execute(
        "INSERT OR REPLACE INTO type_reviews (note_id, class, decision, reason, decided_at, reviewer)
         VALUES (?, ?, 'reject', ?, ?, ?)",
        params![note_id, canonical, reason, now, reviewer],
    )?;
    tx.execute("DELETE FROM type_proposals WHERE note_id = ?", [note_id])?;
    let removed_accepted = tx.execute(
        "DELETE FROM accepted_types WHERE note_id = ? AND class = ?",
        params![note_id, canonical],
    )?;
    if removed_accepted > 0 {
        tx.execute(
            "UPDATE files SET type = ? WHERE id = ?",
            params![DEFAULT_CLASS, note_id],
        )?;
    }
    tx.commit()?;
    Ok((note_id.to_string(), canonical))
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

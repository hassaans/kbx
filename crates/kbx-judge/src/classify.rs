//! Optional batched judge confirmation for node type proposals (`kbx suggest
//! --types` when a judge backend is active). Never auto-accepts; proposals
//! always remain in `type_proposals` for human review.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use kbx_core::{DEFAULT_CLASS, Graph, Ontology, TypeEvidence, excerpt_of, rejected_type_pairs};
use serde::Deserialize;
use serde_json::json;

use crate::{Judge, JudgeError};

const CLASSIFY_BATCH: usize = 20;

const CLASSIFY_SYSTEM: &str = "\
You classify untyped markdown notes into one of the ontology's classes.\n\
Only choose classes from the provided ontology class list (or `Note` if none fit).\n\
Keep rationales concise (one sentence). Output strictly valid JSON matching the schema.";

#[derive(Deserialize)]
struct ClassifyReply {
    classifications: Vec<ClassifyItem>,
}

#[derive(Deserialize)]
struct ClassifyItem {
    note_id: String,
    class: String,
    confidence: f64,
    rationale: String,
}

/// Runs batched judge confirmation over deterministic type proposals.
/// Updates `proposed_class`, `score`, `judge_class`, and `judge_rationale` for
/// valid ontology classes returned by `judge`, skipping rejected pairs.
pub async fn confirm_type_proposals(
    judge: &dyn Judge,
    g: &Graph,
    vault: &Path,
    ontology: &Ontology,
    proposals: &mut [(String, String, f64, TypeEvidence)],
) -> Result<usize, JudgeError> {
    if proposals.is_empty() {
        return Ok(0);
    }
    let rejected: HashSet<(String, String)> = rejected_type_pairs(g, ontology).unwrap_or_default();

    let class_names: Vec<String> = ontology.classes.keys().cloned().collect();
    let schema = json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["classifications"],
        "properties": {
            "classifications": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["note_id", "class", "confidence", "rationale"],
                    "properties": {
                        "note_id": {"type": "string"},
                        "class": {"type": "string", "enum": class_names},
                        "confidence": {"type": "number", "minimum": 0.0, "maximum": 1.0},
                        "rationale": {"type": "string"}
                    }
                }
            }
        }
    })
    .to_string();

    let mut system = String::from(CLASSIFY_SYSTEM);
    system.push_str("\n\nClasses:\n");
    for (name, def) in &ontology.classes {
        system.push_str(&format!("- {name}: {}\n", def.description));
    }

    let mut meta_by_id: HashMap<String, (String, String)> = HashMap::new();
    {
        let conn = g.connection();
        if let Ok(mut stmt) = conn.prepare("SELECT id, path, title FROM files")
            && let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
        {
            for row in rows.flatten() {
                meta_by_id.insert(row.0, (row.1, row.2));
            }
        }
    }

    let mut confirmed = 0usize;
    for chunk in proposals.chunks_mut(CLASSIFY_BATCH) {
        let mut items = Vec::with_capacity(chunk.len());
        for (note_id, proposed, score, evidence) in chunk.iter() {
            let (path, title) = meta_by_id
                .get(note_id)
                .cloned()
                .unwrap_or_else(|| (String::new(), note_id.clone()));
            let excerpt = excerpt_of(g, vault, note_id, None)
                .ok()
                .flatten()
                .unwrap_or_default()
                .chars()
                .take(600)
                .collect::<String>();
            items.push(json!({
                "note_id": note_id,
                "title": title,
                "path": path,
                "deterministic_proposal": proposed,
                "deterministic_score": score,
                "evidence": evidence,
                "excerpt": excerpt,
            }));
        }
        let user = serde_json::to_string_pretty(&json!({ "notes": items }))
            .unwrap_or_else(|_| "{}".to_string());
        let raw = judge.complete_json(&system, &user, &schema).await?;
        let reply: ClassifyReply = serde_json::from_value(raw)
            .map_err(|e| JudgeError::Malformed(judge.id(), e.to_string()))?;

        let by_id: HashMap<String, ClassifyItem> = reply
            .classifications
            .into_iter()
            .map(|c| (c.note_id.clone(), c))
            .collect();

        for (note_id, proposed, score, evidence) in chunk.iter_mut() {
            if let Some(item) = by_id.get(note_id)
                && let Some(canon) = ontology.resolve_class(&item.class)
            {
                evidence.judge_class = Some(canon.to_string());
                evidence.judge_rationale = Some(item.rationale.clone());
                if canon != DEFAULT_CLASS
                    && !rejected.contains(&(note_id.clone(), canon.to_string()))
                {
                    *proposed = canon.to_string();
                    *score = ((item.confidence.clamp(0.0, 1.0) + *score) / 2.0).clamp(0.0, 1.0);
                    confirmed += 1;
                }
            }
        }
    }
    Ok(confirmed)
}

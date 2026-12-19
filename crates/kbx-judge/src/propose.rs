//! Single-call LLM ontology refinement over compact, note-body-free schema stats.

use kbx_core::{Ontology, RelationExamples, VaultSchemaSummary};
use serde::Deserialize;
use serde_json::json;

use crate::{Judge, JudgeError};

const PROPOSE_SYSTEM: &str = "\
You are refining a knowledge-base ontology for kbx from aggregate vault statistics.
You receive ONLY class counts, folder-to-class counts, frontmatter key resolution stats,
and the deterministic draft ontology (never note bodies or titles).
Return concise, high-signal refinements:
- Improve class descriptions and optional `extends` parent links (must reference an existing class without cycles).
- Add optional `description`, `examples` (1-2 short yes/no examples), and `disjoint_with` on relations.
- Never invent classes or relations not present in the draft; only refine existing ones.";

const PROPOSE_SCHEMA: &str = r#"{"type":"object","properties":{"classes":{"type":"array","items":{"type":"object","properties":{"name":{"type":"string"},"description":{"type":"string"},"extends":{"type":["string","null"]}},"required":["name","description","extends"],"additionalProperties":false}},"relations":{"type":"array","items":{"type":"object","properties":{"name":{"type":"string"},"description":{"type":"string"},"yes_examples":{"type":"array","items":{"type":"string"}},"no_examples":{"type":"array","items":{"type":"string"}},"disjoint_with":{"type":"array","items":{"type":"string"}}},"required":["name","description","yes_examples","no_examples","disjoint_with"],"additionalProperties":false}}},"required":["classes","relations"],"additionalProperties":false}"#;

#[derive(Debug, Deserialize)]
struct ProposalReply {
    #[serde(default)]
    classes: Vec<ClassPatch>,
    #[serde(default)]
    relations: Vec<RelationPatch>,
}

#[derive(Debug, Deserialize)]
struct ClassPatch {
    name: String,
    description: String,
    #[serde(default)]
    extends: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RelationPatch {
    name: String,
    description: String,
    #[serde(default)]
    yes_examples: Vec<String>,
    #[serde(default)]
    no_examples: Vec<String>,
    #[serde(default)]
    disjoint_with: Vec<String>,
}

/// Refines a deterministic draft [`Ontology`] in a single schema-constrained
/// call using ONLY the aggregate [`VaultSchemaSummary`] (zero note bodies).
/// Invalid individual patches (such as cycles or unknown names) are ignored so
/// the returned ontology always passes [`Ontology::parse`].
pub async fn propose_ontology(
    judge: &dyn Judge,
    draft: &Ontology,
    summary: &VaultSchemaSummary,
) -> Result<(Ontology, String), JudgeError> {
    let payload = json!({
        "summary": summary,
        "draft_classes": draft.classes.keys().collect::<Vec<_>>(),
        "draft_relations": draft.relations.keys().collect::<Vec<_>>(),
    });
    let user = serde_json::to_string(&payload).expect("schema summary serializes");
    let value = judge
        .complete_json(PROPOSE_SYSTEM, &user, PROPOSE_SCHEMA)
        .await?;
    let reply: ProposalReply = serde_json::from_value(value).map_err(|_| {
        JudgeError::Malformed(
            judge.id(),
            "ontology proposal does not match schema".to_string(),
        )
    })?;

    let mut refined = draft.clone();
    for patch in reply.classes {
        let Some(class) = refined.classes.get_mut(&patch.name) else {
            continue;
        };
        if !patch.description.trim().is_empty() {
            class.description = patch.description.trim().to_string();
        }
        if let Some(parent) = patch.extends.filter(|p| !p.trim().is_empty()) {
            let mut candidate = refined.clone();
            if let Some(c) = candidate.classes.get_mut(&patch.name) {
                c.extends = Some(parent);
            }
            if candidate.to_yaml().is_ok() {
                refined = candidate;
            }
        }
    }

    for patch in reply.relations {
        if !refined.relations.contains_key(&patch.name) {
            continue;
        }
        let mut candidate = refined.clone();
        if let Some(rel) = candidate.relations.get_mut(&patch.name) {
            if !patch.description.trim().is_empty() {
                rel.description = Some(patch.description.trim().to_string());
            }
            let yes: Vec<String> = patch
                .yes_examples
                .into_iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            let no: Vec<String> = patch
                .no_examples
                .into_iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            if !yes.is_empty() || !no.is_empty() {
                rel.examples = Some(RelationExamples { yes, no });
            }
            let valid_disjoint: Vec<String> = patch
                .disjoint_with
                .into_iter()
                .filter(|d| d != &patch.name && refined.relations.contains_key(d))
                .collect();
            if !valid_disjoint.is_empty() {
                rel.disjoint_with = valid_disjoint;
            }
        }
        if candidate.to_yaml().is_ok() {
            refined = candidate;
        }
    }

    let yaml = refined
        .to_yaml()
        .map_err(|e| JudgeError::Malformed(judge.id(), e.to_string()))?;
    let parsed =
        Ontology::parse(&yaml).map_err(|e| JudgeError::Malformed(judge.id(), e.to_string()))?;
    Ok((parsed, yaml))
}

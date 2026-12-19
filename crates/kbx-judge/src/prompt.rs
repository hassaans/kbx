use std::fmt::Write;

use kbx_core::{Direction, Ontology};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// `prompts/judge.system.md`. A copy, because `cargo publish` packages only the
/// crate.
pub const SYSTEM_PROMPT: &str = include_str!("../assets/judge.system.md");

/// `schema/judge.schema.json`, likewise.
pub const SCHEMA: &str = include_str!("../assets/judge.schema.json");

/// What every batch of a run shares.
#[derive(Debug, Clone)]
pub struct JudgeContext {
    /// The ontology the verdicts are checked against.
    pub ontology: Ontology,
    /// The base prompt template (before ontology rendering), kept for scoped
    /// per-pair cache hashes.
    base_prompt: String,
    /// The stable prefix: [`SYSTEM_PROMPT`] byte for byte, then the ontology.
    /// The same across calls, so the provider's prefix cache can serve it.
    pub system: String,
    /// [`SCHEMA`] on one line, with the ontology's vocabulary as `rel`'s enum.
    pub schema: String,
    /// See [`prompt_hash`].
    pub prompt_hash: String,
}

impl JudgeContext {
    /// `yaml` is the text `ontology` was parsed from.
    pub fn new(ontology: Ontology, yaml: &str) -> JudgeContext {
        JudgeContext::with_prompt(SYSTEM_PROMPT, ontology, yaml)
    }

    /// As [`JudgeContext::new`], with `prompt` in place of [`SYSTEM_PROMPT`].
    pub fn with_prompt(prompt: &str, ontology: Ontology, yaml: &str) -> JudgeContext {
        JudgeContext {
            system: format!("{prompt}\n{}", render_ontology(&ontology)),
            schema: schema_for(&ontology.judge.vocabulary),
            prompt_hash: prompt_hash(prompt, yaml.as_bytes()),
            base_prompt: prompt.to_string(),
            ontology,
        }
    }

    /// Scoped verdict-cache hash covering the base prompt, [`SCHEMA`], and only
    /// the ontology classes and relations relevant to judging a pair with
    /// classes `(src_class, dst_class)`.
    pub fn pair_hash(&self, src_class: &str, dst_class: &str) -> String {
        pair_prompt_hash(&self.base_prompt, &self.ontology, src_class, dst_class)
    }
}

/// The SHA-256, in hex, of the system prompt, [`SCHEMA`] and the ontology file.
/// A verdict stands until one of those changes.
pub fn prompt_hash(prompt: &str, ontology: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(prompt);
    hasher.update(SCHEMA);
    hasher.update(ontology);
    let digest = hasher.finalize();
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Scoped verdict-cache hash for one pair's `(src_class, dst_class)` context:
/// editing an unrelated class or relation in `ontology.yaml` keeps this hash
/// unchanged so cached verdicts for unaffected pairs are preserved.
pub fn pair_prompt_hash(
    prompt: &str,
    ontology: &Ontology,
    src_class: &str,
    dst_class: &str,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(prompt);
    hasher.update(SCHEMA);
    hasher.update(ontology.pair_context_signature(src_class, dst_class));
    let digest = hasher.finalize();
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The vault's classes and relations, for the end of the stable prefix.
fn render_ontology(ontology: &Ontology) -> String {
    let mut text = String::from("## Ontology\n\nClasses:\n");
    for (name, class) in &ontology.classes {
        let mut extras = Vec::new();
        if let Some(parent) = &class.extends {
            extras.push(format!("extends {parent}"));
        }
        if !class.aliases.is_empty() {
            extras.push(format!("aliases: {}", class.aliases.join(", ")));
        }
        if extras.is_empty() {
            let _ = writeln!(text, "- {name}: {}", class.description);
        } else {
            let _ = writeln!(
                text,
                "- {name} ({}): {}",
                extras.join("; "),
                class.description
            );
        }
    }
    text.push_str("\nRelations, as source -> target:\n");
    for word in &ontology.judge.vocabulary {
        if let Some(relation) = ontology.relations.get(word) {
            let (domain, range) = (relation.domain.join(", "), relation.range.join(", "));
            let mut flags = Vec::new();
            if ontology.effective_direction(word) == Direction::FromModel {
                flags.push("direction: from_model".to_string());
            }
            if relation.acyclic {
                flags.push("acyclic".to_string());
            }
            if relation.symmetric {
                flags.push("symmetric".to_string());
            }
            if !relation.disjoint_with.is_empty() {
                flags.push(format!(
                    "disjoint_with: {}",
                    relation.disjoint_with.join(", ")
                ));
            }
            if flags.is_empty() {
                let _ = writeln!(text, "- {word}: {domain} -> {range}");
            } else {
                let _ = writeln!(text, "- {word}: {domain} -> {range} [{}]", flags.join("; "));
            }
            if let Some(description) = &relation.description {
                let _ = writeln!(text, "  {description}");
            }
            if let Some(examples) = &relation.examples {
                for yes in &examples.yes {
                    let _ = writeln!(text, "  - Yes: {yes}");
                }
                for no in &examples.no {
                    let _ = writeln!(text, "  - No: {no}");
                }
            }
        }
    }
    let vocabulary = ontology.judge.vocabulary.join(", ");
    let _ = writeln!(text, "\nThe vocabulary for `rel`: {vocabulary}.");
    text
}

/// Edits [`SCHEMA`] as text, because a `serde_json` value sorts its keys, and
/// models fill in fields in schema order: `rationale` has to come before
/// `confidence`. One line, because `.cmd` shims can't take a newline.
fn schema_for(vocabulary: &[String]) -> String {
    let compact: String = SCHEMA.lines().map(str::trim).collect();
    let rel = compact.find("\"rel\"").expect("the schema has `rel`");
    let start = rel + compact[rel..].find('[').expect("`rel` has an enum");
    let end = start + compact[start..].find(']').expect("the enum closes");
    let words = Value::from(vocabulary.to_vec());
    format!("{}{words}{}", &compact[..start], &compact[end + 1..])
}

#[cfg(test)]
mod tests {
    use super::*;
    use kbx_core::EXAMPLE_ONTOLOGY;

    fn context(yaml: &str) -> JudgeContext {
        JudgeContext::new(Ontology::parse(yaml).unwrap(), yaml)
    }

    #[test]
    fn the_embedded_files_match_the_published_ones() {
        assert_eq!(
            SYSTEM_PROMPT,
            include_str!("../../../prompts/judge.system.md")
        );
        assert_eq!(SCHEMA, include_str!("../../../schema/judge.schema.json"));
    }

    #[test]
    fn the_prefix_opens_with_the_system_prompt_byte_for_byte() {
        let ctx = context(EXAMPLE_ONTOLOGY);
        assert!(ctx.system.starts_with(SYSTEM_PROMPT));
        assert!(ctx.system.contains("- Concept: A definable idea or term."));
        assert!(
            ctx.system
                .contains("- depends_on: Procedure -> Concept, Procedure, Entity")
        );
    }

    #[test]
    fn the_schema_is_one_line_of_json_with_the_rationale_before_the_confidence() {
        let ctx = context(EXAMPLE_ONTOLOGY);
        assert!(!ctx.schema.contains('\n'));
        let schema: Value = serde_json::from_str(&ctx.schema).unwrap();
        let published: Value = serde_json::from_str(SCHEMA).unwrap();
        assert_eq!(schema, published);
        let (rationale, confidence) = (
            ctx.schema.find("\"rationale\":").unwrap(),
            ctx.schema.find("\"confidence\":").unwrap(),
        );
        assert!(rationale < confidence);
    }

    #[test]
    fn the_schema_offers_the_vaults_own_vocabulary() {
        let yaml = EXAMPLE_ONTOLOGY.replace(
            "vocabulary: [part_of, depends_on, implements, supersedes, contradicts, example_of, see_also, none]",
            "vocabulary: [part_of, none]",
        );
        let ctx = context(&yaml);
        let schema: Value = serde_json::from_str(&ctx.schema).unwrap();
        let rel = &schema["properties"]["verdicts"]["items"]["properties"]["rel"];
        assert_eq!(rel["enum"], serde_json::json!(["part_of", "none"]));
    }

    #[test]
    fn the_hash_is_of_the_prompt_the_schema_and_the_ontology() {
        let bytes = [SYSTEM_PROMPT, SCHEMA, EXAMPLE_ONTOLOGY].concat();
        let digest = Sha256::digest(bytes);
        let expected: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        let hash = |prompt, ontology| prompt_hash(prompt, ontology);
        assert_eq!(hash(SYSTEM_PROMPT, EXAMPLE_ONTOLOGY.as_bytes()), expected);
        assert_ne!(hash(SYSTEM_PROMPT, b"other"), expected);
        assert_ne!(hash("other", EXAMPLE_ONTOLOGY.as_bytes()), expected);
    }

    #[test]
    fn custom_relation_descriptions_and_examples_render_into_prompt_and_affect_hash() {
        let base = r#"version: 2
classes:
  Company: {description: "A company."}
  Signal:  {description: "An observed event."}
relations:
  signals_about:
    inverse: has_signal
    domain: [Signal]
    range: [Company]
    weight: 0.8
    acyclic: true
    disjoint_with: [blocks]
    description: "A signal reports an observable event directly involving the company."
    examples:
      yes: ["'Acme Series B' -> 'Acme'"]
      no: ["'SaaS market trend' -> 'Acme'"]
  blocks:
    inverse: blocked_by
    domain: [any]
    range: [any]
    weight: 0.9
    direction: from_model
    acyclic: true
judge:
  vocabulary: [signals_about, blocks, none]
  direction: from_schema
"#;
        let ctx = context(base);
        assert!(
            ctx.system
                .contains("A signal reports an observable event directly involving the company."),
            "{}",
            ctx.system
        );
        assert!(
            ctx.system.contains("- Yes: 'Acme Series B' -> 'Acme'"),
            "{}",
            ctx.system
        );
        assert!(
            ctx.system.contains("- No: 'SaaS market trend' -> 'Acme'"),
            "{}",
            ctx.system
        );
        assert!(
            ctx.system.contains("direction: from_model"),
            "{}",
            ctx.system
        );
        assert!(
            ctx.system.contains("disjoint_with: blocks"),
            "{}",
            ctx.system
        );

        let tweaked = base.replace("SaaS market trend", "General market note");
        let ctx2 = context(&tweaked);
        assert_ne!(ctx.prompt_hash, ctx2.prompt_hash);
    }

    #[test]
    fn pair_hash_changes_with_base_prompt_and_affected_types_but_not_unrelated_edits() {
        let ctx = context(EXAMPLE_ONTOLOGY);
        let other_prompt = JudgeContext::with_prompt(
            "different prompt",
            Ontology::parse(EXAMPLE_ONTOLOGY).unwrap(),
            EXAMPLE_ONTOLOGY,
        );
        assert_ne!(
            ctx.pair_hash("Concept", "Procedure"),
            other_prompt.pair_hash("Concept", "Procedure"),
            "changing the system prompt must invalidate every pair_hash"
        );

        let with_unrelated = format!(
            "{EXAMPLE_ONTOLOGY}\n"
        )
        .replace(
            "  Entity:    {description: \"A named thing (person, system, repo, vendor).\"}\n",
            "  Entity:    {description: \"A named thing (person, system, repo, vendor).\"}\n  Invoice:   {description: \"A billing record.\"}\n",
        )
        .replace(
            "  see_also:\n",
            "  billed_to:\n    inverse: bills\n    domain: [Invoice]\n    range: [Entity]\n    weight: 0.4\n  see_also:\n",
        );
        let ctx_unrelated = context(&with_unrelated);
        assert_ne!(ctx.prompt_hash, ctx_unrelated.prompt_hash);
        assert_eq!(
            ctx.pair_hash("Concept", "Procedure"),
            ctx_unrelated.pair_hash("Concept", "Procedure"),
            "adding an unrelated class and relation must preserve unaffected pair hashes"
        );

        let with_concept_edit = EXAMPLE_ONTOLOGY.replace(
            "A definable idea or term.",
            "A domain-specific idea or term.",
        );
        let ctx_affected = context(&with_concept_edit);
        assert_ne!(
            ctx.pair_hash("Concept", "Procedure"),
            ctx_affected.pair_hash("Concept", "Procedure"),
            "editing an endpoint class must invalidate affected pair hashes"
        );
        assert_eq!(
            ctx.pair_hash("Procedure", "Decision"),
            ctx_affected.pair_hash("Procedure", "Decision"),
            "editing Concept must not invalidate a Procedure-Decision pair whose relations do not depend on Concept"
        );
    }
}

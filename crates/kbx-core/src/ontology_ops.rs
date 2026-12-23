//! Deterministic ontology inference, health diagnostics, and impact diffing.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::Path;

use serde::Serialize;

use crate::exclude::Exclusions;
use crate::graph::Graph;
use crate::index::{IndexError, walk};
use crate::infer::{DEFAULT_CLASS, TypeDefaults};
use crate::note::{extract_property_links, parse_note_with};
use crate::ontology::{ANY, Class, Direction, Judge, NONE, Ontology, Relation, ValueFormat};
use crate::vault::{Resolver, duplicate_rank};

/// Frontmatter keys reserved by kbx or Obsidian metadata that are never
/// relations.
const NON_RELATION_KEYS: &[&str] = &[
    "id",
    "type",
    "title",
    "aliases",
    "tags",
    "kbx",
    "qmd",
    "created",
    "updated",
    "created_at",
    "updated_at",
    "date",
    "status",
    "priority",
    "source",
    "url",
    "author",
    "version",
    "slug",
    "draft",
    "published",
    "category",
    "summary",
    "description",
    "confidence",
    "score",
    "schema",
    "schema_version",
];

/// Aggregate, note-body-free schema summary of a vault used by `kbx ontology
/// infer` and optional single-call `--propose` LLM refinement.
#[derive(Debug, Clone, Serialize)]
pub struct VaultSchemaSummary {
    /// Total live markdown notes profiled (excluding skipped duplicate-ID copies).
    pub total_notes: usize,
    /// Notes with an explicit `type:` frontmatter key.
    pub explicit_type_notes: usize,
    /// Notes relying on inferred `default_type`.
    pub inferred_type_notes: usize,
    /// Discovered explicit `type:` values, canonicalized to PascalCase, with
    /// total counts and observed raw spellings.
    pub types: Vec<TypeProfile>,
    /// Top-level folder -> type distribution (top folders by volume).
    pub folders: BTreeMap<String, BTreeMap<String, usize>>,
    /// Non-reserved frontmatter keys observed across notes with link/ID resolution stats.
    pub keys: Vec<KeyProfile>,
}

/// Statistics for one discovered note class.
#[derive(Debug, Clone, Serialize)]
pub struct TypeProfile {
    /// Suggested canonical PascalCase class name.
    pub canonical: String,
    /// Total notes carrying any spelling of this type.
    pub count: usize,
    /// Distinct raw `type:` values seen in frontmatter.
    pub raw_spellings: Vec<String>,
}

/// Statistics for one frontmatter key observed across the vault.
#[derive(Debug, Clone, Serialize)]
pub struct KeyProfile {
    /// Frontmatter key name.
    pub key: String,
    /// Notes where this key is non-empty.
    pub note_count: usize,
    /// Notes holding wikilinks in this key.
    pub wikilink_notes: usize,
    /// Notes holding plain scalar/list strings or numbers in this key.
    pub plain_id_notes: usize,
    /// Total candidate link values tested against the vault resolver.
    pub candidate_values: usize,
    /// Candidate link values that resolved to a unique live vault note.
    pub resolved_values: usize,
    /// Highest number of targets held by a single note under this key.
    pub max_targets: usize,
    /// Top source classes observed holding this key.
    pub src_classes: BTreeMap<String, usize>,
    /// Top resolved target classes observed under this key.
    pub dst_classes: BTreeMap<String, usize>,
}

/// Result of deterministic offline ontology inference.
#[derive(Debug, Clone)]
pub struct InferredOntology {
    /// Validated `Ontology`.
    pub ontology: Ontology,
    /// Serialized YAML ready to write to `.kbx/ontology.proposed.yaml` or `.kbx/ontology.yaml`.
    pub yaml: String,
    /// Aggregate schema profile (contains zero note bodies or titles).
    pub summary: VaultSchemaSummary,
    /// Minimum count threshold used to promote discovered classes/keys.
    pub min_count: usize,
}

/// Scans `vault` deterministically (zero LLM calls, zero writes) and produces a
/// valid v2 `Ontology` matching the vault's actual `type:` values, folder
/// taxonomy, and wikilink/plain-ID frontmatter reference keys without causing
/// `rel.unknown` collisions on existing keys.
pub fn infer_ontology(
    vault: &Path,
    exclusions: &Exclusions,
    defaults: &TypeDefaults,
    min_count: Option<usize>,
) -> Result<InferredOntology, IndexError> {
    let mut on_disk = BTreeSet::new();
    walk(vault, "", exclusions, &mut on_disk);
    let mut ordered: Vec<&String> = on_disk.iter().collect();
    ordered.sort_by(|a, b| duplicate_rank(a).cmp(&duplicate_rank(b)));

    struct LiteNote {
        id: String,
        canonical_class: String,
        explicit_class: Option<String>,
        scope: Option<String>,
        wikilink_keys: Vec<(String, Vec<String>)>,
        plain_keys: Vec<(String, Vec<String>)>,
    }

    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut resolver = Resolver::default();
    let mut notes: Vec<LiteNote> = Vec::new();
    let mut explicit_type_notes = 0usize;
    let mut inferred_type_notes = 0usize;

    // Lowercased key -> (total_count, raw_spellings -> count)
    let mut type_buckets: HashMap<String, (usize, BTreeMap<String, usize>)> = HashMap::new();
    let mut folders: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();

    for path in ordered {
        let Ok(bytes) = fs::read(vault.join(path)) else {
            continue;
        };
        let Ok(src) = std::str::from_utf8(&bytes) else {
            continue;
        };
        let Ok(note) = parse_note_with(path, src, defaults) else {
            continue;
        };
        if !seen_ids.insert(note.id.clone()) {
            continue;
        }
        let idx = notes.len();
        resolver.add(idx, &note.id, &note.path, &note.aliases);

        let scope = path.split_once('/').map(|(s, _)| s.to_string());
        let (canonical_class, explicit_class) = if note.inferred.class {
            inferred_type_notes += 1;
            (DEFAULT_CLASS.to_string(), None)
        } else {
            explicit_type_notes += 1;
            let raw = note.class.trim().to_string();
            let norm = normalize_type_bucket(&raw);
            let canonical = to_pascal_case(&raw);
            let entry = type_buckets
                .entry(norm)
                .or_insert_with(|| (0, BTreeMap::new()));
            entry.0 += 1;
            *entry.1.entry(raw.clone()).or_insert(0) += 1;
            (canonical, Some(raw))
        };

        if let Some(folder) = &scope {
            *folders
                .entry(folder.clone())
                .or_default()
                .entry(canonical_class.clone())
                .or_insert(0) += 1;
        }

        let mut wikilink_keys = Vec::new();
        for entry in &note.relations {
            let targets: Vec<String> = entry.links.iter().map(|l| l.target.clone()).collect();
            if !targets.is_empty() {
                wikilink_keys.push((entry.key.clone(), targets));
            }
        }
        let mut plain_keys = Vec::new();
        for prop in &note.properties {
            if let Some(links) = extract_property_links(&prop.value, prop.line, ValueFormat::Id) {
                let targets: Vec<String> = links.into_iter().map(|l| l.target).collect();
                if !targets.is_empty() {
                    plain_keys.push((prop.key.clone(), targets));
                }
            }
        }
        notes.push(LiteNote {
            id: note.id,
            canonical_class,
            explicit_class,
            scope,
            wikilink_keys,
            plain_keys,
        });
    }

    let total_notes = notes.len();
    let default_min = if total_notes < 50 {
        1
    } else if total_notes < 1_000 {
        3
    } else {
        10
    };
    let effective_min = min_count.unwrap_or(default_min);

    // Build canonical type profiles sorted by frequency descending.
    let mut type_profiles: Vec<TypeProfile> = type_buckets
        .into_values()
        .map(|(count, spellings)| {
            let most_common = spellings
                .iter()
                .max_by_key(|(_, c)| *c)
                .map(|(s, _)| s.as_str())
                .unwrap_or(DEFAULT_CLASS);
            let canonical = to_pascal_case(most_common);
            let raw_spellings: Vec<String> = spellings.into_keys().collect();
            TypeProfile {
                canonical,
                count,
                raw_spellings,
            }
        })
        .collect();
    type_profiles.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then_with(|| a.canonical.cmp(&b.canonical))
    });

    // Profile every frontmatter key and check link resolution against `resolver`.
    #[derive(Default)]
    struct KeyAccum {
        note_count: usize,
        wikilink_notes: usize,
        plain_id_notes: usize,
        candidate_values: usize,
        resolved_values: usize,
        max_targets: usize,
        src_classes: BTreeMap<String, usize>,
        dst_classes: BTreeMap<String, usize>,
    }

    let mut key_map: BTreeMap<String, KeyAccum> = BTreeMap::new();
    for note in &notes {
        let src_cls = &note.canonical_class;
        for (key, targets) in &note.wikilink_keys {
            let acc = key_map.entry(key.clone()).or_default();
            acc.note_count += 1;
            acc.wikilink_notes += 1;
            acc.max_targets = acc.max_targets.max(targets.len());
            *acc.src_classes.entry(src_cls.clone()).or_insert(0) += 1;
            for target in targets {
                acc.candidate_values += 1;
                if let Some((idx, _)) = resolver.resolve(target)
                    && notes[idx].id != note.id
                {
                    acc.resolved_values += 1;
                    *acc.dst_classes
                        .entry(notes[idx].canonical_class.clone())
                        .or_insert(0) += 1;
                }
            }
        }
        for (key, targets) in &note.plain_keys {
            let acc = key_map.entry(key.clone()).or_default();
            acc.note_count += 1;
            acc.plain_id_notes += 1;
            acc.max_targets = acc.max_targets.max(targets.len());
            *acc.src_classes.entry(src_cls.clone()).or_insert(0) += 1;
            for target in targets {
                acc.candidate_values += 1;
                if let Some((idx, _)) = resolver.resolve(target)
                    && notes[idx].id != note.id
                {
                    acc.resolved_values += 1;
                    *acc.dst_classes
                        .entry(notes[idx].canonical_class.clone())
                        .or_insert(0) += 1;
                }
            }
        }
        let _ = (&note.explicit_class, &note.scope);
    }

    let mut key_profiles: Vec<KeyProfile> = key_map
        .into_iter()
        .map(|(key, acc)| KeyProfile {
            key,
            note_count: acc.note_count,
            wikilink_notes: acc.wikilink_notes,
            plain_id_notes: acc.plain_id_notes,
            candidate_values: acc.candidate_values,
            resolved_values: acc.resolved_values,
            max_targets: acc.max_targets,
            src_classes: acc.src_classes,
            dst_classes: acc.dst_classes,
        })
        .collect();
    key_profiles.sort_by(|a, b| {
        b.resolved_values
            .cmp(&a.resolved_values)
            .then_with(|| b.note_count.cmp(&a.note_count))
            .then_with(|| a.key.cmp(&b.key))
    });

    // Assemble the deterministic v2 ontology.
    let mut classes: BTreeMap<String, Class> = BTreeMap::new();
    for (name, desc) in [
        ("Concept", "A definable idea, policy area, or domain term."),
        (
            "Procedure",
            "Steps, workflow, or guidance to achieve an outcome.",
        ),
        ("Decision", "A choice made, with rationale and context."),
        (
            "Entity",
            "A person, organization, project, product, or system.",
        ),
        ("Reference", "External or archival source material."),
        (DEFAULT_CLASS, "A note that doesn't say what it is."),
    ] {
        classes.insert(
            name.to_string(),
            Class {
                description: desc.to_string(),
                extends: None,
                aliases: Vec::new(),
                requires: Vec::new(),
            },
        );
    }

    // Track claimed lowercase class/alias names to avoid collisions.
    let mut claimed_names: HashSet<String> =
        classes.keys().map(|k| k.to_ascii_lowercase()).collect();

    for profile in &type_profiles {
        if profile.count < effective_min {
            continue;
        }
        if profile.canonical.is_empty() || profile.canonical.eq_ignore_ascii_case(ANY) {
            continue;
        }
        let lower = profile.canonical.to_ascii_lowercase();
        let target_name = if let Some(existing) = classes
            .keys()
            .find(|k| k.eq_ignore_ascii_case(&profile.canonical))
            .cloned()
        {
            existing
        } else {
            let parent = infer_parent_class(&profile.canonical);
            classes.insert(
                profile.canonical.clone(),
                Class {
                    description: format!(
                        "A {} note ({} notes in vault).",
                        profile.canonical, profile.count
                    ),
                    extends: parent.map(str::to_string),
                    aliases: Vec::new(),
                    requires: Vec::new(),
                },
            );
            claimed_names.insert(lower);
            profile.canonical.clone()
        };

        // Attach aliases for non-identical raw spellings (e.g. `journal-entry` for `JournalEntry`).
        if let Some(class) = classes.get_mut(&target_name) {
            for raw in &profile.raw_spellings {
                let raw_lower = raw.to_ascii_lowercase();
                if raw_lower == target_name.to_ascii_lowercase() || raw_lower == ANY {
                    continue;
                }
                if claimed_names.insert(raw_lower) {
                    class.aliases.push(raw.clone());
                }
            }
            class.aliases.sort();
        }
    }

    // Build starter relations, adapting `value_format` and `domain`/`range` when
    // existing notes use those keys with plain IDs or broader classes.
    let key_lookup: HashMap<&str, &KeyProfile> = key_profiles
        .iter()
        .map(|kp| (kp.key.as_str(), kp))
        .collect();

    let mut relations: BTreeMap<String, Relation> = BTreeMap::new();
    let plain_used = |names: &[&str]| {
        names
            .iter()
            .any(|n| key_lookup.get(n).is_some_and(|kp| kp.plain_id_notes > 0))
    };

    relations.insert(
        "part_of".to_string(),
        Relation {
            inverse: "has_part".to_string(),
            domain: vec![ANY.to_string()],
            range: vec![ANY.to_string()],
            weight: 1.0,
            transitive: true,
            symmetric: false,
            exclusive: false,
            derived_only: false,
            iri: None,
            source_keys: Vec::new(),
            value_format: if plain_used(&["part_of", "has_part"]) {
                ValueFormat::Any
            } else {
                ValueFormat::Wikilink
            },
            direction: Some(Direction::FromModel),
            acyclic: true,
            disjoint_with: Vec::new(),
            description: Some(
                "One note is a component, sub-item, or subdivision of another.".to_string(),
            ),
            examples: None,
        },
    );
    relations.insert(
        "depends_on".to_string(),
        Relation {
            inverse: "required_by".to_string(),
            domain: if plain_used(&["depends_on", "required_by"]) {
                vec![ANY.to_string()]
            } else {
                vec!["Procedure".to_string()]
            },
            range: if plain_used(&["depends_on", "required_by"]) {
                vec![ANY.to_string()]
            } else {
                vec![
                    "Concept".to_string(),
                    "Procedure".to_string(),
                    "Entity".to_string(),
                ]
            },
            weight: 0.9,
            transitive: false,
            symmetric: false,
            exclusive: false,
            derived_only: false,
            iri: None,
            source_keys: Vec::new(),
            value_format: if plain_used(&["depends_on", "required_by"]) {
                ValueFormat::Any
            } else {
                ValueFormat::Wikilink
            },
            direction: None,
            acyclic: true,
            disjoint_with: Vec::new(),
            description: Some(
                "One note requires or depends on another to be carried out or satisfied."
                    .to_string(),
            ),
            examples: None,
        },
    );
    relations.insert(
        "implements".to_string(),
        Relation {
            inverse: "implemented_by".to_string(),
            domain: vec!["Procedure".to_string(), "Entity".to_string()],
            range: vec!["Concept".to_string()],
            weight: 0.8,
            transitive: false,
            symmetric: false,
            exclusive: false,
            derived_only: false,
            iri: None,
            source_keys: Vec::new(),
            value_format: if plain_used(&["implements", "implemented_by"]) {
                ValueFormat::Any
            } else {
                ValueFormat::Wikilink
            },
            direction: None,
            acyclic: false,
            disjoint_with: Vec::new(),
            description: Some(
                "A procedure, system, or entity puts a concept or policy into practice."
                    .to_string(),
            ),
            examples: None,
        },
    );
    relations.insert(
        "supersedes".to_string(),
        Relation {
            inverse: "superseded_by".to_string(),
            domain: if plain_used(&["supersedes", "superseded_by"]) {
                vec![ANY.to_string()]
            } else {
                vec!["Decision".to_string()]
            },
            range: if plain_used(&["supersedes", "superseded_by"]) {
                vec![ANY.to_string()]
            } else {
                vec!["Decision".to_string()]
            },
            weight: 0.8,
            transitive: false,
            symmetric: false,
            exclusive: true,
            derived_only: false,
            iri: None,
            source_keys: Vec::new(),
            value_format: if plain_used(&["supersedes", "superseded_by"]) {
                ValueFormat::Any
            } else {
                ValueFormat::Wikilink
            },
            direction: None,
            acyclic: true,
            disjoint_with: Vec::new(),
            description: Some("A newer note replaces an earlier decision or record.".to_string()),
            examples: None,
        },
    );
    relations.insert(
        "contradicts".to_string(),
        Relation {
            inverse: "contradicts".to_string(),
            domain: vec![ANY.to_string()],
            range: vec![ANY.to_string()],
            weight: 0.7,
            transitive: false,
            symmetric: true,
            exclusive: false,
            derived_only: false,
            iri: None,
            source_keys: Vec::new(),
            value_format: ValueFormat::Wikilink,
            direction: None,
            acyclic: false,
            disjoint_with: Vec::new(),
            description: Some("Two notes make claims that cannot both be true.".to_string()),
            examples: None,
        },
    );
    relations.insert(
        "example_of".to_string(),
        Relation {
            inverse: "has_example".to_string(),
            domain: vec![ANY.to_string()],
            range: vec!["Concept".to_string()],
            weight: 0.6,
            transitive: false,
            symmetric: false,
            exclusive: false,
            derived_only: false,
            iri: None,
            source_keys: Vec::new(),
            value_format: ValueFormat::Wikilink,
            direction: None,
            acyclic: false,
            disjoint_with: Vec::new(),
            description: Some("A note is a concrete instance of a concept.".to_string()),
            examples: None,
        },
    );
    relations.insert(
        "see_also".to_string(),
        Relation {
            inverse: "see_also".to_string(),
            domain: vec![ANY.to_string()],
            range: vec![ANY.to_string()],
            weight: 0.3,
            transitive: false,
            symmetric: true,
            exclusive: false,
            derived_only: false,
            iri: None,
            source_keys: Vec::new(),
            value_format: ValueFormat::Wikilink,
            direction: None,
            acyclic: false,
            disjoint_with: Vec::new(),
            description: Some(
                "Notes closely about the same subject when no stronger relation applies."
                    .to_string(),
            ),
            examples: None,
        },
    );

    let mut claimed_rel_names: HashSet<String> = HashSet::new();
    for (name, rel) in &relations {
        claimed_rel_names.insert(name.clone());
        claimed_rel_names.insert(rel.inverse.clone());
    }
    for reserved in NON_RELATION_KEYS {
        claimed_rel_names.insert((*reserved).to_string());
    }
    claimed_rel_names.insert(NONE.to_string());

    // Promote discovered frontmatter link/ID reference keys into clean relations
    // without colliding with existing keys or metadata fields.
    let mut inferred_rel_names: Vec<String> = Vec::new();
    for kp in &key_profiles {
        if kp.note_count < effective_min {
            continue;
        }
        if claimed_rel_names.contains(&kp.key) {
            continue;
        }
        let is_link_key = kp.wikilink_notes >= effective_min
            || (kp.candidate_values > 0
                && kp.resolved_values >= effective_min
                && (kp.resolved_values * 10 >= kp.candidate_values * 3
                    || (kp.resolved_values >= 20
                        && kp.resolved_values * 10 >= kp.candidate_values)));
        if !is_link_key {
            continue;
        }
        let value_format = match (kp.wikilink_notes > 0, kp.plain_id_notes > 0) {
            (true, true) => ValueFormat::Any,
            (false, true) => ValueFormat::Id,
            _ => ValueFormat::Wikilink,
        };
        let inverse = unique_inverse_name(&kp.key, &claimed_rel_names);
        claimed_rel_names.insert(kp.key.clone());
        claimed_rel_names.insert(inverse.clone());

        let domain = infer_endpoints(&kp.src_classes, &classes);
        let range = infer_endpoints(&kp.dst_classes, &classes);
        relations.insert(
            kp.key.clone(),
            Relation {
                inverse,
                domain,
                range,
                weight: 0.7,
                transitive: false,
                symmetric: false,
                exclusive: kp.max_targets <= 1 && kp.plain_id_notes == 0,
                derived_only: true,
                iri: None,
                source_keys: Vec::new(),
                value_format,
                direction: None,
                acyclic: false,
                disjoint_with: Vec::new(),
                description: Some(format!(
                    "Frontmatter reference key `{}` observed on {} notes ({} resolved links).",
                    kp.key, kp.note_count, kp.resolved_values
                )),
                examples: None,
            },
        );
        inferred_rel_names.push(kp.key.clone());
    }

    let mut vocabulary: Vec<String> = vec![
        "part_of".to_string(),
        "depends_on".to_string(),
        "implements".to_string(),
        "supersedes".to_string(),
        "contradicts".to_string(),
        "example_of".to_string(),
        "see_also".to_string(),
    ];
    for name in inferred_rel_names.into_iter().take(5) {
        vocabulary.push(name);
    }
    vocabulary.push(NONE.to_string());

    let ontology = Ontology {
        version: 2,
        classes,
        relations,
        judge: Judge {
            vocabulary,
            direction: Direction::FromSchema,
        },
    };
    let yaml = serde_yaml::to_string(&ontology).map_err(crate::OntologyError::Yaml)?;
    // Re-parse to guarantee 100% validity against all ontology invariants.
    let ontology = Ontology::parse(&yaml)?;

    let summary = VaultSchemaSummary {
        total_notes,
        explicit_type_notes,
        inferred_type_notes,
        types: type_profiles.into_iter().take(60).collect(),
        folders,
        keys: key_profiles.into_iter().take(60).collect(),
    };
    Ok(InferredOntology {
        ontology,
        yaml,
        summary,
        min_count: effective_min,
    })
}

fn normalize_type_bucket(raw: &str) -> String {
    to_pascal_case(raw).to_lowercase()
}

fn to_pascal_case(raw: &str) -> String {
    let mut out = String::new();
    let mut upper_next = true;
    for ch in raw.trim().chars() {
        if ch.is_alphanumeric() {
            if upper_next {
                for up in ch.to_uppercase() {
                    out.push(up);
                }
                upper_next = false;
            } else {
                out.push(ch);
            }
        } else {
            upper_next = true;
        }
    }
    if out.is_empty() {
        DEFAULT_CLASS.to_string()
    } else {
        out
    }
}

fn infer_parent_class(canonical: &str) -> Option<&'static str> {
    match canonical {
        "Company" | "Organization" | "Person" | "Project" | "Team" | "Product" | "Service"
        | "System" | "Client" | "Vendor" | "Account" | "Partner" => Some("Entity"),
        "Runbook" | "Playbook" | "Policy" | "Workflow" | "Checklist" | "Guide" | "Sop"
        | "Process" => Some("Procedure"),
        "Adr" | "Rfc" => Some("Decision"),
        "Source" | "Article" | "Paper" | "Book" | "Citation" | "Bookmark" => Some("Reference"),
        _ => None,
    }
}

fn unique_inverse_name(key: &str, claimed: &HashSet<String>) -> String {
    let base = format!("referenced_by_{key}");
    if !claimed.contains(&base) {
        return base;
    }
    let mut i = 2usize;
    loop {
        let candidate = format!("{base}_{i}");
        if !claimed.contains(&candidate) {
            return candidate;
        }
        i += 1;
    }
}

fn infer_endpoints(
    observed: &BTreeMap<String, usize>,
    classes: &BTreeMap<String, Class>,
) -> Vec<String> {
    if observed.is_empty() {
        return vec![ANY.to_string()];
    }
    let total: usize = observed.values().sum();
    let mut known: Vec<(String, usize)> = observed
        .iter()
        .filter_map(|(c, count)| {
            classes
                .keys()
                .find(|k| k.eq_ignore_ascii_case(c))
                .map(|k| (k.clone(), *count))
        })
        .collect();
    known.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let covered: usize = known.iter().map(|(_, c)| *c).sum();
    // If many diverse classes appear or unknown classes dominate, stay open (`[any]`).
    if known.is_empty() || known.len() > 4 || covered * 10 < total * 9 {
        return vec![ANY.to_string()];
    }
    known.into_iter().map(|(c, _)| c).collect()
}

// --- Ontology health diagnostics -------------------------------------------

/// High-degree untyped (`Note` or unknown class) hub note.
#[derive(Debug, Clone, Serialize)]
pub struct UntypedHub {
    pub id: String,
    pub class: String,
    pub title: String,
    pub degree: usize,
}

/// Usage count of one relation defined in the ontology.
#[derive(Debug, Clone, Serialize)]
pub struct RelationUsage {
    pub relation: String,
    pub edges: usize,
}

/// Human review quality metrics for one relation from `reviews` + `verdicts`.
#[derive(Debug, Clone, Serialize)]
pub struct RelationReviewStat {
    pub relation: String,
    pub accepts: usize,
    pub rejects: usize,
    pub defers: usize,
    pub accept_rate: f64,
    pub edited_accepts: usize,
    pub edit_rate: f64,
}

/// A cycle found in an `acyclic: true` relation in `edges`.
#[derive(Debug, Clone, Serialize)]
pub struct CycleViolation {
    pub relation: String,
    pub path: Vec<String>,
}

/// Two mutually disjoint relations present on the same pair of notes.
#[derive(Debug, Clone, Serialize)]
pub struct DisjointViolation {
    pub src: String,
    pub dst: String,
    pub rel_a: String,
    pub rel_b: String,
}

/// A note depending on or implementing a target that has been superseded.
#[derive(Debug, Clone, Serialize)]
pub struct StaleDependency {
    pub note: String,
    pub relation: String,
    pub target: String,
    pub superseded_by: String,
}

/// Comprehensive health report for an ontology against `.kbx/graph.sqlite`.
#[derive(Debug, Clone, Serialize)]
pub struct OntologyHealth {
    pub total_notes: usize,
    pub known_class_notes: usize,
    pub unknown_class_notes: usize,
    pub default_note_class_count: usize,
    pub coverage_pct: f64,
    pub unknown_classes: Vec<(String, usize)>,
    pub untyped_hubs: Vec<UntypedHub>,
    pub relation_usage: Vec<RelationUsage>,
    pub dead_relations: Vec<String>,
    pub review_stats: Vec<RelationReviewStat>,
    pub cycles: Vec<CycleViolation>,
    pub disjoint_violations: Vec<DisjointViolation>,
    pub stale_dependencies: Vec<StaleDependency>,
}

/// Computes ontology health diagnostics from the indexed graph.
pub fn ontology_health(graph: &Graph, ontology: &Ontology) -> rusqlite::Result<OntologyHealth> {
    let conn = graph.connection();
    let class_counts = graph.class_counts()?;
    let mut total_notes = 0usize;
    let mut known_class_notes = 0usize;
    let mut unknown_class_notes = 0usize;
    let mut default_note_class_count = 0usize;
    let mut unknown_classes = Vec::new();
    for (class, count) in class_counts {
        let count = count as usize;
        total_notes += count;
        if let Some(canonical) = ontology.resolve_class(&class) {
            known_class_notes += count;
            if canonical == DEFAULT_CLASS {
                default_note_class_count += count;
            }
        } else {
            unknown_class_notes += count;
            unknown_classes.push((class, count));
        }
    }
    let typed_notes = known_class_notes.saturating_sub(default_note_class_count);
    let coverage_pct = if total_notes == 0 {
        100.0
    } else {
        (typed_notes as f64 * 100.0) / (total_notes as f64)
    };

    // Top untyped hubs (`Note` or unknown class) by total edge degree.
    let mut stmt = conn.prepare(
        "SELECT f.id, f.type, f.title, COUNT(e.rel) AS deg
         FROM files f
         LEFT JOIN edges e ON e.src = f.id OR e.dst = f.id
         GROUP BY f.id
         ORDER BY deg DESC, f.id",
    )?;
    let mut untyped_hubs = Vec::new();
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let class: String = row.get(1)?;
        let is_untyped = match ontology.resolve_class(&class) {
            None => true,
            Some(c) => c == DEFAULT_CLASS,
        };
        if !is_untyped {
            continue;
        }
        let degree: i64 = row.get(3)?;
        if degree == 0 && untyped_hubs.len() >= 10 {
            break;
        }
        untyped_hubs.push(UntypedHub {
            id: row.get(0)?,
            class,
            title: row.get(2)?,
            degree: degree as usize,
        });
        if untyped_hubs.len() >= 10 {
            break;
        }
    }
    drop(rows);
    drop(stmt);

    // Relation edge usage (canonical forward edges only).
    let mut edge_counts: HashMap<String, usize> = HashMap::new();
    let mut stmt =
        conn.prepare("SELECT rel, COUNT(*) FROM edges WHERE inverse_of IS NULL GROUP BY rel")?;
    for row in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? {
        let (rel, cnt) = row?;
        edge_counts.insert(rel, cnt as usize);
    }
    drop(stmt);
    let mut relation_usage = Vec::new();
    let mut dead_relations = Vec::new();
    for name in ontology.relations.keys() {
        let edges = edge_counts.get(name).copied().unwrap_or(0);
        if edges == 0 {
            dead_relations.push(name.clone());
        }
        relation_usage.push(RelationUsage {
            relation: name.clone(),
            edges,
        });
    }

    // Per-relation review stats + edit rate vs latest judge verdict.
    #[derive(Default)]
    struct RevAcc {
        accepts: usize,
        rejects: usize,
        defers: usize,
        edited_accepts: usize,
    }
    let mut rev_map: BTreeMap<String, RevAcc> = BTreeMap::new();
    let mut stmt = conn.prepare(
        "SELECT r.src, r.dst, r.rel, r.decision,
                (SELECT v.rel FROM verdicts v
                 JOIN candidates c ON c.cid = v.cid
                 WHERE ((c.src = r.src AND c.dst = r.dst) OR (c.src = r.dst AND c.dst = r.src))
                   AND v.rel IS NOT NULL AND v.rel <> 'none'
                 ORDER BY v.created_at DESC, v.rowid DESC LIMIT 1) AS judged_rel
         FROM reviews r",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let rel: String = row.get(2)?;
        let decision: String = row.get(3)?;
        let judged_rel: Option<String> = row.get(4)?;
        let canonical = ontology
            .lookup(&rel)
            .map_or(rel.clone(), |k| k.name.to_string());
        let acc = rev_map.entry(canonical.clone()).or_default();
        match decision.as_str() {
            "accept" => {
                acc.accepts += 1;
                if let Some(jr) = judged_rel {
                    let jcanon = ontology.lookup(&jr).map_or(jr, |k| k.name.to_string());
                    if jcanon != canonical {
                        acc.edited_accepts += 1;
                    }
                }
            }
            "reject" => acc.rejects += 1,
            "defer" => acc.defers += 1,
            _ => {}
        }
    }
    drop(rows);
    drop(stmt);
    let review_stats: Vec<RelationReviewStat> = rev_map
        .into_iter()
        .map(|(relation, acc)| {
            let decided = acc.accepts + acc.rejects;
            let accept_rate = if decided == 0 {
                0.0
            } else {
                acc.accepts as f64 / decided as f64
            };
            let edit_rate = if acc.accepts == 0 {
                0.0
            } else {
                acc.edited_accepts as f64 / acc.accepts as f64
            };
            RelationReviewStat {
                relation,
                accepts: acc.accepts,
                rejects: acc.rejects,
                defers: acc.defers,
                accept_rate,
                edited_accepts: acc.edited_accepts,
                edit_rate,
            }
        })
        .collect();

    // Cycles in `acyclic: true` relations.
    let mut cycles = Vec::new();
    for (rel_name, rel) in &ontology.relations {
        if !rel.acyclic {
            continue;
        }
        let mut adj: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut stmt =
            conn.prepare("SELECT src, dst FROM edges WHERE rel = ?1 AND inverse_of IS NULL")?;
        for row in stmt.query_map([rel_name], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })? {
            let (s, d) = row?;
            adj.entry(s).or_default().insert(d);
        }
        drop(stmt);
        let mut reported: HashSet<String> = HashSet::new();
        for (src, dsts) in &adj {
            for dst in dsts {
                if let Some(path) = find_cycle_path(&adj, src, dst) {
                    // `path` is `[v0, v1, ..., v0]`; canonicalize by dropping the
                    // closing duplicate vertex and sorting the distinct cycle nodes.
                    let unique_len = path.len().saturating_sub(1);
                    let mut norm: Vec<&str> =
                        path[..unique_len].iter().map(String::as_str).collect();
                    norm.sort_unstable();
                    let key = norm.join("|");
                    if reported.insert(key) {
                        cycles.push(CycleViolation {
                            relation: rel_name.clone(),
                            path,
                        });
                    }
                    if cycles.len() >= 20 {
                        break;
                    }
                }
            }
            if cycles.len() >= 20 {
                break;
            }
        }
    }

    // Disjoint relation conflicts on pairs.
    let mut disjoint_violations = Vec::new();
    if ontology
        .relations
        .values()
        .any(|r| !r.disjoint_with.is_empty())
    {
        let mut pairs: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
        let mut stmt = conn.prepare("SELECT src, dst, rel FROM edges WHERE inverse_of IS NULL")?;
        for row in stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })? {
            let (s, d, rel) = row?;
            let pair = if s <= d { (s, d) } else { (d, s) };
            pairs.entry(pair).or_default().insert(rel);
        }
        drop(stmt);
        for ((src, dst), rels) in pairs {
            let rel_list: Vec<&String> = rels.iter().collect();
            for i in 0..rel_list.len() {
                for j in (i + 1)..rel_list.len() {
                    if ontology.are_disjoint(rel_list[i], rel_list[j]) {
                        disjoint_violations.push(DisjointViolation {
                            src: src.clone(),
                            dst: dst.clone(),
                            rel_a: rel_list[i].clone(),
                            rel_b: rel_list[j].clone(),
                        });
                    }
                }
            }
        }
    }

    // Superseded-dependency staleness: notes linking via `depends_on` / `implements`
    // / `references` to a note that has an incoming `supersedes` edge.
    let mut stale_dependencies = Vec::new();
    let mut stmt = conn.prepare(
        "SELECT DISTINCT e.src, e.rel, e.dst, s.src
         FROM edges e
         JOIN edges s ON s.dst = e.dst AND s.rel = 'supersedes' AND s.inverse_of IS NULL
         WHERE e.inverse_of IS NULL
           AND e.rel IN ('depends_on', 'implements', 'references')
           AND e.src <> s.src
         ORDER BY e.src, e.rel, e.dst
         LIMIT 50",
    )?;
    for row in stmt.query_map([], |r| {
        Ok(StaleDependency {
            note: r.get(0)?,
            relation: r.get(1)?,
            target: r.get(2)?,
            superseded_by: r.get(3)?,
        })
    })? {
        stale_dependencies.push(row?);
    }

    Ok(OntologyHealth {
        total_notes,
        known_class_notes,
        unknown_class_notes,
        default_note_class_count,
        coverage_pct,
        unknown_classes,
        untyped_hubs,
        relation_usage,
        dead_relations,
        review_stats,
        cycles,
        disjoint_violations,
        stale_dependencies,
    })
}

fn find_cycle_path(
    adj: &BTreeMap<String, BTreeSet<String>>,
    src: &str,
    dst: &str,
) -> Option<Vec<String>> {
    if src == dst {
        return Some(vec![src.to_string(), src.to_string()]);
    }
    let mut queue = VecDeque::from([dst.to_string()]);
    let mut parent: HashMap<String, String> = HashMap::new();
    let mut seen = HashSet::from([dst.to_string()]);
    while let Some(node) = queue.pop_front() {
        let Some(nexts) = adj.get(&node) else {
            continue;
        };
        for next in nexts {
            if next == src {
                let mut path = vec![src.to_string()];
                let mut rev = vec![node.clone()];
                let mut cur = node.clone();
                while let Some(prev) = parent.get(&cur) {
                    rev.push(prev.clone());
                    cur = prev.clone();
                }
                rev.reverse();
                path.extend(rev);
                path.push(src.to_string());
                return Some(path);
            }
            if seen.insert(next.clone()) {
                parent.insert(next.clone(), node.clone());
                queue.push_back(next.clone());
            }
        }
    }
    None
}

// --- Ontology diff & impact preview ----------------------------------------

/// Impact preview comparing the current ontology against a proposed one.
#[derive(Debug, Clone, Serialize)]
pub struct OntologyDiff {
    pub added_classes: Vec<String>,
    pub removed_classes: Vec<String>,
    pub changed_classes: Vec<String>,
    pub added_relations: Vec<String>,
    pub removed_relations: Vec<String>,
    pub changed_relations: Vec<String>,
    pub notes_gained_known_class: usize,
    pub notes_lost_known_class: usize,
    pub notes_retyped: usize,
    pub edges_lost_relation: usize,
    pub edges_domain_range_invalid: usize,
    pub verdicts_preserved: usize,
    pub verdicts_invalidated: usize,
}

/// Computes structural and graph/verdict impact of switching from `current` to
/// `proposed`.
pub fn diff_ontologies<F>(
    current: &Ontology,
    proposed: &Ontology,
    graph: Option<&Graph>,
    pair_hash_fn: F,
) -> rusqlite::Result<OntologyDiff>
where
    F: Fn(&Ontology, &str, &str) -> String,
{
    let mut added_classes = Vec::new();
    let mut removed_classes = Vec::new();
    let mut changed_classes = Vec::new();
    for (name, class) in &proposed.classes {
        match current.classes.get(name) {
            None => added_classes.push(name.clone()),
            Some(old) if old != class => changed_classes.push(name.clone()),
            _ => {}
        }
    }
    for name in current.classes.keys() {
        if !proposed.classes.contains_key(name) {
            removed_classes.push(name.clone());
        }
    }

    let mut added_relations = Vec::new();
    let mut removed_relations = Vec::new();
    let mut changed_relations = Vec::new();
    for (name, rel) in &proposed.relations {
        match current.relations.get(name) {
            None => added_relations.push(name.clone()),
            Some(old) if old != rel => changed_relations.push(name.clone()),
            _ => {}
        }
    }
    for name in current.relations.keys() {
        if !proposed.relations.contains_key(name) {
            removed_relations.push(name.clone());
        }
    }

    let mut notes_gained_known_class = 0usize;
    let mut notes_lost_known_class = 0usize;
    let mut notes_retyped = 0usize;
    let mut edges_lost_relation = 0usize;
    let mut edges_domain_range_invalid = 0usize;
    let mut verdicts_preserved = 0usize;
    let mut verdicts_invalidated = 0usize;

    if let Some(graph) = graph {
        let conn = graph.connection();
        let mut id_class: HashMap<String, String> = HashMap::new();
        let mut stmt = conn.prepare("SELECT id, type FROM files")?;
        for row in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
            let (id, raw_class) = row?;
            let was_known = current.resolve_class(&raw_class);
            let now_known = proposed.resolve_class(&raw_class);
            match (was_known, now_known) {
                (None, Some(_)) => notes_gained_known_class += 1,
                (Some(_), None) => notes_lost_known_class += 1,
                (Some(a), Some(b)) if a != b => notes_retyped += 1,
                _ => {}
            }
            id_class.insert(id, raw_class);
        }
        drop(stmt);

        let mut stmt = conn.prepare(
            "SELECT src, dst, rel FROM edges WHERE origin IN ('frontmatter', 'kbx') AND inverse_of IS NULL",
        )?;
        for row in stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })? {
            let (src, dst, rel) = row?;
            let Some(rel_key) = proposed.lookup(&rel) else {
                if current.lookup(&rel).is_some() {
                    edges_lost_relation += 1;
                }
                continue;
            };
            if let (Some(sc), Some(dc)) = (id_class.get(&src), id_class.get(&dst))
                && proposed.resolve_class(sc).is_some()
                && proposed.resolve_class(dc).is_some()
                && (!proposed.admits(rel_key.domain(), sc) || !proposed.admits(rel_key.range(), dc))
            {
                edges_domain_range_invalid += 1;
            }
        }
        drop(stmt);

        // Count distinct cached non-error verdict candidates preserved vs invalidated.
        let mut stmt = conn.prepare(
            "SELECT DISTINCT v.cid, s.type, d.type
             FROM verdicts v
             JOIN candidates c ON c.cid = v.cid
             JOIN files s ON s.id = c.src
             JOIN files d ON d.id = c.dst
             WHERE v.verdict IS NOT 'error'",
        )?;
        for row in stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })? {
            let (_, sc, dc) = row?;
            if pair_hash_fn(current, &sc, &dc) == pair_hash_fn(proposed, &sc, &dc) {
                verdicts_preserved += 1;
            } else {
                verdicts_invalidated += 1;
            }
        }
    }

    Ok(OntologyDiff {
        added_classes,
        removed_classes,
        changed_classes,
        added_relations,
        removed_relations,
        changed_relations,
        notes_gained_known_class,
        notes_lost_known_class,
        notes_retyped,
        edges_lost_relation,
        edges_domain_range_invalid,
        verdicts_preserved,
        verdicts_invalidated,
    })
}

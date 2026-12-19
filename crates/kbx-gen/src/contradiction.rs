//! Deterministic contradiction / supersession candidate generator.
//!
//! Pairs unlinked, same-class notes whose class can supersede or contradict
//! (e.g., `Decision`, `Procedure`, `Policy`, `Runbook`, or any class admitted by
//! `supersedes`) when they exhibit high similarity AND share entities, mentions,
//! or distinctive terms.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::rc::Rc;

use kbx_core::{ANY, DEFAULT_CLASS, Graph, Ontology, suppressed_pairs};
use serde_json::json;

use crate::pipeline::Budget;
use crate::search::{Query, Search};
use crate::snapshot::{Snapshot, ordered};
use crate::{Candidate, GenError, Generator, Scope};

const NEIGHBORS: usize = 20;
const QUERY_CHARS: usize = 1000;
const DEFAULT_MAX_SEARCHES: usize = 250;

/// Normative/operational class names (or ancestors) eligible for contradiction
/// and supersession pairing when the ontology defines `contradicts` or
/// `supersedes`.
const NORMATIVE_CLASSES: &[&str] = &[
    "Decision",
    "Procedure",
    "Policy",
    "Runbook",
    "Playbook",
    "Sop",
    "Rule",
    "Guideline",
    "Adr",
    "Rfc",
    "Standard",
];

const STOPWORDS: &[&str] = &[
    "about",
    "after",
    "again",
    "against",
    "also",
    "because",
    "before",
    "being",
    "between",
    "could",
    "decision",
    "does",
    "each",
    "from",
    "have",
    "into",
    "just",
    "more",
    "most",
    "must",
    "note",
    "notes",
    "only",
    "other",
    "over",
    "policy",
    "procedure",
    "same",
    "should",
    "since",
    "some",
    "such",
    "than",
    "that",
    "their",
    "them",
    "then",
    "there",
    "these",
    "they",
    "this",
    "those",
    "through",
    "under",
    "until",
    "very",
    "what",
    "when",
    "where",
    "which",
    "while",
    "with",
    "would",
];

/// Pairs high-similarity same-class Decision/Policy/Procedure notes sharing
/// entities, mentions, or distinctive subject terms for contradiction or
/// supersession review.
pub struct ContradictionPair {
    search: Option<Rc<dyn Search>>,
    max_searches: usize,
}

impl Default for ContradictionPair {
    fn default() -> Self {
        Self::new()
    }
}

impl ContradictionPair {
    /// Deterministic mode using graph mentions/neighbors + lexical overlap.
    pub fn new() -> ContradictionPair {
        ContradictionPair {
            search: None,
            max_searches: DEFAULT_MAX_SEARCHES,
        }
    }

    /// Combines shared mentions/entities with an in-process [`Search`] backend
    /// (vectors + BM25) for semantic similarity scoring.
    pub fn with_search(search: Rc<dyn Search>, max_searches: usize) -> ContradictionPair {
        ContradictionPair {
            search: Some(search),
            max_searches: max_searches.max(1),
        }
    }
}

struct EligibleNote {
    id: String,
    class: String,
    path: String,
    text: String,
    title_terms: BTreeSet<String>,
    body_terms: BTreeSet<String>,
    mentions: BTreeSet<String>,
}

impl Generator for ContradictionPair {
    fn name(&self) -> &'static str {
        "contradiction_pair"
    }

    fn run(&self, g: &Graph, scope: &Scope<'_>) -> Result<Vec<Candidate>, GenError> {
        self.run_within(g, scope, Budget::default())
    }

    fn run_within(
        &self,
        g: &Graph,
        scope: &Scope<'_>,
        budget: Budget,
    ) -> Result<Vec<Candidate>, GenError> {
        let ontology = scope.ontology;
        let has_supersedes = ontology.relations.contains_key("supersedes");
        let has_contradicts = ontology.relations.contains_key("contradicts");
        if !has_supersedes && !has_contradicts {
            return Ok(Vec::new());
        }

        let snapshot = Snapshot::load(g)?;
        let suppressed = suppressed_pairs(g.connection())?;

        // Build per-note outgoing/incoming linked targets (entities & mentions) from edges.
        let mut note_mentions: HashMap<String, BTreeSet<String>> = HashMap::new();
        {
            let mut stmt = g
                .connection()
                .prepare("SELECT src, dst FROM edges WHERE inverse_of IS NULL AND src <> dst")?;
            let rows =
                stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            for row in rows {
                let (s, d) = row?;
                note_mentions
                    .entry(s.clone())
                    .or_default()
                    .insert(d.clone());
                note_mentions.entry(d).or_default().insert(s);
            }
        }

        // Load titles and aliases for term matching.
        let mut titles: HashMap<String, String> = HashMap::new();
        {
            let mut stmt = g.connection().prepare("SELECT id, title FROM files")?;
            let rows =
                stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            for row in rows {
                let (id, title) = row?;
                titles.insert(id, title);
            }
        }
        let mut aliases: HashMap<String, Vec<String>> = HashMap::new();
        {
            let mut stmt = g.connection().prepare("SELECT id, alias FROM aliases")?;
            let rows =
                stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            for row in rows {
                let (id, alias) = row?;
                aliases.entry(id).or_default().push(alias);
            }
        }

        // Group eligible notes by their canonical class.
        let mut by_class: BTreeMap<String, Vec<EligibleNote>> = BTreeMap::new();
        for (id, note) in &snapshot.notes {
            let Some(canon) = ontology.resolve_class(&note.class) else {
                continue;
            };
            if !is_eligible_class(ontology, canon) {
                continue;
            }
            let title = titles.get(id).map(String::as_str).unwrap_or("");
            let mut title_terms = extract_terms(title);
            if let Some(note_aliases) = aliases.get(id) {
                for alias in note_aliases {
                    title_terms.extend(extract_terms(alias));
                }
            }
            let raw = fs::read_to_string(scope.vault.join(&note.path)).unwrap_or_default();
            let body = strip_frontmatter(&raw);
            let mut body_terms = extract_terms(body);
            body_terms.extend(title_terms.iter().cloned());
            let text: String = format!("{title} {body}")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(QUERY_CHARS)
                .collect();
            let mentions = note_mentions.remove(id).unwrap_or_default();

            by_class
                .entry(canon.to_string())
                .or_default()
                .push(EligibleNote {
                    id: id.clone(),
                    class: canon.to_string(),
                    path: note.path.clone(),
                    text,
                    title_terms,
                    body_terms,
                    mentions,
                });
        }

        // Optional in-process search similarity map for same-class pairs.
        let mut search_sim: HashMap<(String, String), f64> = HashMap::new();
        if let Some(backend) = &self.search {
            let mut class_of: HashMap<&str, &str> = HashMap::new();
            let mut queries: Vec<&EligibleNote> = Vec::new();
            for (cls, group) in &by_class {
                if group.len() < 2 {
                    continue;
                }
                for n in group {
                    class_of.insert(n.id.as_str(), cls.as_str());
                    if scope.note.is_none_or(|wanted| wanted == n.id) {
                        queries.push(n);
                    }
                }
            }
            queries.sort_by(|a, b| a.id.cmp(&b.id));
            for note in queries.into_iter().take(self.max_searches) {
                if note.text.is_empty() {
                    continue;
                }
                let q = Query::Note {
                    note: &note.id,
                    text: &note.text,
                };
                if let Ok(hits) = backend.search(&q, NEIGHBORS) {
                    for hit in hits {
                        if hit.note == note.id {
                            continue;
                        }
                        if class_of.get(hit.note.as_str()) == Some(&note.class.as_str()) {
                            let pair = ordered(&note.id, &hit.note);
                            let entry = search_sim.entry(pair).or_insert(0.0);
                            if hit.score > *entry {
                                *entry = hit.score;
                            }
                        }
                    }
                }
            }
        }

        let mut candidates = Vec::new();
        for (cls, mut group) in by_class {
            if group.len() < 2 {
                continue;
            }
            group.sort_by(|a, b| a.id.cmp(&b.id));

            let mut candidate_rels = Vec::new();
            if rel_admits_pair(ontology, "supersedes", &cls) {
                candidate_rels.push("supersedes");
            }
            if rel_admits_pair(ontology, "contradicts", &cls) {
                candidate_rels.push("contradicts");
            }
            if candidate_rels.is_empty() {
                continue;
            }

            // Build inverted index over mentions and title terms so large
            // classes never run O(N^2) comparisons across unrelated notes.
            let mut buckets: HashMap<String, Vec<usize>> = HashMap::new();
            for (idx, note) in group.iter().enumerate() {
                for m in &note.mentions {
                    buckets.entry(format!("m:{m}")).or_default().push(idx);
                }
                for t in &note.title_terms {
                    buckets.entry(format!("t:{t}")).or_default().push(idx);
                }
            }

            let mut candidate_pairs: HashSet<(usize, usize)> = HashSet::new();
            for indices in buckets.values() {
                if indices.len() < 2 || indices.len() > 80 {
                    continue;
                }
                for i in 0..indices.len() {
                    for j in (i + 1)..indices.len() {
                        let (a, b) = (indices[i].min(indices[j]), indices[i].max(indices[j]));
                        candidate_pairs.insert((a, b));
                    }
                }
            }
            // Also include any pairs surfaced by vector/BM25 search in this class.
            let idx_by_id: HashMap<&str, usize> = group
                .iter()
                .enumerate()
                .map(|(i, n)| (n.id.as_str(), i))
                .collect();
            for (s, d) in search_sim.keys() {
                if let (Some(&i), Some(&j)) = (idx_by_id.get(s.as_str()), idx_by_id.get(d.as_str()))
                    && i != j
                {
                    candidate_pairs.insert((i.min(j), i.max(j)));
                }
            }

            for (i, j) in candidate_pairs {
                let a = &group[i];
                let b = &group[j];
                if let Some(wanted) = scope.note
                    && a.id != wanted
                    && b.id != wanted
                {
                    continue;
                }
                if snapshot.linked(&a.id, &b.id) {
                    continue;
                }
                let pair = ordered(&a.id, &b.id);
                if suppressed.contains(&pair) {
                    continue;
                }

                let shared_mentions: Vec<String> = a
                    .mentions
                    .intersection(&b.mentions)
                    .filter(|m| m.as_str() != a.id && m.as_str() != b.id)
                    .cloned()
                    .collect();
                let shared_terms: Vec<String> = a
                    .title_terms
                    .intersection(&b.title_terms)
                    .cloned()
                    .collect();

                let lex_sim = jaccard(&a.body_terms, &b.body_terms);
                let title_sim = jaccard(&a.title_terms, &b.title_terms);
                let vec_sim = search_sim.get(&pair).copied().unwrap_or(0.0);
                let similarity = vec_sim.max(lex_sim).max(title_sim);

                let strong_vec =
                    vec_sim >= 0.45 && (!shared_mentions.is_empty() || shared_terms.len() >= 2);
                let strong_mentions = !shared_mentions.is_empty() && similarity >= 0.25;
                let strong_terms = shared_terms.len() >= 2 && similarity >= 0.35;

                if !(strong_vec || strong_mentions || strong_terms) {
                    continue;
                }

                let mention_bonus = ((shared_mentions.len() as f64) * 0.12).min(0.30);
                let term_bonus = ((shared_terms.len() as f64) * 0.06).min(0.20);
                let score = (0.55 * similarity + mention_bonus + term_bonus).clamp(0.0, 1.0);

                let _ = &a.path;
                let _ = &b.path;
                candidates.push(Candidate {
                    src: pair.0,
                    dst: pair.1,
                    score,
                    features: json!({
                        "same_class": cls,
                        "shared_mentions": shared_mentions,
                        "shared_terms": shared_terms,
                        "similarity": (similarity * 1000.0).round() / 1000.0,
                        "candidate_relations": candidate_rels,
                    }),
                });
            }
        }

        candidates.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.src.cmp(&b.src))
                .then_with(|| a.dst.cmp(&b.dst))
        });
        candidates.truncate(budget.per_run);
        Ok(candidates)
    }
}

fn rel_admits_pair(ontology: &Ontology, rel_name: &str, cls: &str) -> bool {
    ontology
        .relations
        .get(rel_name)
        .is_some_and(|r| ontology.admits(&r.domain, cls) && ontology.admits(&r.range, cls))
}

fn is_eligible_class(ontology: &Ontology, canonical: &str) -> bool {
    if canonical == DEFAULT_CLASS {
        return false;
    }
    // 1. Explicitly admitted as both source and target of `supersedes` (when non-`any`).
    if let Some(sup) = ontology.relations.get("supersedes")
        && !sup.domain.iter().any(|c| c == ANY)
        && !sup.range.iter().any(|c| c == ANY)
        && rel_admits_pair(ontology, "supersedes", canonical)
    {
        return true;
    }
    // 2. Normative/operational class (or subclass thereof) admitted by `supersedes` or `contradicts`.
    let is_normative = ontology.ancestors(canonical).iter().any(|anc| {
        NORMATIVE_CLASSES
            .iter()
            .any(|n| n.eq_ignore_ascii_case(anc))
    });
    is_normative
        && (rel_admits_pair(ontology, "supersedes", canonical)
            || rel_admits_pair(ontology, "contradicts", canonical))
}

fn strip_frontmatter(src: &str) -> &str {
    let trimmed = src.strip_prefix('\u{feff}').unwrap_or(src);
    let rest = if let Some(r) = trimmed.strip_prefix("---\n") {
        r
    } else if let Some(r) = trimmed.strip_prefix("---\r\n") {
        r
    } else {
        return src;
    };
    for marker in ["\n---\n", "\n---\r\n", "\r\n---\r\n"] {
        if let Some(pos) = rest.find(marker) {
            return &rest[pos + marker.len()..];
        }
    }
    src
}

fn extract_terms(text: &str) -> BTreeSet<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .map(str::to_ascii_lowercase)
        .filter(|w| w.len() >= 4 && !STOPWORDS.contains(&w.as_str()))
        .collect()
}

fn jaccard(a: &BTreeSet<String>, b: &BTreeSet<String>) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let inter = a.intersection(b).count();
    if inter == 0 {
        return 0.0;
    }
    let union = a.len() + b.len() - inter;
    inter as f64 / union as f64
}

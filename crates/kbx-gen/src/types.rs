//! Deterministic zero-cost class proposals for untyped (`Note` or unknown-class)
//! notes using typed neighbor edges + ontology domain/range constraints, folder
//! priors, and local kNN search/vector voting.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::Path;

use kbx_core::{
    ANY, DEFAULT_CLASS, Graph, Ontology, TypeEvidence, has_type_tables, rejected_type_pairs,
};

use crate::GenError;
use crate::search::{Query, Search};

const NEIGHBORS: usize = 15;
const QUERY_CHARS: usize = 1000;
const W_NEIGHBOR: f64 = 0.45;
const W_VECTOR: f64 = 0.40;
const W_FOLDER: f64 = 0.25;
/// Mild Bayesian shrinkage denominator so single-signal folder-only notes
/// (`active_weight = 0.25`) cannot outrank multi-signal `nbr+fld+vec` hubs.
const PRIOR_WEIGHT: f64 = 0.15;

/// Options controlling deterministic node type proposal generation.
#[derive(Debug, Clone)]
pub struct TypeSuggestOptions {
    /// Restrict proposals to a single note id when set.
    pub note: Option<String>,
    /// Maximum number of proposals returned.
    pub limit: usize,
    /// Maximum number of notes queried against the search/vector backend.
    pub search_limit: usize,
    /// Minimum combined confidence score in `[0.0, 1.0]` to emit a proposal.
    pub min_score: f64,
}

impl Default for TypeSuggestOptions {
    fn default() -> Self {
        TypeSuggestOptions {
            note: None,
            limit: 500,
            search_limit: 500,
            min_score: 0.15,
        }
    }
}

struct FileRow {
    id: String,
    path: String,
    class: String,
    scope: Option<String>,
}

/// Generates deterministic class proposals for untyped (`Note` or unknown-class)
/// notes without writing to the vault or calling an LLM.
pub fn suggest_types(
    g: &Graph,
    vault: &Path,
    ontology: &Ontology,
    search: Option<&dyn Search>,
    options: &TypeSuggestOptions,
) -> Result<Vec<(String, String, f64, TypeEvidence)>, GenError> {
    let candidate_classes: Vec<String> = ontology
        .classes
        .keys()
        .filter(|c| c.as_str() != DEFAULT_CLASS)
        .cloned()
        .collect();
    if candidate_classes.is_empty() {
        return Ok(Vec::new());
    }

    let conn = g.connection();
    let mut stmt = conn.prepare("SELECT id, path, type, scope FROM files ORDER BY id")?;
    let files: Vec<FileRow> = stmt
        .query_map([], |r| {
            Ok(FileRow {
                id: r.get(0)?,
                path: r.get(1)?,
                class: r.get(2)?,
                scope: r.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    drop(stmt);

    let accepted_set: HashSet<String> = if has_type_tables(conn)? {
        let mut stmt = conn.prepare("SELECT note_id FROM accepted_types")?;
        stmt.query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<_>>()?
    } else {
        HashSet::new()
    };
    let rejected = rejected_type_pairs(g, ontology)?;

    // Map each note id to its canonical non-Note class (if typed).
    let mut known_class: HashMap<String, String> = HashMap::new();
    let mut folder_counts: HashMap<String, BTreeMap<String, usize>> = HashMap::new();
    let mut scope_counts: HashMap<String, BTreeMap<String, usize>> = HashMap::new();
    let mut untyped: Vec<&FileRow> = Vec::new();

    for f in &files {
        if let Some(canon) = ontology.resolve_class(&f.class)
            && canon != DEFAULT_CLASS
        {
            known_class.insert(f.id.clone(), canon.to_string());
            let dir = parent_dir(&f.path);
            if !dir.is_empty() {
                *folder_counts
                    .entry(dir.to_string())
                    .or_default()
                    .entry(canon.to_string())
                    .or_default() += 1;
            }
            if let Some(scope) = &f.scope {
                *scope_counts
                    .entry(scope.clone())
                    .or_default()
                    .entry(canon.to_string())
                    .or_default() += 1;
            }
        } else if !accepted_set.contains(&f.id)
            && options.note.as_deref().is_none_or(|wanted| wanted == f.id)
        {
            untyped.push(f);
        }
    }

    if untyped.is_empty() {
        return Ok(Vec::new());
    }

    // Load edges once to compute both graph degrees and neighbor/ontology votes.
    let mut degree: HashMap<String, usize> = HashMap::new();
    let mut raw_neighbor_votes: HashMap<String, BTreeMap<String, f64>> = HashMap::new();
    let untyped_ids: HashSet<&str> = untyped.iter().map(|f| f.id.as_str()).collect();

    let mut stmt =
        conn.prepare("SELECT src, dst, rel, weight FROM edges WHERE inverse_of IS NULL")?;
    let edge_rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, Option<f64>>(3)?,
        ))
    })?;
    for row in edge_rows {
        let (src, dst, rel, weight) = row?;
        if src == dst {
            continue;
        }
        *degree.entry(src.clone()).or_default() += 1;
        *degree.entry(dst.clone()).or_default() += 1;

        let w = weight.unwrap_or(0.5).clamp(0.1, 2.0);
        let rel_def = ontology.lookup(&rel);

        if untyped_ids.contains(src.as_str()) {
            let entry = raw_neighbor_votes.entry(src.clone()).or_default();
            // Deductive domain vote from ontology relation definition.
            let mut domain_specific = false;
            if let Some(rk) = &rel_def {
                let endpoints = if rk.inverted {
                    &rk.relation.range
                } else {
                    &rk.relation.domain
                };
                if !endpoints.iter().any(|c| c == ANY) {
                    domain_specific = true;
                    let share = 2.0 / (endpoints.len().max(1) as f64);
                    for cls in endpoints {
                        if let Some(canon) = ontology.resolve_class(cls)
                            && canon != DEFAULT_CLASS
                        {
                            *entry.entry(canon.to_string()).or_default() += share;
                        }
                    }
                }
            }
            if !domain_specific && let Some(dst_cls) = known_class.get(&dst) {
                *entry.entry(dst_cls.clone()).or_default() += w;
            }
        }

        if untyped_ids.contains(dst.as_str()) {
            let entry = raw_neighbor_votes.entry(dst.clone()).or_default();
            // Deductive range vote from ontology relation definition.
            let mut range_specific = false;
            if let Some(rk) = &rel_def {
                let endpoints = if rk.inverted {
                    &rk.relation.domain
                } else {
                    &rk.relation.range
                };
                if !endpoints.iter().any(|c| c == ANY) {
                    range_specific = true;
                    let share = 2.0 / (endpoints.len().max(1) as f64);
                    for cls in endpoints {
                        if let Some(canon) = ontology.resolve_class(cls)
                            && canon != DEFAULT_CLASS
                        {
                            *entry.entry(canon.to_string()).or_default() += share;
                        }
                    }
                }
            }
            if !range_specific && let Some(src_cls) = known_class.get(&src) {
                *entry.entry(src_cls.clone()).or_default() += w;
            }
        }
    }
    drop(stmt);

    // Prioritize highest-degree untyped hubs first when vector/search limit applies.
    untyped.sort_by(|a, b| {
        let da = degree.get(&a.id).copied().unwrap_or(0);
        let db = degree.get(&b.id).copied().unwrap_or(0);
        db.cmp(&da).then_with(|| a.id.cmp(&b.id))
    });

    // Preload section ranges if we have a search backend.
    let sections_by_note: HashMap<String, Vec<(usize, usize)>> = if search.is_some() {
        let mut map: HashMap<String, Vec<(usize, usize)>> = HashMap::new();
        let mut stmt =
            conn.prepare("SELECT id, start_line, end_line FROM sections ORDER BY id, start_line")?;
        for row in stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)? as usize,
                r.get::<_, i64>(2)? as usize,
            ))
        })? {
            let (id, start, end) = row?;
            if untyped_ids.contains(id.as_str()) {
                map.entry(id).or_default().push((start, end));
            }
        }
        map
    } else {
        HashMap::new()
    };

    let mut proposals = Vec::new();
    let mut searches_run = 0usize;
    let mut search_broken = false;

    for note in untyped {
        let neighbor_votes = raw_neighbor_votes
            .get(&note.id)
            .map(normalize_map)
            .unwrap_or_default();

        let dir = parent_dir(&note.path);
        let folder_votes = folder_counts
            .get(dir)
            .filter(|m| m.values().sum::<usize>() >= 1)
            .or_else(|| {
                note.scope
                    .as_deref()
                    .and_then(|s| scope_counts.get(s))
                    .filter(|m| m.values().sum::<usize>() >= 2)
            })
            .map(normalize_counts)
            .unwrap_or_default();

        let mut vector_votes = BTreeMap::new();
        if let Some(backend) = search
            && !search_broken
            && searches_run < options.search_limit
        {
            let text = read_note_query(vault, &note.path, sections_by_note.get(&note.id));
            if !text.is_empty() {
                searches_run += 1;
                let query = Query::Note {
                    note: &note.id,
                    text: &text,
                };
                match backend.search(&query, NEIGHBORS) {
                    Ok(hits) => {
                        let mut raw_vec: BTreeMap<String, f64> = BTreeMap::new();
                        for hit in hits {
                            if hit.note == note.id {
                                continue;
                            }
                            if let Some(cls) = known_class.get(&hit.note) {
                                let s = hit.score.max(0.0);
                                if s > 0.0 {
                                    *raw_vec.entry(cls.clone()).or_default() += s;
                                }
                            }
                        }
                        vector_votes = normalize_map(&raw_vec);
                    }
                    Err(_) => {
                        // Graceful degradation when search index isn't built yet.
                        search_broken = true;
                    }
                }
            }
        }

        let active_weight = if neighbor_votes.is_empty() {
            0.0
        } else {
            W_NEIGHBOR
        } + if vector_votes.is_empty() {
            0.0
        } else {
            W_VECTOR
        } + if folder_votes.is_empty() {
            0.0
        } else {
            W_FOLDER
        };
        if active_weight == 0.0 {
            continue;
        }

        let mut best: Option<(String, f64)> = None;
        for cls in &candidate_classes {
            if rejected.contains(&(note.id.clone(), cls.clone())) {
                continue;
            }
            let nv = neighbor_votes.get(cls).copied().unwrap_or(0.0);
            let vv = vector_votes.get(cls).copied().unwrap_or(0.0);
            let fv = folder_votes.get(cls).copied().unwrap_or(0.0);
            let score =
                (W_NEIGHBOR * nv + W_VECTOR * vv + W_FOLDER * fv) / (active_weight + PRIOR_WEIGHT);
            if score < options.min_score {
                continue;
            }
            let better = best.as_ref().is_none_or(|(prev_cls, prev_score)| {
                score > *prev_score
                    || ((score - *prev_score).abs() < 1e-12 && cls.as_str() < prev_cls.as_str())
            });
            if better {
                best = Some((cls.clone(), score));
            }
        }

        if let Some((proposed_class, score)) = best {
            proposals.push((
                note.id.clone(),
                proposed_class,
                score.clamp(0.0, 1.0),
                TypeEvidence {
                    neighbor_votes,
                    folder_votes,
                    vector_votes,
                    judge_class: None,
                    judge_rationale: None,
                },
            ));
        }
    }

    proposals.sort_by(|a, b| b.2.total_cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
    proposals.truncate(options.limit);
    Ok(proposals)
}

fn parent_dir(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

fn normalize_map(raw: &BTreeMap<String, f64>) -> BTreeMap<String, f64> {
    let total: f64 = raw.values().sum();
    if total <= 0.0 {
        return BTreeMap::new();
    }
    raw.iter()
        .map(|(k, v)| (k.clone(), (*v / total * 1000.0).round() / 1000.0))
        .collect()
}

fn normalize_counts(raw: &BTreeMap<String, usize>) -> BTreeMap<String, f64> {
    let total: usize = raw.values().sum();
    if total == 0 {
        return BTreeMap::new();
    }
    raw.iter()
        .map(|(k, v)| {
            (
                k.clone(),
                ((*v as f64 / total as f64) * 1000.0).round() / 1000.0,
            )
        })
        .collect()
}

fn read_note_query(vault: &Path, rel_path: &str, sections: Option<&Vec<(usize, usize)>>) -> String {
    let Ok(src) = fs::read_to_string(vault.join(rel_path)) else {
        return String::new();
    };
    let lines: Vec<&str> = src.lines().collect();
    if let Some(ranges) = sections
        && !ranges.is_empty()
    {
        let share = QUERY_CHARS / ranges.len().max(1);
        let parts: Vec<String> = ranges
            .iter()
            .map(|&(start, end)| {
                let end = end.min(lines.len());
                let slice = lines.get(start.saturating_sub(1)..end).unwrap_or_default();
                slice
                    .iter()
                    .flat_map(|l| l.split_whitespace())
                    .collect::<Vec<_>>()
                    .join(" ")
                    .chars()
                    .take(share)
                    .collect()
            })
            .filter(|s: &String| !s.is_empty())
            .collect();
        if !parts.is_empty() {
            return parts.join(" ");
        }
    }
    src.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(QUERY_CHARS)
        .collect()
}

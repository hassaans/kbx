use std::collections::{BTreeMap, HashMap};

use kbx_core::Graph;
use serde_json::json;

use crate::pipeline::Budget;
use crate::snapshot::Snapshot;
use crate::{Candidate, GenError, Generator, Scope};

/// Low, because §5 ranks these by the other signals: a pair with nothing else
/// going for it sorts below any pair that has.
const SCORE: f64 = 0.1;

/// Notes missing a relation their class `requires`, paired with each note of
/// the same scope that the relation's `range` allows.
#[derive(Debug, Clone, Copy)]
pub struct SchemaGap;

impl Generator for SchemaGap {
    fn name(&self) -> &'static str {
        "schema_gap"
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
        let snapshot = Snapshot::load(g)?;
        // A hidden link has no edge but still meets the requirement, as in
        // `kbx lint`. An inverse stated by the target has an edge and no link.
        let mut met = g.connection().prepare(
            "SELECT EXISTS(SELECT 1 FROM links WHERE src = ?1 AND key = ?2)
                 OR EXISTS(SELECT 1 FROM edges WHERE src = ?1 AND rel = ?2)",
        )?;

        // Pre-group notes by scope once (`O(N)`) so large vaults never run
        // an `O(N^2)` scan over all notes per missing note.
        let mut by_scope: HashMap<Option<&str>, Vec<(&str, &str)>> = HashMap::new();
        for (id, note) in &snapshot.notes {
            by_scope
                .entry(note.scope.as_deref())
                .or_default()
                .push((id.as_str(), note.class.as_str()));
        }

        let max_total = budget.per_run.saturating_mul(2).max(1);
        let max_per_note = budget.per_note.max(1);
        let mut gaps: BTreeMap<(&str, &str), Vec<&str>> = BTreeMap::new();

        for (id, note) in &snapshot.notes {
            if gaps.len() >= max_total {
                break;
            }
            let Some(canonical_class) = scope.ontology.resolve_class(&note.class) else {
                continue;
            };
            let required = scope.ontology.required_relations(canonical_class);
            if required.is_empty() {
                continue;
            }
            let Some(peers) = by_scope.get(&note.scope.as_deref()) else {
                continue;
            };

            for key in required {
                let Some(relation) = scope.ontology.lookup(key) else {
                    continue;
                };
                let mut satisfied =
                    met.query_row([id.as_str(), key], |row| row.get::<_, bool>(0))?;
                if !satisfied && !relation.inverted {
                    if relation.name != key {
                        satisfied = met
                            .query_row([id.as_str(), relation.name], |row| row.get::<_, bool>(0))?;
                    }
                    if !satisfied {
                        for source_key in &relation.relation.source_keys {
                            if met.query_row([id.as_str(), source_key.as_str()], |row| {
                                row.get::<_, bool>(0)
                            })? {
                                satisfied = true;
                                break;
                            }
                        }
                    }
                }
                if satisfied {
                    continue;
                }
                let range = relation.range();
                let mut added_for_note = 0usize;
                for &(other, other_class) in peers {
                    if let Some(wanted) = scope.note
                        && id.as_str() != wanted
                        && other != wanted
                    {
                        continue;
                    }
                    if other != id.as_str()
                        && scope.ontology.admits(range, other_class)
                        && !snapshot.linked(id, other)
                    {
                        gaps.entry((id.as_str(), other)).or_default().push(key);
                        added_for_note += 1;
                        if added_for_note >= max_per_note || gaps.len() >= max_total {
                            break;
                        }
                    }
                }
            }
        }
        let candidates = gaps.into_iter().map(|((src, dst), relations)| Candidate {
            src: src.to_string(),
            dst: dst.to_string(),
            score: SCORE,
            features: json!({ "src": src, "relations": relations }),
        });
        Ok(candidates.collect())
    }
}

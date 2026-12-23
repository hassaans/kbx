use std::collections::{BTreeMap, HashMap};
use std::fs;

use kbx_core::{Graph, suppressed_pairs};
use rusqlite::{OptionalExtension, params};
use serde_json::json;
use tracing::warn;

use crate::pipeline::Budget;
use crate::search::{Query, Search, SearchError};
use crate::snapshot::{Snapshot, ordered};
use crate::{Candidate, GenError, Generator, Scope};

/// Hits to ask for per note (§5).
const NEIGHBORS: usize = 20;

/// A query this long says what a note is about; more only slows the search.
const QUERY_CHARS: usize = 1000;

/// The most searches in one run for QMD. A qmd search is a subprocess that
/// loads its models, so each costs seconds, whatever the candidate budget says.
pub const MAX_SEARCHES: usize = 100;

/// The default searches per run for the in-process built-in engine, which runs
/// vector/BM25 queries in memory with no subprocess overhead.
pub const BUILTIN_MAX_SEARCHES: usize = 1000;

/// `meta` table key holding the rotating note offset for `qmd_knn` when
/// rotation is enabled.
pub const KNN_CURSOR_META: &str = "knn_cursor";

/// Failed searches in a row that say the backend is broken, not one query: a
/// qmd that runs out of memory fails that query alone.
const FAILURES_IN_A_ROW: usize = 3;

/// The topical neighbours of each note, from a [`Search`] backend: one search
/// per note, the least linked notes first, up to `max_searches` (rotating across
/// consecutive runs when enabled). Scored by the best hit between the two notes.
pub struct QmdKnn {
    search: Box<dyn Search>,
    max_searches: usize,
    rotate: bool,
}

impl QmdKnn {
    /// Searches with `search`, using QMD's default [`MAX_SEARCHES`] cap and no
    /// cursor rotation.
    pub fn new(search: Box<dyn Search>) -> QmdKnn {
        QmdKnn {
            search,
            max_searches: MAX_SEARCHES,
            rotate: false,
        }
    }

    /// Configures the per-run search cap and whether consecutive runs advance a
    /// persistent cursor in `meta` (`knn_cursor`) to cover large vaults without
    /// rescanning the same low-degree notes.
    pub fn with_limit(mut self, max_searches: usize, rotate: bool) -> QmdKnn {
        self.max_searches = max_searches.max(1);
        self.rotate = rotate;
        self
    }
}

/// The best hit between two notes, with the section at each end.
struct Best {
    score: f64,
    sections: [(String, String); 2],
}

impl Generator for QmdKnn {
    fn name(&self) -> &'static str {
        "qmd_knn"
    }

    fn run(&self, g: &Graph, scope: &Scope<'_>) -> Result<Vec<Candidate>, GenError> {
        self.run_within(g, scope, Budget::default())
    }

    /// Stops searching once it holds a whole run's worth of pairs.
    fn run_within(
        &self,
        g: &Graph,
        scope: &Scope<'_>,
        budget: Budget,
    ) -> Result<Vec<Candidate>, GenError> {
        let snapshot = Snapshot::load(g)?;
        let suppressed = suppressed_pairs(g.connection())?;
        let mut statement = g.connection().prepare(
            "SELECT id, key, start_line, end_line FROM sections ORDER BY id, start_line",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?;
        let mut sections: HashMap<String, Vec<(String, usize, usize)>> = HashMap::new();
        for row in rows {
            let (id, key, start, end): (String, String, i64, i64) = row?;
            let lines = (key, start as usize, end as usize);
            sections.entry(id).or_default().push(lines);
        }

        let mut notes: Vec<_> = snapshot
            .notes
            .iter()
            .filter(|(id, _)| scope.note.is_none_or(|wanted| wanted == *id))
            .collect();
        if self.rotate {
            // Stable ordering by note id so the rotating cursor visits every
            // note deterministically even as edge degrees change between runs.
            notes.sort_by_key(|(id, _)| *id);
        } else {
            notes.sort_by_key(|(id, _)| (snapshot.degree(id), *id));
        }

        let use_cursor = self.rotate && scope.note.is_none() && notes.len() > self.max_searches;
        let start_cursor = if use_cursor {
            read_cursor(g).map(|c| c % notes.len()).unwrap_or(0)
        } else {
            0
        };
        if start_cursor > 0 {
            notes.rotate_left(start_cursor);
        }

        let mut best: BTreeMap<(String, String), Best> = BTreeMap::new();
        let mut searches = 0;
        let mut visited = 0;
        let mut failures = Failures::default();
        for (index, (id, note)) in notes.iter().enumerate() {
            if best.len() >= budget.per_run {
                break;
            }
            if searches == self.max_searches {
                let left = notes.len() - index;
                warn!(
                    "qmd_knn stopped at {} searches, with {left} notes to go",
                    self.max_searches
                );
                break;
            }
            visited += 1;
            let path = scope.vault.join(&note.path);
            let src = match fs::read_to_string(&path) {
                Ok(src) => src,
                Err(error) => {
                    warn!("{}: {error}", path.display());
                    continue;
                }
            };
            let lines: Vec<&str> = src.lines().collect();
            let texts: Vec<_> = sections
                .get(*id)
                .into_iter()
                .flatten()
                .map(|(key, start, end)| (key, section_text(&lines, *start, *end)))
                .filter(|(_, text)| !text.is_empty())
                .collect();
            let Some(key) = longest(&texts) else { continue };
            let text = note_text(&texts);
            let query = Query::Note {
                note: id,
                text: &text,
            };
            searches += 1;
            let hits = match self.search.search(&query, NEIGHBORS) {
                Ok(hits) => {
                    failures.in_a_row = 0;
                    hits
                }
                // No search can start, so none is worth trying.
                Err(error @ SearchError::Spawn(..)) => return Err(error.into()),
                Err(error) => {
                    failures.count += 1;
                    failures.in_a_row += 1;
                    failures.last = Some((note.path.clone(), error));
                    if failures.in_a_row == FAILURES_IN_A_ROW {
                        break;
                    }
                    continue;
                }
            };
            for hit in hits {
                let known = snapshot.notes.contains_key(&hit.note);
                if !known || hit.note == **id || snapshot.linked(id, &hit.note) {
                    continue;
                }
                let pair = ordered(id, &hit.note);
                if suppressed.contains(&pair) {
                    continue;
                }
                if best.get(&pair).is_none_or(|b| hit.score > b.score) {
                    let sections = [((*id).clone(), key.clone()), (hit.note, hit.section)];
                    let score = hit.score;
                    best.insert(pair, Best { score, sections });
                }
            }
        }

        if use_cursor && visited > 0 {
            let next_cursor = (start_cursor + visited) % notes.len();
            // Best-effort: read-only graphs (e.g. `--dry-run`) skip updating meta.
            let _ = write_cursor(g, next_cursor);
        }

        if let Some((note, error)) = failures.last {
            let failed = failures.count;
            if failed == searches {
                return Err(GenError::Searches {
                    failed,
                    searches,
                    note,
                    error,
                });
            }
            let stopped = if failures.in_a_row == FAILURES_IN_A_ROW {
                format!(", and it stopped after {FAILURES_IN_A_ROW} in a row")
            } else {
                String::new()
            };
            warn!(
                "qmd_knn: {failed} of {searches} searches failed{stopped}; its candidates \
                 come from the rest. The last failure, for {note}: {error}"
            );
        }

        let candidates = best.into_iter().map(|((src, dst), best)| {
            let sections: BTreeMap<_, _> = best.sections.into_iter().collect();
            Candidate {
                src,
                dst,
                score: best.score.max(0.0),
                features: json!({ "sections": sections }),
            }
        });
        Ok(candidates.collect())
    }
}

fn read_cursor(g: &Graph) -> Option<usize> {
    g.connection()
        .query_row("SELECT v FROM meta WHERE k = ?", [KNN_CURSOR_META], |row| {
            row.get::<_, String>(0)
        })
        .optional()
        .ok()
        .flatten()
        .and_then(|v| v.parse::<usize>().ok())
}

fn write_cursor(g: &Graph, cursor: usize) -> rusqlite::Result<()> {
    g.connection().execute(
        "INSERT OR REPLACE INTO meta (k, v) VALUES (?, ?)",
        params![KNN_CURSOR_META, cursor.to_string()],
    )?;
    Ok(())
}

/// The searches that failed so far.
#[derive(Default)]
struct Failures {
    count: usize,
    in_a_row: usize,
    /// The last, with the path of the note it searched for.
    last: Option<(String, SearchError)>,
}

/// The key of the section that says the most: the end of a pair on this side,
/// since a note's search can't tell which of its sections found the hit.
fn longest<'a>(texts: &[(&'a String, String)]) -> Option<&'a String> {
    let mut longest = None;
    for (key, text) in texts {
        if longest.is_none_or(|(_, length)| text.len() > length) {
            longest = Some((*key, text.len()));
        }
    }
    longest.map(|(key, _)| key)
}

/// One query for a note, with an equal share of it for every section.
fn note_text(texts: &[(&String, String)]) -> String {
    let share = QUERY_CHARS / texts.len().max(1);
    let parts = texts.iter().map(|(_, text)| text.chars().take(share));
    let parts: Vec<String> = parts.map(Iterator::collect).collect();
    parts.join(" ")
}

/// Lines `start` to `end`, 1-based and inclusive, as one line of limited size.
fn section_text(lines: &[&str], start: usize, end: usize) -> String {
    let end = end.min(lines.len());
    let section = lines.get(start.saturating_sub(1)..end).unwrap_or_default();
    let words = section.iter().flat_map(|line| line.split_whitespace());
    let text = words.collect::<Vec<_>>().join(" ");
    text.chars().take(QUERY_CHARS).collect()
}

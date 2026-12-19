use std::collections::{HashMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};

use kbx_core::{Graph, JUDGE_ERROR, NONE, VerdictDirection, has_verdict_pair_hash};
use rusqlite::{Transaction, TransactionBehavior, params};
use serde::Deserialize;
use serde_json::Value;

use crate::{CandidateView, JudgeContext, JudgeId};

/// What a judge decided about a pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    /// The relation holds.
    Accept,
    /// No relation holds.
    Reject,
    /// For a person to decide.
    Unsure,
}

impl Decision {
    /// The value of `verdicts.verdict`.
    pub fn as_str(self) -> &'static str {
        match self {
            Decision::Accept => "accept",
            Decision::Reject => "reject",
            Decision::Unsure => "unsure",
        }
    }
}

/// A judge's answer on one pair.
#[derive(Debug, Clone, PartialEq)]
pub struct Verdict {
    /// The candidate.
    pub cid: String,
    /// The decision.
    pub decision: Decision,
    /// A word from the ontology's vocabulary.
    pub rel: String,
    /// Which way the judge says `rel` runs (`src_to_dst` or `dst_to_src`).
    /// Used when `rel` has `direction: from_model`; schema-directed relations
    /// continue to use [`kbx_core::Ontology::orient`].
    pub direction: Option<VerdictDirection>,
    /// From 0 to 1. Stored, but never a reason to accept anything (§6.3).
    pub confidence: f64,
    /// The judge's reasoning.
    pub rationale: String,
    /// This pair's share of the batch's cost, so that the rows sum to it.
    /// `None` when the backend doesn't report one.
    pub cost_usd: Option<f64>,
    /// This pair's share of the batch's cached input tokens, likewise.
    pub cached_tokens: Option<i64>,
}

/// What a call cost, as the backend reported it.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct Spend {
    pub cost_usd: Option<f64>,
    pub cached_tokens: Option<i64>,
}

#[derive(Deserialize)]
struct Answer {
    verdicts: Vec<Item>,
}

#[derive(Deserialize)]
struct Item {
    cid: String,
    rationale: String,
    verdict: Decision,
    rel: String,
    #[serde(default)]
    direction: Option<VerdictDirection>,
    confidence: f64,
}

/// Checks a schema-shaped answer against the batch it answers. Every pair must
/// be there exactly once, because a pair silently left out would look judged.
/// The reason never quotes the answer.
pub(crate) fn read_answer(
    answer: Value,
    batch: &[CandidateView],
    ctx: &JudgeContext,
    spend: Spend,
) -> Result<Vec<Verdict>, String> {
    let answer: Answer = serde_json::from_value(answer)
        .map_err(|_| "the answer doesn't match the schema".to_string())?;
    if answer.verdicts.len() != batch.len() {
        return Err(format!(
            "{} verdicts for {} pairs",
            answer.verdicts.len(),
            batch.len()
        ));
    }
    let mut pairs: HashMap<&str, &CandidateView> =
        batch.iter().map(|view| (view.cid.as_str(), view)).collect();

    let count = batch.len() as i64;
    let cached = |index: i64| {
        spend
            .cached_tokens
            .map(|total| total / count + i64::from(index < total % count))
    };
    let mut verdicts = Vec::with_capacity(batch.len());
    for (index, item) in answer.verdicts.into_iter().enumerate() {
        let Some(view) = pairs.remove(item.cid.as_str()) else {
            return Err("a verdict for a pair that wasn't asked about, or a repeat".to_string());
        };
        if !ctx.ontology.judge.vocabulary.contains(&item.rel) {
            return Err("a `rel` outside the vocabulary".to_string());
        }
        verdicts.push(Verdict {
            decision: settle(item.verdict, &item.rel, view, ctx),
            cid: item.cid,
            rel: item.rel,
            direction: item.direction,
            confidence: item.confidence.clamp(0.0, 1.0),
            rationale: item.rationale,
            cost_usd: spend.cost_usd.map(|total| total / count as f64),
            cached_tokens: cached(index as i64),
        });
    }
    Ok(verdicts)
}

/// An accepted relation that can't be written, being `none` or fitting the
/// pair's classes neither way, is for a person to look at.
fn settle(decision: Decision, rel: &str, view: &CandidateView, ctx: &JudgeContext) -> Decision {
    let writable = rel != NONE
        && ctx
            .ontology
            .orient(rel, &view.src.class, &view.dst.class)
            .is_some();
    if decision == Decision::Accept && !writable {
        Decision::Unsure
    } else {
        decision
    }
}

/// Writes a batch's verdicts, in one transaction.
pub(crate) fn store(
    g: &Graph,
    backend: JudgeId,
    model: &str,
    prompt_hash: &str,
    batch: &[CandidateView],
    ctx: &JudgeContext,
    verdicts: &[Verdict],
) -> rusqlite::Result<()> {
    let pair_hashes: HashMap<&str, String> = batch
        .iter()
        .map(|view| {
            (
                view.cid.as_str(),
                ctx.pair_hash(&view.src.class, &view.dst.class),
            )
        })
        .collect();
    let connection = g.connection();
    let tx = Transaction::new_unchecked(connection, TransactionBehavior::Immediate)?;
    let now = now();
    for verdict in verdicts {
        let pair_hash = pair_hashes.get(verdict.cid.as_str()).map(String::as_str);
        tx.execute(
            "INSERT OR REPLACE INTO verdicts (cid, backend, model, prompt_hash, verdict, rel,
                 confidence, rationale, cost_usd, cached_tokens, created_at, direction, pair_hash)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                verdict.cid,
                backend.as_str(),
                model,
                prompt_hash,
                verdict.decision.as_str(),
                verdict.rel,
                verdict.confidence,
                verdict.rationale,
                verdict.cost_usd,
                verdict.cached_tokens,
                now,
                verdict.direction.map(VerdictDirection::as_str),
                pair_hash,
            ],
        )?;
    }
    tx.commit()
}

/// The pairs in `views` that already have a non-error verdict under `(backend,
/// model)` matching either the full `prompt_hash` OR the pair's scoped
/// `pair_hash` (so editing an unrelated class or relation preserves cached
/// verdicts for unaffected pairs).
pub(crate) fn judged_views(
    g: &Graph,
    backend: JudgeId,
    model: &str,
    views: &[CandidateView],
    ctx: &JudgeContext,
) -> rusqlite::Result<HashSet<String>> {
    let with_pair_hash = has_verdict_pair_hash(g.connection())?;
    let mut exact: HashSet<String> = HashSet::new();
    let mut scoped: HashMap<String, HashSet<String>> = HashMap::new();
    if with_pair_hash {
        let mut statement = g.connection().prepare(
            "SELECT cid, prompt_hash, pair_hash FROM verdicts
             WHERE backend = ?1 AND model = ?2 AND verdict IS NOT ?3",
        )?;
        let rows = statement.query_map(params![backend.as_str(), model, JUDGE_ERROR], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })?;
        for row in rows {
            let (cid, ph, pair_h) = row?;
            if ph == ctx.prompt_hash {
                exact.insert(cid.clone());
            }
            if let Some(pair_h) = pair_h {
                scoped.entry(cid).or_default().insert(pair_h);
            }
        }
    } else {
        let mut statement = g.connection().prepare(
            "SELECT cid FROM verdicts
             WHERE backend = ?1 AND model = ?2 AND prompt_hash = ?3 AND verdict IS NOT ?4",
        )?;
        let rows = statement.query_map(
            params![backend.as_str(), model, ctx.prompt_hash, JUDGE_ERROR],
            |row| row.get::<_, String>(0),
        )?;
        for row in rows {
            exact.insert(row?);
        }
    }
    let mut done = HashSet::new();
    for view in views {
        if exact.contains(&view.cid) {
            done.insert(view.cid.clone());
            continue;
        }
        if let Some(hashes) = scoped.get(&view.cid)
            && hashes.contains(&ctx.pair_hash(&view.src.class, &view.dst.class))
        {
            done.insert(view.cid.clone());
        }
    }
    Ok(done)
}

/// Makes the stored answers matching `ctx` (by exact `prompt_hash` or scoped
/// `pair_hash`) the latest for `views`, as the review queue reads "latest".
pub(crate) fn promote(
    g: &Graph,
    backend: JudgeId,
    model: &str,
    ctx: &JudgeContext,
    views: &[&CandidateView],
) -> rusqlite::Result<()> {
    if views.is_empty() {
        return Ok(());
    }
    let with_pair_hash = has_verdict_pair_hash(g.connection())?;
    let tx = Transaction::new_unchecked(g.connection(), TransactionBehavior::Immediate)?;
    let now = now();
    for view in views {
        if with_pair_hash {
            let pair_h = ctx.pair_hash(&view.src.class, &view.dst.class);
            tx.execute(
                "INSERT OR REPLACE INTO verdicts (cid, backend, model, prompt_hash, verdict, rel,
                     confidence, rationale, cost_usd, cached_tokens, created_at, direction, pair_hash)
                 SELECT cid, backend, model, prompt_hash, verdict, rel,
                     confidence, rationale, cost_usd, cached_tokens, ?1, direction, pair_hash
                 FROM verdicts v
                 WHERE cid = ?2 AND backend = ?3 AND model = ?4
                     AND (prompt_hash = ?5 OR pair_hash = ?6)
                     AND verdict IS NOT ?7
                     AND EXISTS (SELECT 1 FROM verdicts newer
                         WHERE newer.cid = v.cid AND newer.verdict IS NOT ?7
                             AND (newer.created_at, newer.rowid) > (v.created_at, v.rowid))
                 ORDER BY v.created_at DESC, v.rowid DESC LIMIT 1",
                params![
                    now,
                    view.cid,
                    backend.as_str(),
                    model,
                    ctx.prompt_hash,
                    pair_h,
                    JUDGE_ERROR
                ],
            )?;
        } else {
            tx.execute(
                "INSERT OR REPLACE INTO verdicts (cid, backend, model, prompt_hash, verdict, rel,
                     confidence, rationale, cost_usd, cached_tokens, created_at, direction)
                 SELECT cid, backend, model, prompt_hash, verdict, rel,
                     confidence, rationale, cost_usd, cached_tokens, ?1, direction
                 FROM verdicts v
                 WHERE cid = ?2 AND backend = ?3 AND model = ?4 AND prompt_hash = ?5
                     AND EXISTS (SELECT 1 FROM verdicts newer
                         WHERE newer.cid = v.cid AND newer.verdict IS NOT ?6
                             AND (newer.created_at, newer.rowid) > (v.created_at, v.rowid))",
                params![
                    now,
                    view.cid,
                    backend.as_str(),
                    model,
                    ctx.prompt_hash,
                    JUDGE_ERROR
                ],
            )?;
        }
    }
    tx.commit()
}

/// Marks a failed batch's pairs, in one transaction, with the failure as their
/// rationale and the call's cost shared out as a verdict's is. A [`JudgeError`]
/// never quotes a note, so `reason` is safe to keep.
///
/// [`JudgeError`]: crate::JudgeError
pub(crate) fn store_error(
    g: &Graph,
    backend: JudgeId,
    model: &str,
    prompt_hash: &str,
    batch: &[CandidateView],
    reason: &str,
    cost_usd: Option<f64>,
) -> rusqlite::Result<()> {
    let tx = Transaction::new_unchecked(g.connection(), TransactionBehavior::Immediate)?;
    let now = now();
    let share = cost_usd.map(|total| total / batch.len() as f64);
    for view in batch {
        tx.execute(
            "INSERT OR REPLACE INTO verdicts (cid, backend, model, prompt_hash, verdict,
                 rationale, cost_usd, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                view.cid,
                backend.as_str(),
                model,
                prompt_hash,
                JUDGE_ERROR,
                reason,
                share,
                now
            ],
        )?;
    }
    tx.commit()
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NoteView;
    use kbx_core::{EXAMPLE_ONTOLOGY, Ontology};
    use serde_json::json;

    fn view(cid: &str, src: &str, dst: &str) -> CandidateView {
        let note = |class: &str| NoteView {
            id: format!("{class}-id"),
            class: class.to_string(),
            title: "t".to_string(),
            excerpt: "e".to_string(),
        };
        CandidateView {
            cid: cid.to_string(),
            src: note(src),
            dst: note(dst),
            why_proposed: Vec::new(),
        }
    }

    fn ctx() -> JudgeContext {
        JudgeContext::new(Ontology::parse(EXAMPLE_ONTOLOGY).unwrap(), EXAMPLE_ONTOLOGY)
    }

    fn item(cid: &str, verdict: &str, rel: &str, confidence: f64) -> Value {
        json!({"cid": cid, "rationale": "r", "verdict": verdict, "rel": rel, "confidence": confidence})
    }

    fn read(items: Vec<Value>, batch: &[CandidateView]) -> Result<Vec<Verdict>, String> {
        read_answer(
            json!({ "verdicts": items }),
            batch,
            &ctx(),
            Spend::default(),
        )
    }

    #[test]
    fn the_spend_is_shared_out_so_that_the_rows_sum_to_it() {
        let batch = [
            view("a", "Concept", "Concept"),
            view("b", "Concept", "Concept"),
            view("c", "Concept", "Concept"),
        ];
        let items = ["a", "b", "c"].map(|cid| item(cid, "reject", "none", 0.5));
        let spend = Spend {
            cost_usd: Some(0.03),
            cached_tokens: Some(100),
        };
        let answer = json!({ "verdicts": items });
        let verdicts = read_answer(answer, &batch, &ctx(), spend).unwrap();
        let cached: Vec<_> = verdicts.iter().map(|v| v.cached_tokens.unwrap()).collect();
        assert_eq!(cached, [34, 33, 33]);
        let cost: f64 = verdicts.iter().map(|v| v.cost_usd.unwrap()).sum();
        assert!((cost - 0.03).abs() < 1e-9);
    }

    #[test]
    fn a_backend_with_no_figures_stores_none_rather_than_zero() {
        let verdicts = read(
            vec![item("a", "reject", "none", 0.5)],
            &[view("a", "Concept", "Concept")],
        )
        .unwrap();
        assert_eq!(verdicts[0].cost_usd, None);
        assert_eq!(verdicts[0].cached_tokens, None);
    }

    #[test]
    fn confidence_is_clamped() {
        let batch = [view("a", "Concept", "Concept")];
        let verdicts = read(vec![item("a", "reject", "none", 7.0)], &batch).unwrap();
        assert_eq!(verdicts[0].confidence, 1.0);
    }

    #[test]
    fn a_relation_that_only_fits_reversed_is_still_accepted() {
        // `depends_on` runs from a Procedure, which here is the `dst`.
        let batch = [view("a", "Concept", "Procedure")];
        let verdicts = read(vec![item("a", "accept", "depends_on", 0.9)], &batch).unwrap();
        assert_eq!(verdicts[0].decision, Decision::Accept);
    }

    #[test]
    fn an_accepted_relation_that_fits_neither_way_goes_to_a_person() {
        let batch = [view("a", "Concept", "Concept")];
        let verdicts = read(vec![item("a", "accept", "supersedes", 0.9)], &batch).unwrap();
        assert_eq!(verdicts[0].decision, Decision::Unsure);
        assert_eq!(verdicts[0].rel, "supersedes");
    }

    #[test]
    fn accepting_no_relation_goes_to_a_person() {
        let batch = [view("a", "Concept", "Concept")];
        let verdicts = read(vec![item("a", "accept", "none", 0.9)], &batch).unwrap();
        assert_eq!(verdicts[0].decision, Decision::Unsure);
    }

    #[test]
    fn answers_that_dont_match_the_batch_are_refused_without_quoting_them() {
        let batch = [
            view("a", "Concept", "Concept"),
            view("b", "Concept", "Concept"),
        ];
        let good = |cid| item(cid, "reject", "none", 0.5);
        let bad = [
            vec![good("a")],
            vec![good("a"), good("a")],
            vec![good("a"), good("SECRET")],
            vec![good("a"), item("b", "reject", "SECRET", 0.5)],
            vec![good("a"), item("b", "SECRET", "none", 0.5)],
            vec![good("a"), json!({"cid": "b"})],
        ];
        for items in bad {
            let error = read(items, &batch).unwrap_err();
            assert!(!error.contains("SECRET"), "{error}");
        }
    }
}

//! The union, filters and budget of a run, and what it stores.

use std::path::Path;

use kbx_core::{
    DEFAULT_MENTION_WEIGHT, Exclusions, Graph, IndexOptions, Ontology, Queue, STRIKES, index_vault,
};
use kbx_gen::{
    Budget, Candidate, GenError, Generator, Hit, Query, Scope, Search, SearchError, cid,
    estimate_tokens, generators, store, suggest,
};
use rusqlite::params;
use serde_json::{Value, json};
use tempfile::TempDir;

const VAULT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/fixtures/vault");
const ONTOLOGY: &str = include_str!("../../../schema/ontology.example.yaml");

fn id(n: u32) -> String {
    format!("01KBX{n:021}")
}

struct Fake {
    name: &'static str,
    pairs: Vec<(u32, u32, f64)>,
}

impl Generator for Fake {
    fn name(&self) -> &'static str {
        self.name
    }

    fn run(&self, _: &Graph, _: &Scope<'_>) -> Result<Vec<Candidate>, GenError> {
        let candidate = |(src, dst, score): &(u32, u32, f64)| Candidate {
            src: id(*src),
            dst: id(*dst),
            score: *score,
            features: json!({}),
        };
        Ok(self.pairs.iter().map(candidate).collect())
    }
}

struct Failing;

impl Generator for Failing {
    fn name(&self) -> &'static str {
        "failing"
    }

    fn run(&self, _: &Graph, _: &Scope<'_>) -> Result<Vec<Candidate>, GenError> {
        Err(SearchError::Failed("qmd is gone".into()).into())
    }
}

struct Setup {
    graph: Graph,
    ontology: Ontology,
    _db: TempDir,
}

impl Setup {
    fn new() -> Setup {
        let db = TempDir::new().unwrap();
        let mut graph = Graph::open(&db.path().join("graph.sqlite")).unwrap();
        let vault = Path::new(VAULT).canonicalize().unwrap();
        index_vault(
            &mut graph,
            &vault,
            ONTOLOGY,
            &Exclusions::new(&vault, &[]).unwrap(),
            &Default::default(),
            &IndexOptions::default(),
        )
        .unwrap();
        Setup {
            graph,
            ontology: Ontology::parse(ONTOLOGY).unwrap(),
            _db: db,
        }
    }

    fn scope<'a>(&'a self, note: Option<&'a str>) -> Scope<'a> {
        Scope {
            vault: Path::new(VAULT),
            ontology: &self.ontology,
            note,
            mention_weight: DEFAULT_MENTION_WEIGHT,
        }
    }

    /// Records `strikes` rejections of the pair under one relation.
    fn strike(&self, src: u32, dst: u32, rel: &str, strikes: i64) {
        self.graph
            .connection()
            .execute(
                "INSERT INTO reviews (src, dst, rel, decision, strikes)
                 VALUES (?, ?, ?, 'reject', ?)",
                params![id(src), id(dst), rel, strikes],
            )
            .unwrap();
    }

    /// Rejects the pair often enough to suppress it.
    fn suppress(&self, src: u32, dst: u32) {
        self.strike(src, dst, "see_also", STRIKES);
    }
}

fn boxed(generators: Vec<Fake>) -> Vec<Box<dyn Generator>> {
    generators
        .into_iter()
        .map(|g| Box::new(g) as Box<dyn Generator>)
        .collect()
}

#[test]
fn cid_depends_only_on_the_pair() {
    assert_eq!(cid("a", "b"), cid("a", "b"));
    assert_eq!(
        cid("a", "b"),
        cid("b", "a"),
        "one pair, whichever way round"
    );
    assert_ne!(cid("a", "b"), cid("a", "c"));
    assert_ne!(cid("ab", "c"), cid("a", "bc"));
    // Pinned: changing it orphans every stored verdict.
    assert_eq!(
        cid("01KBX000000000000000000008", "01KBX000000000000000000009"),
        "f84a4c2a2f5aa9819ce9db0f9a027c2f"
    );
}

#[test]
fn union_merges_a_pair_found_both_ways_and_keeps_the_first_direction() {
    let setup = Setup::new();
    let generators = boxed(vec![
        Fake {
            name: "directed",
            pairs: vec![(9, 8, 3.0)],
        },
        Fake {
            name: "symmetric",
            pairs: vec![(8, 9, 1.0)],
        },
    ]);
    let run = suggest(
        &setup.graph,
        &generators,
        &setup.scope(None),
        Budget::default(),
    )
    .unwrap();

    assert_eq!(run.candidates.len(), 1);
    let candidate = &run.candidates[0];
    assert_eq!((&*candidate.src, &*candidate.dst), (&*id(9), &*id(8)));
    assert_eq!(candidate.generators, ["directed", "symmetric"]);
    assert_eq!(candidate.features["directed"]["score"], json!(3.0));
    assert_eq!(candidate.features["symmetric"]["score"], json!(1.0));
    // Two signals beat either alone: 1 - (1 - 3/4)(1 - 1/2).
    assert!((candidate.score - 0.875).abs() < 1e-9);
}

/// Proposes `…08` to `…09` and back, each with its own evidence.
struct Reciprocal {
    order: [(u32, u32); 2],
}

impl Generator for Reciprocal {
    fn name(&self) -> &'static str {
        "reciprocal"
    }

    fn run(&self, _: &Graph, _: &Scope<'_>) -> Result<Vec<Candidate>, GenError> {
        let candidate = |(src, dst): &(u32, u32)| Candidate {
            src: id(*src),
            dst: id(*dst),
            score: f64::from(*src),
            features: json!({ "src": id(*src) }),
        };
        Ok(self.order.iter().map(candidate).collect())
    }
}

#[test]
fn reciprocal_evidence_is_kept_and_stays_with_its_direction() {
    let setup = Setup::new();
    for order in [[(8, 9), (9, 8)], [(9, 8), (8, 9)]] {
        let first = order[0].0;
        let generators: Vec<Box<dyn Generator>> = vec![Box::new(Reciprocal { order })];
        let run = suggest(
            &setup.graph,
            &generators,
            &setup.scope(None),
            Budget::default(),
        )
        .unwrap();
        assert_eq!(run.candidates.len(), 1);
        let candidate = &run.candidates[0];
        assert_eq!(candidate.src, id(first));
        let evidence = &candidate.features["reciprocal"];
        assert_eq!(evidence["src"], json!(candidate.src));
        assert_eq!(evidence["reverse"]["src"], json!(candidate.dst));
    }
}

#[test]
fn a_direction_set_by_another_generator_leaves_evidence_saying_its_own() {
    let setup = Setup::new();
    let first = Fake {
        name: "first",
        pairs: vec![(8, 9, 1.0)],
    };
    let second = Reciprocal {
        order: [(9, 8), (9, 8)],
    };
    let generators: Vec<Box<dyn Generator>> = vec![Box::new(first), Box::new(second)];
    let run = suggest(
        &setup.graph,
        &generators,
        &setup.scope(None),
        Budget::default(),
    )
    .unwrap();
    assert_eq!(run.candidates[0].src, id(8));
    assert_eq!(
        run.candidates[0].features["reciprocal"]["src"],
        json!(id(9))
    );
}

#[test]
fn linked_and_suppressed_pairs_are_dropped_from_either_direction() {
    let setup = Setup::new();
    setup.suppress(13, 12);
    let generators = boxed(vec![Fake {
        name: "fake",
        // `…08` depends on `…06`, seen here from the far end.
        pairs: vec![(6, 8, 1.0), (12, 13, 1.0), (8, 9, 1.0)],
    }]);
    let run = suggest(
        &setup.graph,
        &generators,
        &setup.scope(None),
        Budget::default(),
    )
    .unwrap();

    let found: Vec<_> = run.candidates.iter().map(|c| c.src.clone()).collect();
    assert_eq!(found, [id(8)]);
    assert_eq!(run.dropped, 2);
}

#[test]
fn strikes_add_up_across_relations_and_directions_before_a_pair_is_dropped() {
    let setup = Setup::new();
    let generators = boxed(vec![Fake {
        name: "fake",
        pairs: vec![(12, 13, 1.0)],
    }]);
    let found = || {
        let scope = setup.scope(None);
        let run = suggest(&setup.graph, &generators, &scope, Budget::default());
        run.unwrap().candidates.len()
    };
    setup.strike(12, 13, "see_also", 1);
    setup.strike(13, 12, "part_of", 1);
    assert_eq!(found(), 1);
    setup.strike(12, 13, "none", 1);
    assert_eq!(found(), 0);
}

#[test]
fn store_records_the_content_hash_of_both_notes() {
    let setup = Setup::new();
    let generators = boxed(vec![Fake {
        name: "fake",
        pairs: vec![(8, 9, 1.0)],
    }]);
    let run = suggest(
        &setup.graph,
        &generators,
        &setup.scope(None),
        Budget::default(),
    )
    .unwrap();
    store(&setup.graph, &run).unwrap();
    let hashes: (String, String, String, String) = setup
        .graph
        .connection()
        .query_row(
            "SELECT c.src_hash, s.content_hash, c.dst_hash, d.content_hash FROM candidates c
             JOIN files s ON s.id = c.src JOIN files d ON d.id = c.dst",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(hashes.0, hashes.1);
    assert_eq!(hashes.2, hashes.3);
    assert_ne!(hashes.0, hashes.2);
}

#[test]
fn a_deferred_pair_is_kept() {
    let setup = Setup::new();
    setup
        .graph
        .connection()
        .execute(
            "INSERT INTO reviews (src, dst, rel, decision) VALUES (?, ?, 'see_also', 'defer')",
            params![id(8), id(9)],
        )
        .unwrap();
    let generators = boxed(vec![Fake {
        name: "fake",
        pairs: vec![(8, 9, 1.0)],
    }]);
    let run = suggest(
        &setup.graph,
        &generators,
        &setup.scope(None),
        Budget::default(),
    )
    .unwrap();
    assert_eq!(run.candidates.len(), 1);
}

#[test]
fn note_keeps_only_pairs_touching_it() {
    let setup = Setup::new();
    let generators = boxed(vec![Fake {
        name: "fake",
        pairs: vec![(8, 9, 1.0), (10, 8, 1.0), (12, 13, 1.0)],
    }]);
    let note = id(8);
    let run = suggest(
        &setup.graph,
        &generators,
        &setup.scope(Some(&note)),
        Budget::default(),
    )
    .unwrap();
    assert_eq!(run.candidates.len(), 2);
    assert!(
        run.candidates
            .iter()
            .all(|c| c.src == note || c.dst == note)
    );
}

#[test]
fn budget_keeps_the_best_and_counts_both_ends_of_a_pair() {
    let setup = Setup::new();
    let generators = boxed(vec![Fake {
        name: "fake",
        pairs: vec![(8, 9, 4.0), (9, 10, 3.0), (10, 11, 2.0), (12, 13, 1.0)],
    }]);
    let budget = Budget {
        per_note: 1,
        per_run: 10,
    };
    let run = suggest(&setup.graph, &generators, &setup.scope(None), budget).unwrap();
    let found: Vec<_> = run.candidates.iter().map(|c| c.src.clone()).collect();
    assert_eq!(found, [id(8), id(10), id(12)], "…09 already spent its one");
    assert_eq!(run.over_budget, 1);

    let budget = Budget {
        per_note: 40,
        per_run: 2,
    };
    let run = suggest(&setup.graph, &generators, &setup.scope(None), budget).unwrap();
    let found: Vec<_> = run.candidates.iter().map(|c| c.src.clone()).collect();
    assert_eq!(found, [id(8), id(9)]);
    assert_eq!(run.over_budget, 2);
}

/// `count` pairs among notes that don't exist, so nothing links them, from
/// `first` up, each scoring `score`.
fn spread(first: u32, count: u32, score: f64) -> Vec<(u32, u32, f64)> {
    (0..count)
        .map(|n| (first + 2 * n, first + 2 * n + 1, score))
        .collect()
}

/// `(name, found, kept)` for each generator that ran, in the order they ran.
fn shares(run: &kbx_gen::Run) -> Vec<(&str, usize, usize)> {
    run.generators
        .iter()
        .map(|g| (g.name.as_str(), g.found, g.kept))
        .collect()
}

#[test]
fn no_generator_takes_the_whole_budget_while_another_has_candidates() {
    let setup = Setup::new();
    let generators = boxed(vec![
        Fake {
            name: "loud",
            pairs: spread(1000, 10, 100.0),
        },
        Fake {
            name: "quiet",
            pairs: spread(2000, 5, 0.1),
        },
    ]);
    let budget = Budget {
        per_note: 40,
        per_run: 4,
    };
    let run = suggest(&setup.graph, &generators, &setup.scope(None), budget).unwrap();
    assert_eq!(run.candidates.len(), 4);
    assert_eq!(shares(&run), [("loud", 10, 2), ("quiet", 5, 2)]);
    assert_eq!(run.over_budget, 11);
    let scores: Vec<f64> = run.candidates.iter().map(|c| c.score).collect();
    assert!(scores.is_sorted_by(|a, b| a >= b), "best first: {scores:?}");
}

#[test]
fn a_share_one_generator_leaves_goes_to_the_others() {
    let setup = Setup::new();
    let generators = boxed(vec![
        Fake {
            name: "loud",
            pairs: spread(1000, 10, 100.0),
        },
        Fake {
            name: "quiet",
            pairs: spread(2000, 1, 0.1),
        },
        Fake {
            name: "silent",
            pairs: Vec::new(),
        },
    ]);
    let budget = Budget {
        per_note: 40,
        per_run: 6,
    };
    let run = suggest(&setup.graph, &generators, &setup.scope(None), budget).unwrap();
    assert_eq!(run.candidates.len(), 6, "the total stays at the budget");
    assert_eq!(
        shares(&run),
        [("loud", 10, 5), ("quiet", 1, 1), ("silent", 0, 0)]
    );
    assert_eq!(run.over_budget, 5);
}

#[test]
fn shares_split_the_remainder_in_the_order_generators_run() {
    let setup = Setup::new();
    let generators = boxed(vec![
        Fake {
            name: "first",
            pairs: spread(1000, 10, 0.1),
        },
        Fake {
            name: "second",
            pairs: spread(2000, 10, 100.0),
        },
    ]);
    let budget = Budget {
        per_note: 40,
        per_run: 3,
    };
    let runs: Vec<_> = (0..2)
        .map(|_| suggest(&setup.graph, &generators, &setup.scope(None), budget).unwrap())
        .collect();
    assert_eq!(shares(&runs[0]), [("first", 10, 2), ("second", 10, 1)]);
    assert!(runs[0].candidates[0].src >= id(2000), "the best pair leads");
    assert_eq!(runs[0].candidates, runs[1].candidates, "the same each time");
}

#[test]
fn a_pair_found_by_two_generators_counts_once_and_ranks_above_one() {
    let setup = Setup::new();
    let generators = boxed(vec![
        Fake {
            name: "a",
            pairs: vec![(1000, 1001, 1.0), (1002, 1003, 1.0)],
        },
        Fake {
            name: "b",
            pairs: vec![(1001, 1000, 1.0), (1004, 1005, 1.0)],
        },
    ]);
    let budget = Budget {
        per_note: 40,
        per_run: 3,
    };
    let run = suggest(&setup.graph, &generators, &setup.scope(None), budget).unwrap();
    assert_eq!(run.candidates.len(), 3, "the shared pair took one place");
    assert_eq!(run.candidates[0].src, id(1000));
    assert_eq!(run.candidates[0].generators, ["a", "b"]);
    assert!(run.candidates[0].score > run.candidates[1].score);
    assert_eq!(shares(&run), [("a", 2, 2), ("b", 2, 2)]);
    assert_eq!(run.over_budget, 0);
}

#[test]
fn generators_that_find_the_same_pairs_are_sure_of_one_share_between_them() {
    let setup = Setup::new();
    let generators = boxed(vec![
        Fake {
            name: "twin",
            pairs: spread(1000, 10, 0.1),
        },
        Fake {
            name: "other_twin",
            pairs: spread(1000, 10, 0.1),
        },
        Fake {
            name: "apart",
            pairs: spread(2000, 10, 100.0),
        },
    ]);
    let budget = Budget {
        per_note: 40,
        per_run: 9,
    };
    let run = suggest(&setup.graph, &generators, &setup.scope(None), budget).unwrap();
    assert_eq!(
        shares(&run),
        [("twin", 10, 3), ("other_twin", 10, 3), ("apart", 10, 6)]
    );
}

#[test]
fn a_failing_generator_is_reported_and_the_rest_still_run() {
    let setup = Setup::new();
    let fake = Fake {
        name: "fake",
        pairs: vec![(8, 9, 1.0)],
    };
    let generators: Vec<Box<dyn Generator>> = vec![Box::new(Failing), Box::new(fake)];
    let run = suggest(
        &setup.graph,
        &generators,
        &setup.scope(None),
        Budget::default(),
    )
    .unwrap();
    assert_eq!(run.candidates.len(), 1);
    assert_eq!(run.skipped.len(), 1);
    assert_eq!(run.skipped[0].0, "failing");
    assert!(run.skipped[0].1.to_string().contains("qmd is gone"));
}

fn rows(graph: &Graph) -> Vec<(String, String, String, Value, Value, i64)> {
    let connection = graph.connection();
    let mut statement = connection
        .prepare(
            "SELECT cid, src, dst, generators, features, created_at FROM candidates ORDER BY cid",
        )
        .unwrap();
    let rows = statement
        .query_map([], |row| {
            let generators: String = row.get(3)?;
            let features: String = row.get(4)?;
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                serde_json::from_str(&generators).unwrap(),
                serde_json::from_str(&features).unwrap(),
                row.get(5)?,
            ))
        })
        .unwrap();
    rows.map(Result::unwrap).collect()
}

#[test]
fn store_writes_provenance_and_a_rerun_keeps_cid_and_created_at() {
    let setup = Setup::new();
    let generators = boxed(vec![Fake {
        name: "fake",
        pairs: vec![(8, 9, 1.0)],
    }]);
    let run = suggest(
        &setup.graph,
        &generators,
        &setup.scope(None),
        Budget::default(),
    )
    .unwrap();
    store(&setup.graph, &run).unwrap();

    let first = rows(&setup.graph);
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].0, cid(&id(8), &id(9)));
    assert_eq!(first[0].3, json!(["fake"]));
    assert_eq!(first[0].4["fake"]["score"], json!(1.0));

    setup
        .graph
        .connection()
        .execute("UPDATE candidates SET created_at = 7", [])
        .unwrap();
    store(&setup.graph, &run).unwrap();
    let second = rows(&setup.graph);
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].0, first[0].0);
    assert_eq!(second[0].5, 7, "a pair keeps the time it was first found");
}

#[test]
fn store_prunes_stored_pairs_that_are_now_suppressed() {
    let setup = Setup::new();
    let generators = boxed(vec![Fake {
        name: "fake",
        pairs: vec![(8, 9, 1.0), (12, 13, 1.0)],
    }]);
    let run = suggest(
        &setup.graph,
        &generators,
        &setup.scope(None),
        Budget::default(),
    )
    .unwrap();
    store(&setup.graph, &run).unwrap();

    setup.suppress(9, 8);
    let run = suggest(
        &setup.graph,
        &generators,
        &setup.scope(None),
        Budget::default(),
    )
    .unwrap();
    store(&setup.graph, &run).unwrap();
    let left: Vec<_> = rows(&setup.graph).into_iter().map(|row| row.1).collect();
    assert_eq!(left, [id(12)]);
}

#[test]
fn store_refuses_a_pair_suppressed_since_the_run() {
    let setup = Setup::new();
    let generators = boxed(vec![Fake {
        name: "fake",
        pairs: vec![(8, 9, 1.0), (12, 13, 1.0)],
    }]);
    let run = suggest(
        &setup.graph,
        &generators,
        &setup.scope(None),
        Budget::default(),
    )
    .unwrap();
    setup.suppress(9, 8);
    store(&setup.graph, &run).unwrap();
    let left: Vec<_> = rows(&setup.graph).into_iter().map(|row| row.1).collect();
    assert_eq!(left, [id(12)]);
}

#[test]
fn store_refuses_a_pair_whose_note_has_gone_since_the_run() {
    let setup = Setup::new();
    let generators = boxed(vec![Fake {
        name: "fake",
        pairs: vec![(8, 9, 1.0), (12, 13, 1.0)],
    }]);
    let run = suggest(
        &setup.graph,
        &generators,
        &setup.scope(None),
        Budget::default(),
    )
    .unwrap();
    setup
        .graph
        .connection()
        .execute("DELETE FROM files WHERE id = ?", [id(9)])
        .unwrap();
    store(&setup.graph, &run).unwrap();
    let left: Vec<_> = rows(&setup.graph).into_iter().map(|row| row.1).collect();
    assert_eq!(left, [id(12)]);
}

#[test]
fn tokens_are_estimated_from_excerpts_capped_at_600_each() {
    let setup = Setup::new();
    let generators = boxed(vec![Fake {
        name: "fake",
        pairs: vec![(8, 9, 1.0)],
    }]);
    let run = suggest(
        &setup.graph,
        &generators,
        &setup.scope(None),
        Budget::default(),
    )
    .unwrap();
    let tokens = estimate_tokens(&setup.graph, &run.candidates).unwrap();
    assert_eq!(tokens.len(), 1);
    assert!(tokens[0] > 0 && tokens[0] < 2 * 600 + 100, "{}", tokens[0]);
}

#[test]
fn generators_selects_by_name_and_refuses_unknown_names() {
    let names = |list: Vec<Box<dyn Generator>>| -> Vec<&'static str> {
        list.iter().map(|g| g.name()).collect()
    };
    struct NoHits;
    impl Search for NoHits {
        fn search(&self, _: &Query<'_>, _: usize) -> Result<Vec<Hit>, SearchError> {
            Ok(Vec::new())
        }
    }
    let every = names(generators(None, Some(Box::new(NoHits))).unwrap());
    assert_eq!(
        every,
        [
            "schema_gap",
            "alias_cooccur",
            "common_neighbors",
            "adamic_adar",
            "two_hop_bridge",
            "contradiction_pair",
            "qmd_knn",
            "type_pair_prior"
        ]
    );
    assert!(!names(generators(None, None).unwrap()).contains(&"qmd_knn"));
    let some = vec!["adamic_adar".to_string(), "schema_gap".to_string()];
    assert_eq!(
        names(generators(Some(&some), None).unwrap()),
        ["schema_gap", "adamic_adar"],
        "directed generators stay first, whatever the order asked for"
    );
    let error = generators(Some(&["nope".to_string()]), None).err().unwrap();
    assert!(error.to_string().contains("nope"), "{error}");
}

/// Stores a candidate the way 0.1.4 did: `alias_cooccur`'s `score` was the
/// mention count, its evidence had no `mentions`, and the union put four
/// mentions at 0.8. `others` adds evidence from other generators.
fn store_old(setup: &Setup, src: u32, dst: u32, others: &[&str]) {
    let mut features = json!({
        "alias_cooccur": { "score": 4.0, "src": id(src), "terms": ["old term"] },
    });
    for name in others {
        features[*name] = json!({ "score": 0.1 });
    }
    let mut generators: Vec<&str> = others.to_vec();
    generators.push("alias_cooccur");
    generators.sort();
    setup
        .graph
        .connection()
        .execute(
            "INSERT INTO candidates (cid, src, dst, generators, features, score, created_at)
             VALUES (?, ?, ?, ?, ?, 0.8, 1)",
            params![
                cid(&id(src), &id(dst)),
                id(src),
                id(dst),
                json!(generators).to_string(),
                features.to_string()
            ],
        )
        .unwrap();
}

/// Runs `names`, or every generator but `qmd_knn`, as `kbx suggest` would,
/// limited to `note`, and stores what it keeps.
fn suggest_and_store(setup: &Setup, names: Option<&[&str]>, note: Option<&str>) {
    let names: Option<Vec<String>> = names.map(|n| n.iter().map(|s| s.to_string()).collect());
    let chosen = generators(names.as_deref(), None).unwrap();
    let run = suggest(&setup.graph, &chosen, &setup.scope(note), Budget::default()).unwrap();
    store(&setup.graph, &run).unwrap();
}

/// The pending queue, as `kbx review` loads it: each cid and its features.
fn pending(setup: &Setup) -> Vec<(String, Value)> {
    let queue = Queue::load(&setup.graph, &setup.ontology).unwrap();
    let features: Vec<_> = rows(&setup.graph)
        .into_iter()
        .map(|row| (row.0, row.4))
        .collect();
    let of = |cid: &str| features.iter().find(|row| row.0 == cid).unwrap().1.clone();
    queue
        .items()
        .iter()
        .map(|item| (item.cid.clone(), of(&item.cid)))
        .collect()
}

/// `alias_cooccur` evidence on the 0.1.4 scale: a score with no `mentions`.
fn old_scale(features: &Value) -> bool {
    features
        .get("alias_cooccur")
        .is_some_and(|alias| alias.get("mentions").is_none())
}

#[test]
fn a_run_takes_out_old_scale_alias_cooccur_pairs_it_did_not_keep() {
    let setup = Setup::new();
    store_old(&setup, 8, 13, &[]);
    store_old(&setup, 9, 12, &["common_neighbors"]);
    assert_eq!(
        pending(&setup).iter().filter(|(_, f)| old_scale(f)).count(),
        2
    );

    suggest_and_store(&setup, None, None);

    let pending = pending(&setup);
    let old: Vec<_> = pending.iter().filter(|(_, f)| old_scale(f)).collect();
    assert!(old.is_empty(), "old-scale pairs still pending: {old:?}");
    let alias = cid(&id(11), &id(6));
    let (_, found) = pending.iter().find(|(cid, _)| *cid == alias).unwrap();
    assert!(found["alias_cooccur"]["mentions"].is_number(), "{found}");
}

#[test]
fn a_run_leaves_old_scale_pairs_that_were_judged_reviewed_or_accepted() {
    let setup = Setup::new();
    // Pairs no generator finds in the fixture, so the run has no fresh
    // evidence to write over them.
    for (src, dst) in [(8, 13), (9, 12), (8, 15), (9, 16)] {
        store_old(&setup, src, dst, &[]);
    }
    let connection = setup.graph.connection();
    connection
        .execute(
            "INSERT INTO verdicts (cid, backend, model, prompt_hash, verdict, rel)
             VALUES (?, 'claude-cli', 'm', 'h', 'accept', 'see_also')",
            [cid(&id(8), &id(13))],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO reviews (src, dst, rel, decision) VALUES (?, ?, 'see_also', 'defer')",
            [id(12), id(9)],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO accepted (cid, src, dst, rel) VALUES (?, ?, ?, 'see_also')",
            params![cid(&id(8), &id(15)), id(8), id(15)],
        )
        .unwrap();
    let count = |table: &str| -> i64 {
        let sql = format!("SELECT COUNT(*) FROM {table}");
        connection.query_row(&sql, [], |row| row.get(0)).unwrap()
    };
    let before = rows(&setup.graph);

    suggest_and_store(&setup, None, None);

    let kept: Vec<_> = rows(&setup.graph)
        .into_iter()
        .filter(|row| old_scale(&row.4))
        .collect();
    assert_eq!(
        kept,
        before[..]
            .iter()
            .filter(|row| row.2 != id(16))
            .cloned()
            .collect::<Vec<_>>(),
        "judged, reviewed and accepted pairs stay as they were; the plain one goes"
    );
    assert_eq!(count("verdicts"), 1);
    assert_eq!(count("reviews"), 1);
    assert_eq!(count("accepted"), 1);
}

#[test]
fn a_narrowed_run_takes_out_only_old_scale_pairs_it_covered() {
    let setup = Setup::new();
    store_old(&setup, 8, 13, &[]);
    store_old(&setup, 9, 12, &[]);
    let old = |setup: &Setup| -> Vec<String> {
        let rows = rows(&setup.graph)
            .into_iter()
            .filter(|row| old_scale(&row.4));
        rows.map(|row| row.1).collect()
    };

    suggest_and_store(&setup, Some(&["common_neighbors", "adamic_adar"]), None);
    assert_eq!(old(&setup), [id(8), id(9)], "alias_cooccur didn't run");

    suggest_and_store(&setup, Some(&["alias_cooccur"]), Some(&id(13)));
    assert_eq!(old(&setup), [id(9)], "--note covers only pairs at its note");

    suggest_and_store(&setup, Some(&["alias_cooccur"]), None);
    assert!(old(&setup).is_empty());
}

/// Every row of `table`, each column as `rusqlite` reads it, in rowid order.
fn table(graph: &Graph, table: &str) -> Vec<String> {
    let connection = graph.connection();
    let sql = format!("SELECT * FROM {table} ORDER BY rowid");
    let mut statement = connection.prepare(&sql).unwrap();
    let columns = statement.column_count();
    let rows = statement
        .query_map([], |row| {
            let values = (0..columns).map(|i| format!("{:?}", row.get_ref(i).unwrap()));
            Ok(values.collect::<Vec<_>>().join("|"))
        })
        .unwrap();
    rows.map(Result::unwrap).collect()
}

#[test]
fn a_run_ranks_judged_old_scale_pairs_below_every_new_scale_pair() {
    let setup = Setup::new();
    // As a judged 0.1.4 queue: the judge rejected most old alias pairs and
    // accepted some, one was deferred, one accepted and held in `.kbx/`. No
    // generator finds these pairs in the fixture.
    store_old(&setup, 8, 13, &[]);
    store_old(&setup, 9, 12, &["common_neighbors"]);
    store_old(&setup, 8, 15, &[]);
    store_old(&setup, 9, 16, &[]);
    let connection = setup.graph.connection();
    for (src, dst, verdict) in [(8, 13, "reject"), (9, 12, "accept")] {
        connection
            .execute(
                "INSERT INTO verdicts (cid, backend, model, prompt_hash, verdict, rel)
                 VALUES (?, 'claude-cli', 'm', 'h', ?, 'see_also')",
                params![cid(&id(src), &id(dst)), verdict],
            )
            .unwrap();
    }
    connection
        .execute(
            "INSERT INTO reviews (src, dst, rel, decision) VALUES (?, ?, 'see_also', 'defer')",
            [id(16), id(9)],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO accepted (cid, src, dst, rel) VALUES (?, ?, ?, 'see_also')",
            params![cid(&id(8), &id(15)), id(8), id(15)],
        )
        .unwrap();
    let decisions =
        |setup: &Setup| ["verdicts", "reviews", "accepted"].map(|name| table(&setup.graph, name));
    let before = decisions(&setup);

    suggest_and_store(&setup, None, None);

    let queue = Queue::load(&setup.graph, &setup.ontology).unwrap();
    let pending = pending(&setup);
    let old = |cid: &str| old_scale(&pending.iter().find(|row| row.0 == cid).unwrap().1);
    let (olds, news): (Vec<_>, Vec<_>) = queue.items().iter().partition(|item| old(&item.cid));
    assert_eq!(olds.len(), 4, "every judged, reviewed or held pair stays");
    assert!(!news.is_empty());
    let lowest_new = news.iter().map(|item| item.score).fold(f64::MAX, f64::min);
    for item in &olds {
        assert!(
            item.score < lowest_new,
            "{} at {} outranks a new-scale pair at {lowest_new}",
            item.cid,
            item.score
        );
    }
    let first_old = queue
        .items()
        .iter()
        .position(|item| old(&item.cid))
        .unwrap();
    assert_eq!(first_old, news.len(), "old-scale pairs come after the rest");
    assert_eq!(
        decisions(&setup),
        before,
        "no verdict, review or acceptance lost"
    );
}

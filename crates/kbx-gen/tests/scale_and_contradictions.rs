//! Unit/integration tests for builtin kNN scaling + rotating cursor,
//! time-bounded incremental embedding (`sync_with_deadline`), and the
//! `contradiction_pair` generator.

use std::collections::HashSet;
use std::fs;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use kbx_core::{
    EXAMPLE_ONTOLOGY, Exclusions, Graph, IndexOptions, Ontology, TypeDefaults, index_vault,
};
use kbx_gen::{
    BUILTIN_MAX_SEARCHES, Budget, ContradictionPair, EmbedError, Embedder, Generator, Hit,
    KNN_CURSOR_META, MAX_SEARCHES, QmdKnn, Query, Scope, Search, SearchError, SearchIndex,
};
use tempfile::TempDir;

struct RecordingSearch {
    asked: Arc<Mutex<Vec<String>>>,
    hits: Vec<Hit>,
}

impl Search for RecordingSearch {
    fn search(&self, query: &Query<'_>, _limit: usize) -> Result<Vec<Hit>, SearchError> {
        if let Query::Note { note, .. } = query {
            self.asked.lock().unwrap().push(note.to_string());
        }
        Ok(self.hits.clone())
    }
}

fn make_vault(notes: &[(&str, &str)]) -> (TempDir, Graph, Ontology) {
    let dir = TempDir::new().unwrap();
    for (rel, body) in notes {
        let full = dir.path().join(rel);
        if let Some(p) = full.parent() {
            fs::create_dir_all(p).unwrap();
        }
        fs::write(&full, body).unwrap();
    }
    let mut graph = Graph::open(&dir.path().join("graph.sqlite")).unwrap();
    let exclusions = Exclusions::new(dir.path(), &[]).unwrap();
    let defaults = TypeDefaults::default();
    index_vault(
        &mut graph,
        dir.path(),
        EXAMPLE_ONTOLOGY,
        &exclusions,
        &defaults,
        &IndexOptions::default(),
    )
    .unwrap();
    let ontology = Ontology::parse(EXAMPLE_ONTOLOGY).unwrap();
    (dir, graph, ontology)
}

#[test]
fn builtin_knn_searches_beyond_100_and_rotates_across_consecutive_runs() {
    let mut files = Vec::new();
    for i in 0..140 {
        files.push((
            format!("notes/n-{i:03}.md"),
            format!(
                "---\nid: n-{i:03}\ntype: Concept\ntitle: Note {i}\n---\nBody about topic {i}.\n"
            ),
        ));
    }
    let refs: Vec<(&str, &str)> = files
        .iter()
        .map(|(p, b)| (p.as_str(), b.as_str()))
        .collect();
    let (dir, graph, ontology) = make_vault(&refs);
    let scope = Scope {
        vault: dir.path(),
        ontology: &ontology,
        note: None,
        mention_weight: 0.25,
    };

    // QMD default keeps its bounded 100-search cap and does not rotate.
    let qmd_asked = Arc::new(Mutex::new(Vec::new()));
    let qmd_knn = QmdKnn::new(Box::new(RecordingSearch {
        asked: Arc::clone(&qmd_asked),
        hits: Vec::new(),
    }));
    qmd_knn
        .run_within(&graph, &scope, Budget::default())
        .unwrap();
    assert_eq!(qmd_asked.lock().unwrap().len(), MAX_SEARCHES);

    // Builtin limit searches all 140 notes (> 100) in one run.
    let builtin_asked = Arc::new(Mutex::new(Vec::new()));
    let builtin_knn = QmdKnn::new(Box::new(RecordingSearch {
        asked: Arc::clone(&builtin_asked),
        hits: Vec::new(),
    }))
    .with_limit(BUILTIN_MAX_SEARCHES, true);
    builtin_knn
        .run_within(&graph, &scope, Budget::default())
        .unwrap();
    assert_eq!(builtin_asked.lock().unwrap().len(), 140);

    // Rotating cursor with a 50-note slice sweeps every note across 3 consecutive runs!
    let mut seen: HashSet<String> = HashSet::new();
    for run_idx in 0..3 {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let knn = QmdKnn::new(Box::new(RecordingSearch {
            asked: Arc::clone(&asked),
            hits: Vec::new(),
        }))
        .with_limit(50, true);
        knn.run_within(&graph, &scope, Budget::default()).unwrap();
        let batch = asked.lock().unwrap().clone();
        assert_eq!(batch.len(), 50, "run {run_idx} searched 50 notes");
        if run_idx < 2 {
            // Runs 0 and 1 are disjoint 50-note slices!
            for id in &batch {
                assert!(
                    seen.insert(id.clone()),
                    "note {id} should not be rescanned before full rotation"
                );
            }
        } else {
            for id in batch {
                seen.insert(id);
            }
        }
    }
    assert_eq!(
        seen.len(),
        140,
        "3 rotated runs of 50 must cover all 140 notes"
    );
    let cursor: String = graph
        .connection()
        .query_row("SELECT v FROM meta WHERE k = ?", [KNN_CURSOR_META], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(cursor, "10"); // (50 + 50 + 50) % 140 == 10
}

struct SlowFakeEmbedder {
    sleep_past: Arc<Mutex<Option<Instant>>>,
    batches: Arc<Mutex<usize>>,
}

impl Embedder for SlowFakeEmbedder {
    fn id(&self) -> &str {
        "fake-embed-v1"
    }

    fn embed(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, EmbedError> {
        *self.batches.lock().unwrap() += 1;
        if let Some(deadline) = *self.sleep_past.lock().unwrap() {
            let wait =
                deadline.saturating_duration_since(Instant::now()) + Duration::from_millis(25);
            thread::sleep(wait);
        }
        Ok(texts.iter().map(|_| vec![1.0, 0.0, 0.0, 0.0]).collect())
    }

    fn embed_query(&self, _: &str) -> Result<Vec<f32>, EmbedError> {
        Ok(vec![1.0, 0.0, 0.0, 0.0])
    }
}

#[test]
fn sync_with_deadline_commits_completed_batches_and_resumes_cleanly() {
    // 150 distinct notes = 150 sections = 2 full 64-section batches + 22 remainder.
    let mut files = Vec::new();
    for i in 0..150 {
        files.push((
            format!("notes/s-{i:03}.md"),
            format!("---\nid: s-{i:03}\ntype: Concept\ntitle: Sec {i}\n---\nUnique content number {i} for embedding.\n"),
        ));
    }
    let refs: Vec<(&str, &str)> = files
        .iter()
        .map(|(p, b)| (p.as_str(), b.as_str()))
        .collect();
    let (dir, graph, _ontology) = make_vault(&refs);
    let idx_path = dir.path().join("search-index.sqlite");
    let index = SearchIndex::open(&idx_path).unwrap();
    // Sync FTS5 texts first (matching `kbx` CLI flow) so file I/O does not eat
    // into the embedding deadline under CI load.
    index
        .sync(&graph, dir.path(), None, &mut |_, _| {})
        .unwrap();

    let batches = Arc::new(Mutex::new(0usize));
    let sleep_past = Arc::new(Mutex::new(None));
    let embedder = SlowFakeEmbedder {
        sleep_past: Arc::clone(&sleep_past),
        batches: Arc::clone(&batches),
    };

    // Run 1: generous pre-embed window (800ms) so slow CI SQLite I/O never
    // expires before batch 1 starts, while the fake embedder sleeps just past
    // the deadline -> commits batch 1 (64 sections), stops before batch 2!
    let deadline1 = Instant::now() + Duration::from_millis(800);
    *sleep_past.lock().unwrap() = Some(deadline1);
    let r1 = index
        .sync_with_deadline(
            &graph,
            dir.path(),
            Some(&embedder),
            Some(deadline1),
            &mut |_, _| {},
        )
        .unwrap();
    assert_eq!(r1.embedded, 64);
    assert_eq!(r1.unembedded, 86);
    assert_eq!(*batches.lock().unwrap(), 1);
    assert_eq!(index.vectors("fake-embed-v1").unwrap(), (64, 150));

    // Run 2: reopen from disk to confirm durable commit, then embed batch 2!
    drop(index);
    let index2 = SearchIndex::open(&idx_path).unwrap();
    assert_eq!(index2.vectors("fake-embed-v1").unwrap(), (64, 150));
    let deadline2 = Instant::now() + Duration::from_millis(800);
    *sleep_past.lock().unwrap() = Some(deadline2);
    let r2 = index2
        .sync_with_deadline(
            &graph,
            dir.path(),
            Some(&embedder),
            Some(deadline2),
            &mut |_, _| {},
        )
        .unwrap();
    assert_eq!(r2.embedded, 64);
    assert_eq!(r2.unembedded, 22);
    assert_eq!(*batches.lock().unwrap(), 2);

    // Run 3: finish remaining 22 sections with no deadline.
    *sleep_past.lock().unwrap() = None;
    let r3 = index2
        .sync_with_deadline(&graph, dir.path(), Some(&embedder), None, &mut |_, _| {})
        .unwrap();
    assert_eq!(r3.embedded, 22);
    assert_eq!(r3.unembedded, 0);
    assert_eq!(index2.vectors("fake-embed-v1").unwrap(), (150, 150));
}

#[test]
fn contradiction_pair_proposes_same_class_high_similarity_notes_sharing_mentions() {
    let notes = [
        (
            "entities/postgres.md",
            "---\nid: entity-postgres\ntype: Entity\ntitle: Postgres Cluster\n---\nPrimary OLTP database.\n",
        ),
        (
            "decisions/dec-old.md",
            "---\nid: dec-old\ntype: Decision\ntitle: Postgres Connection Pooling Policy\n---\nWe configure [[entity-postgres]] connection pooling in session mode with max 200 clients.\n",
        ),
        (
            "decisions/dec-new.md",
            "---\nid: dec-new\ntype: Decision\ntitle: Postgres Connection Pooling Switch\n---\nWe switch [[entity-postgres]] connection pooling to transaction mode with max 500 clients.\n",
        ),
        (
            "decisions/dec-unrelated.md",
            "---\nid: dec-unrelated\ntype: Decision\ntitle: Office Snack Budget\n---\nBuy sparkling water and espresso beans for the break room.\n",
        ),
        (
            "concepts/con-pg.md",
            "---\nid: con-pg\ntype: Concept\ntitle: Postgres Connection Pooling\n---\nExplains [[entity-postgres]] connection pooling modes.\n",
        ),
        (
            "decisions/dec-linked-a.md",
            "---\nid: dec-linked-a\ntype: Decision\ntitle: Postgres Backup Retention\nsupersedes: [\"[[dec-linked-b]]\"]\n---\nRetain [[entity-postgres]] backups for 30 days.\n",
        ),
        (
            "decisions/dec-linked-b.md",
            "---\nid: dec-linked-b\ntype: Decision\ntitle: Postgres Backup Retention Legacy\n---\nRetain [[entity-postgres]] backups for 7 days.\n",
        ),
    ];
    let (dir, graph, ontology) = make_vault(&notes);
    let scope = Scope {
        vault: dir.path(),
        ontology: &ontology,
        note: None,
        mention_weight: 0.25,
    };

    // Deterministic mode (no search backend).
    let generator = ContradictionPair::new();
    let found = generator.run(&graph, &scope).unwrap();
    let pair = found
        .iter()
        .find(|c| c.src == "dec-new" && c.dst == "dec-old")
        .expect("dec-new and dec-old must be proposed");
    assert_eq!(pair.features["same_class"], "Decision");
    assert_eq!(
        pair.features["shared_mentions"],
        serde_json::json!(["entity-postgres"])
    );
    assert!(
        !found
            .iter()
            .any(|c| c.src == "dec-unrelated" || c.dst == "dec-unrelated"),
        "unrelated decision must not be proposed: {found:?}"
    );
    assert!(
        !found.iter().any(|c| c.src == "con-pg" || c.dst == "con-pg"),
        "cross-class Concept/Decision must not be proposed: {found:?}"
    );
    assert!(
        !found
            .iter()
            .any(|c| (c.src == "dec-linked-a" && c.dst == "dec-linked-b")
                || (c.src == "dec-linked-b" && c.dst == "dec-linked-a")),
        "already-linked pair must not be proposed: {found:?}"
    );

    // Search-assisted mode boosts similarity cleanly.
    struct FixedSim;
    impl Search for FixedSim {
        fn search(&self, query: &Query<'_>, _limit: usize) -> Result<Vec<Hit>, SearchError> {
            let Query::Note { note, .. } = query else {
                return Ok(Vec::new());
            };
            if *note == "dec-new" {
                return Ok(vec![Hit {
                    note: "dec-old".to_string(),
                    section: "dec-old#0".to_string(),
                    score: 0.91,
                }]);
            }
            Ok(Vec::new())
        }
    }
    let with_search = ContradictionPair::with_search(Rc::new(FixedSim), 50);
    let found_vec = with_search.run(&graph, &scope).unwrap();
    let vec_pair = found_vec
        .iter()
        .find(|c| c.src == "dec-new" && c.dst == "dec-old")
        .unwrap();
    assert!(vec_pair.score >= pair.score);
    assert_eq!(vec_pair.features["similarity"], 0.91);
}

#[test]
fn mega_hubs_do_not_explode_structural_generators_or_schema_gap() {
    use kbx_gen::{AdamicAdar, CommonNeighbors, MAX_SHARED_HUB_DEGREE, SchemaGap, TwoHopBridge};

    // 260 notes all pointing via typed `part_of` to one mega-hub (> MAX_SHARED_HUB_DEGREE = 200).
    let mut files = vec![(
        "entities/mega.md".to_string(),
        "---\nid: entity-mega\ntype: Entity\ntitle: Mega Company\n---\nMega hub.\n".to_string(),
    )];
    for i in 0..(MAX_SHARED_HUB_DEGREE + 60) {
        files.push((
            format!("items/i-{i:03}.md"),
            format!(
                "---\nid: item-{i:03}\ntype: Procedure\ntitle: Item {i}\npart_of: [\"[[entity-mega]]\"]\n---\nItem {i}.\n"
            ),
        ));
    }
    let refs: Vec<(&str, &str)> = files
        .iter()
        .map(|(p, b)| (p.as_str(), b.as_str()))
        .collect();
    let (dir, graph, ontology) = make_vault(&refs);
    let scope = Scope {
        vault: dir.path(),
        ontology: &ontology,
        note: None,
        mention_weight: 0.25,
    };

    // Structural generators skip the mega-hub instead of allocating O(d^2) pairs.
    assert!(CommonNeighbors.run(&graph, &scope).unwrap().is_empty());
    assert!(AdamicAdar.run(&graph, &scope).unwrap().is_empty());
    assert!(TwoHopBridge.run(&graph, &scope).unwrap().is_empty());

    // Focused `--note` query still works in O(d) even through a mega-hub!
    let focused = Scope {
        note: Some("item-000"),
        ..scope
    };
    let focused_pairs = CommonNeighbors.run(&graph, &focused).unwrap();
    assert_eq!(focused_pairs.len(), MAX_SHARED_HUB_DEGREE + 59);

    // SchemaGap stays bounded by budget instead of producing N^2 pairs across the whole scope.
    let budget = Budget {
        per_note: 5,
        per_run: 50,
    };
    let gaps = SchemaGap.run_within(&graph, &scope, budget).unwrap();
    assert!(
        gaps.len() <= budget.per_run * 2,
        "expected bounded schema_gap pairs, got {}",
        gaps.len()
    );
}

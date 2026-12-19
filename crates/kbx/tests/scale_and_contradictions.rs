//! CLI integration tests for builtin kNN cursor rotation (`--knn-limit`),
//! `--embed-minutes`, and `contradiction_pair`.

mod common;

use common::{FakePath, Fixture};
use kbx_gen::KNN_CURSOR_META;
use rusqlite::Connection;
use serde_json::Value;

#[test]
fn cli_builtin_knn_rotates_cursor_and_accepts_embed_minutes() {
    let vault = Fixture::bare(FakePath::empty());
    for i in 0..120 {
        vault.write(
            &format!("notes/n-{i:03}.md"),
            &format!(
                "---\nid: n-{i:03}\ntype: Concept\ntitle: Topic {i}\n---\nShared distributed consensus discussion item {i}.\n"
            ),
        );
    }
    vault.ok(&["init"]);
    vault.ok(&["index"]);

    // Run 1 with `--knn-limit 40` advances cursor to 40.
    let out1 = vault.ok(&[
        "suggest",
        "--generators",
        "qmd_knn",
        "--judge",
        "none",
        "--embed",
        "skip",
        "--knn-limit",
        "40",
    ]);
    assert!(out1.contains("qmd_knn"), "{out1}");
    let db = Connection::open(vault.root().join(".kbx/graph.sqlite")).unwrap();
    let c1: String = db
        .query_row("SELECT v FROM meta WHERE k = ?", [KNN_CURSOR_META], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(c1, "40");
    drop(db);

    // Run 2 advances cursor from 40 -> 80 (rotating to the next slice!).
    vault.ok(&[
        "suggest",
        "--generators",
        "qmd_knn",
        "--judge",
        "none",
        "--embed",
        "skip",
        "--knn-limit",
        "40",
    ]);
    let db = Connection::open(vault.root().join(".kbx/graph.sqlite")).unwrap();
    let c2: String = db
        .query_row("SELECT v FROM meta WHERE k = ?", [KNN_CURSOR_META], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(c2, "80");
    drop(db);

    // `--embed-minutes` flag is accepted and proceeds cleanly to candidate generation
    // even when the model is absent (keywords-only fallback with no crash).
    let out_cap = vault.kbx_with(
        &[
            "suggest",
            "--generators",
            "qmd_knn",
            "--judge",
            "none",
            "--embed-minutes",
            "0.05",
            "--knn-limit",
            "10",
        ],
        &[("KBX_MODEL_URL", "http://127.0.0.1:1/missing")],
    );
    assert!(
        out_cap.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_cap.stderr)
    );
}

#[test]
fn cli_contradiction_pair_surfaces_candidates_and_review_provenance() {
    let vault = Fixture::bare(FakePath::empty());
    vault.write(
        "entities/redis.md",
        "---\nid: entity-redis\ntype: Entity\ntitle: Redis Cache\n---\nIn-memory cache cluster.\n",
    );
    vault.write(
        "decisions/d1.md",
        "---\nid: dec-cache-v1\ntype: Decision\ntitle: Redis Eviction Policy v1\n---\nConfigure [[entity-redis]] eviction policy as allkeys-lru with 4GB memory limit.\n",
    );
    vault.write(
        "decisions/d2.md",
        "---\nid: dec-cache-v2\ntype: Decision\ntitle: Redis Eviction Policy v2\n---\nConfigure [[entity-redis]] eviction policy as volatile-lfu with 8GB memory limit.\n",
    );
    vault.ok(&["init"]);
    vault.ok(&["index"]);

    let out = vault.ok(&[
        "suggest",
        "--generators",
        "contradiction_pair",
        "--judge",
        "none",
        "--embed",
        "skip",
    ]);
    assert!(out.contains("contradiction_pair"), "{out}");

    let queue_json = vault.ok(&["review", "--json"]);
    let items: Vec<Value> = serde_json::from_str(&queue_json).unwrap();
    assert_eq!(items.len(), 1, "{queue_json}");
    assert_eq!(items[0]["src"], "dec-cache-v1");
    assert_eq!(items[0]["dst"], "dec-cache-v2");
    assert_eq!(
        items[0]["generators"],
        serde_json::json!(["contradiction_pair"])
    );
}

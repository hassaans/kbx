//! End-to-end integration tests for Wave 2:
//! - Native multi-cluster isolation in 1 root folder (`[clusters]`, `--cluster`, `--state-dir`)
//! - `.syncignore`, `repos/`, and `worktrees/` exclusions
//! - Real `kbx search` (JSON, title/path/heading boost, phrases, filters, fresh sync on `kbx index`)
//! - `kbx graph --json` (read-only)
//! - Mergeable shared team state (`--shared-dir` / `<cluster>/.tm/kb/`) with reviewer attribution
//! - Resident `kbx serve` NDJSON helper (warm queries without reloading, dynamic register/unregister+purge)

mod common;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use common::{CLOSED_PORT, FakePath, Fixture, stderr, stdout};
use rusqlite::Connection;
use serde_json::{Value, json};
use tempfile::TempDir;

const EXAMPLE_ONTOLOGY: &str = include_str!("../../../schema/ontology.example.yaml");
const TINY_MODEL: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/fixtures/tiny-model"
);

fn write(root: &Path, rel: &str, body: &str) {
    let full = root.join(rel);
    fs::create_dir_all(full.parent().unwrap()).unwrap();
    fs::write(full, body).unwrap();
}

fn run_kbx(cwd: &Path, args: &[&str], env: &[(&str, &str)]) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kbx"));
    cmd.current_dir(cwd).args(args);
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.output().unwrap()
}

#[test]
fn multi_cluster_root_isolates_ids_search_relations_and_state_dir() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("workspace");
    let state_dir = tmp.path().join("device-state");
    fs::create_dir_all(&root).unwrap();

    // Multi-cluster root config discovering personal/ and organizations/*.
    write(
        &root,
        ".kbx/kbx.toml",
        r#"vault = "."
search = "builtin"

[clusters]
discover = ["personal", "organizations/*"]
"#,
    );

    // Distinct ontologies per cluster (org-a has Runbook, org-b has Contract).
    let ont_a = EXAMPLE_ONTOLOGY.replacen(
        "classes:\n",
        "classes:\n  Runbook:\n    description: Org A operational runbook\n",
        1,
    );
    let ont_b = EXAMPLE_ONTOLOGY.replacen(
        "classes:\n",
        "classes:\n  Contract:\n    description: Org B legal contract\n",
        1,
    );
    write(&root, "personal/.tm/kb/ontology.yaml", EXAMPLE_ONTOLOGY);
    write(&root, "organizations/org-a/.tm/kb/ontology.yaml", &ont_a);
    write(&root, "organizations/org-b/.tm/kb/ontology.yaml", &ont_b);

    // Plant notes with the EXACT SAME frontmatter id `SHARED-DOC-01` across all 3 clusters,
    // plus unique secret markers per cluster.
    write(
        &root,
        "personal/notes/journal.md",
        "---\nid: SHARED-DOC-01\ntype: Concept\ntitle: Personal Journal\n---\nSecret MARKER_PERSONAL_ALPHA entry.\n",
    );
    write(
        &root,
        "organizations/org-a/docs/deploy.md",
        "---\nid: SHARED-DOC-01\ntype: Runbook\ntitle: Org A Deployment Runbook\n---\nSecret MARKER_ORGA_BRAVO steps for deployment.\n",
    );
    write(
        &root,
        "organizations/org-a/docs/alerts.md",
        "---\nid: ORGA-ALERTS\ntype: Concept\ntitle: Org A Alerts\n---\nReferences deployment and MARKER_ORGA_BRAVO.\n",
    );
    // Excluded paths inside org-a: .syncignore, repos/, worktrees/.
    write(&root, "organizations/org-a/.syncignore", "private-sync/\n");
    write(
        &root,
        "organizations/org-a/private-sync/hidden.md",
        "---\nid: HIDDEN-SYNC\ntype: Concept\ntitle: Syncignored\n---\nMARKER_SYNCIGNORED_NEVER\n",
    );
    write(
        &root,
        "organizations/org-a/repos/demo/README.md",
        "# Repo Readme\nMARKER_REPO_EXCLUDED_NEVER\n",
    );
    write(
        &root,
        "organizations/org-a/worktrees/branch1/README.md",
        "# Worktree Readme\nMARKER_WORKTREE_EXCLUDED_NEVER\n",
    );
    write(
        &root,
        "organizations/org-b/legal/msa.md",
        "---\nid: SHARED-DOC-01\ntype: Contract\ntitle: Org B Master Agreement\n---\nSecret MARKER_ORGB_CHARLIE legal clause.\n",
    );

    let state_str = state_dir.to_str().unwrap();

    // 1. Ambiguous invocation at root without --cluster must FAIL CLOSED.
    let ambig = run_kbx(&root, &["--state-dir", state_str, "search", "Secret"], &[]);
    assert!(
        !ambig.status.success(),
        "must refuse ambiguous multi-cluster search"
    );
    assert!(
        stderr(&ambig).contains("multiple clusters"),
        "{}",
        stderr(&ambig)
    );

    // 2. Index all clusters in isolation with relocated device-local state_dir.
    let idx = run_kbx(
        &root,
        &["--state-dir", state_str, "index", "--all-clusters"],
        &[],
    );
    assert!(idx.status.success(), "{}", stderr(&idx));

    // Zero .kbx/ directories created inside any cluster folder.
    assert!(!root.join("personal/.kbx").exists());
    assert!(!root.join("organizations/org-a/.kbx").exists());
    assert!(!root.join("organizations/org-b/.kbx").exists());

    // Isolated SQLite caches exist under state_dir/<cluster>/.
    for name in ["personal", "org-a", "org-b"] {
        assert!(
            state_dir.join(name).join("graph.sqlite").is_file(),
            "{name} graph missing"
        );
        assert!(
            state_dir.join(name).join("search-index.sqlite").is_file(),
            "{name} search-index missing"
        );
    }

    // 3. List clusters JSON shows all 3 with isolated note counts.
    let list = run_kbx(
        &root,
        &["--state-dir", state_str, "clusters", "list", "--json"],
        &[],
    );
    assert!(list.status.success(), "{}", stderr(&list));
    let clusters: Value = serde_json::from_str(&stdout(&list)).unwrap();
    let arr = clusters.as_array().unwrap();
    assert_eq!(arr.len(), 3, "{clusters}");
    let notes_of = |name: &str| {
        arr.iter().find(|c| c["name"] == name).unwrap()["notes"]
            .as_i64()
            .unwrap()
    };
    assert_eq!(notes_of("personal"), 1);
    assert_eq!(
        notes_of("org-a"),
        2,
        "syncignore/repos/worktrees must be excluded"
    );
    assert_eq!(notes_of("org-b"), 1);

    // 4. Zero cross-cluster search leakage + same ID resolves cleanly per cluster.
    let search_json = |cluster: &str, q: &str| -> Value {
        let out = run_kbx(
            &root,
            &[
                "--state-dir",
                state_str,
                "--cluster",
                cluster,
                "search",
                q,
                "--json",
            ],
            &[],
        );
        assert!(out.status.success(), "{}", stderr(&out));
        serde_json::from_str(&stdout(&out)).unwrap()
    };

    let hit_a = search_json("org-a", "MARKER_ORGA_BRAVO");
    assert_eq!(hit_a["cluster"], "org-a");
    assert!(!hit_a["hits"].as_array().unwrap().is_empty());
    assert!(
        hit_a["hits"]
            .as_array()
            .unwrap()
            .iter()
            .any(|h| h["note_id"] == "SHARED-DOC-01" && h["type"] == "Runbook")
    );

    // Cross-cluster markers & excluded markers MUST return 0 hits in org-a!
    for forbidden in [
        "MARKER_PERSONAL_ALPHA",
        "MARKER_ORGB_CHARLIE",
        "MARKER_SYNCIGNORED_NEVER",
        "MARKER_REPO_EXCLUDED_NEVER",
        "MARKER_WORKTREE_EXCLUDED_NEVER",
    ] {
        let leaked = search_json("org-a", forbidden);
        assert!(
            leaked["hits"].as_array().unwrap().is_empty(),
            "org-a leaked {forbidden}: {leaked}"
        );
    }

    // org-b resolves SHARED-DOC-01 to its Contract note, never org-a's Runbook.
    let hit_b = search_json("org-b", "MARKER_ORGB_CHARLIE");
    assert_eq!(hit_b["hits"].as_array().unwrap().len(), 1);
    assert_eq!(hit_b["hits"][0]["note_id"], "SHARED-DOC-01");
    assert_eq!(hit_b["hits"][0]["type"], "Contract");

    // 5. Running from inside organizations/org-a/docs auto-infers cluster org-a!
    let inferred = run_kbx(
        &root.join("organizations/org-a/docs"),
        &[
            "--state-dir",
            state_str,
            "search",
            "MARKER_ORGA_BRAVO",
            "--json",
        ],
        &[],
    );
    assert!(inferred.status.success(), "{}", stderr(&inferred));
    let inferred_json: Value = serde_json::from_str(&stdout(&inferred)).unwrap();
    assert_eq!(inferred_json["cluster"], "org-a");
    assert!(!inferred_json["hits"].as_array().unwrap().is_empty());

    // 6. Candidates in org-a never link to org-b or personal.
    let sug = run_kbx(
        &root,
        &[
            "--state-dir",
            state_str,
            "--cluster",
            "org-a",
            "suggest",
            "--judge",
            "none",
            "--embed",
            "skip",
        ],
        &[],
    );
    assert!(sug.status.success(), "{}", stderr(&sug));
    let conn = Connection::open(state_dir.join("org-a/graph.sqlite")).unwrap();
    let mut stmt = conn.prepare("SELECT src, dst FROM candidates").unwrap();
    let pairs: Vec<(String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    for (s, d) in pairs {
        assert!(
            ["SHARED-DOC-01", "ORGA-ALERTS"].contains(&s.as_str())
                && ["SHARED-DOC-01", "ORGA-ALERTS"].contains(&d.as_str()),
            "cross-cluster candidate leaked: {s} -> {d}"
        );
    }
}

#[test]
fn search_cli_boosts_titles_filters_by_path_and_type_and_refreshes_on_index() {
    let vault = Fixture::bare(FakePath::empty());
    vault.write(
        "docs/auth/oauth.md",
        "---\nid: auth-oauth\ntype: Design\ntitle: OAuth Token Refresh\n---\n\n# Refresh Flow\nUses sliding window expiration for session tokens.\n",
    );
    vault.write(
        "notes/changelog.md",
        "---\nid: log-1\ntype: Note\ntitle: Weekly Changelog\n---\n\nMentioned OAuth Token Refresh briefly in passing among many unrelated updates about databases and deployments.\n",
    );
    vault.write(
        "docs/billing/stripe.md",
        "---\nid: bill-1\ntype: Procedure\ntitle: Billing Webhook\n---\n\nHandles sliding window retries for invoices.\n",
    );
    vault.ok(&["init"]);
    vault.ok(&["index"]);

    // Default keyword search works offline without ever downloading the 134MB model.
    let home = vault.root().join(".home");
    let home_str = home.to_str().unwrap();
    let offline_env = [
        ("KBX_MODEL_URL", CLOSED_PORT),
        ("HOME", home_str),
        ("XDG_CACHE_HOME", home_str),
        ("LOCALAPPDATA", home_str),
    ];

    // Title/path match ranks #1 ahead of body-only mention.
    let out = vault.kbx_with(&["search", "OAuth Token Refresh", "--json"], &offline_env);
    assert!(out.status.success(), "{}", stderr(&out));
    let parsed: Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(parsed["mode"], "keyword");
    let hits = parsed["hits"].as_array().unwrap();
    assert!(!hits.is_empty());
    assert_eq!(
        hits[0]["note_id"], "auth-oauth",
        "title match must rank #1: {parsed}"
    );
    assert_eq!(hits[0]["path"], "docs/auth/oauth.md");
    assert!(hits[0]["line_start"].as_u64().unwrap() >= 1);
    assert!(!hits[0]["snippet"].as_str().unwrap().is_empty());

    // Filter by --path and --type.
    let by_path = vault.kbx_with(
        &[
            "search",
            "\"sliding window\"",
            "--path",
            "docs/billing",
            "--json",
        ],
        &offline_env,
    );
    assert!(by_path.status.success(), "{}", stderr(&by_path));
    let by_path_json: Value = serde_json::from_str(&stdout(&by_path)).unwrap();
    let hits = by_path_json["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["note_id"], "bill-1");

    let by_type = vault.kbx_with(
        &["search", "sliding window", "--type", "design", "--json"],
        &offline_env,
    );
    assert!(by_type.status.success(), "{}", stderr(&by_type));
    let by_type_json: Value = serde_json::from_str(&stdout(&by_type)).unwrap();
    let hits = by_type_json["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["note_id"], "auth-oauth");

    // Editing a note and running `kbx index` immediately refreshes `kbx search`!
    vault.write(
        "docs/billing/stripe.md",
        "---\nid: bill-1\ntype: Procedure\ntitle: Billing Webhook\n---\n\nHandles brandnewtokenxyz retries.\n",
    );
    vault.ok(&["index"]);
    let fresh = vault.kbx_with(&["search", "brandnewtokenxyz", "--json"], &offline_env);
    assert!(fresh.status.success(), "{}", stderr(&fresh));
    let fresh_json: Value = serde_json::from_str(&stdout(&fresh)).unwrap();
    assert_eq!(fresh_json["hits"][0]["note_id"], "bill-1");

    // Hybrid search works when vectors & local model exist.
    let model_env = [
        ("KBX_MODEL_DIR", TINY_MODEL),
        ("KBX_MODEL_URL", CLOSED_PORT),
        ("HOME", home_str),
        ("XDG_CACHE_HOME", home_str),
    ];
    let embed_out = vault.kbx_with(
        &[
            "suggest",
            "--judge",
            "none",
            "--generators",
            "qmd_knn",
            "--embed",
            "wait",
        ],
        &model_env,
    );
    assert!(embed_out.status.success(), "{}", stderr(&embed_out));
    let hybrid = vault.kbx_with(
        &["search", "session tokens", "--hybrid", "--json"],
        &model_env,
    );
    assert!(hybrid.status.success(), "{}", stderr(&hybrid));
    let hybrid_json: Value = serde_json::from_str(&stdout(&hybrid)).unwrap();
    assert_eq!(hybrid_json["mode"], "hybrid");
    assert!(hybrid_json["embedded_sections"].as_u64().unwrap() > 0);
}

#[test]
fn graph_json_is_read_only_and_returns_paths() {
    let vault = Fixture::bare(FakePath::empty());
    vault.write(
        "a.md",
        "---\nid: n1\ntype: Concept\ntitle: Core\n---\nCore note.\n",
    );
    vault.write(
        "b.md",
        "---\nid: n2\ntype: Procedure\ntitle: Runner\ndepends_on:\n  - \"[[n1]]\"\n---\nUses core.\n",
    );
    vault.ok(&["init"]);
    // Remove graph.sqlite to prove `kbx graph --json stats` does NOT create it.
    fs::remove_file(vault.root().join(".kbx/graph.sqlite")).unwrap();
    let unindexed = vault.kbx(&["graph", "--json", "stats"]);
    assert!(!unindexed.status.success());
    assert!(!vault.root().join(".kbx/graph.sqlite").exists());

    vault.ok(&["index"]);
    let stats: Value = serde_json::from_str(&vault.ok(&["graph", "stats", "--json"])).unwrap();
    assert_eq!(stats["nodes"], 2);
    assert!(stats["edges"].as_i64().unwrap() >= 2);

    let neighbors: Value =
        serde_json::from_str(&vault.ok(&["graph", "--json", "neighbors", "n2"])).unwrap();
    assert_eq!(neighbors["node"]["path"], "b.md");
    assert_eq!(neighbors["neighbors"][0]["id"], "n1");
    assert_eq!(neighbors["neighbors"][0]["path"], "a.md");
    assert_eq!(neighbors["neighbors"][0]["rel"], "depends_on");

    let path: Value =
        serde_json::from_str(&vault.ok(&["graph", "path", "n2", "n1", "--json"])).unwrap();
    assert_eq!(path["from"]["id"], "n2");
    assert_eq!(path["to"]["id"], "n1");
    assert_eq!(path["hops"].as_array().unwrap().len(), 1);
}

#[test]
fn shared_team_state_round_trips_across_disposable_sqlite_rebuilds_with_reviewer() {
    let tmp = TempDir::new().unwrap();
    let cluster = tmp.path().join("org-acme");
    let state_a = tmp.path().join("state-device-a");
    let state_b = tmp.path().join("state-device-b");
    let shared = cluster.join(".tm/kb");

    write(&cluster, ".tm/kb/ontology.yaml", EXAMPLE_ONTOLOGY);
    write(
        &cluster,
        "docs/a.md",
        "---\nid: n1\ntype: Concept\ntitle: Token Bucket\n---\nRate limiting concept.\n",
    );
    write(
        &cluster,
        "docs/b.md",
        "---\nid: n2\ntype: Procedure\ntitle: Gateway Limit\n---\nUses Token Bucket for API rate limits.\n",
    );
    write(
        &cluster,
        "docs/c.md",
        "---\nid: n3\ntitle: Unclassified Guide\n---\nWalkthrough steps.\n",
    );

    let cluster_s = cluster.to_str().unwrap();
    let state_a_s = state_a.to_str().unwrap();
    let state_b_s = state_b.to_str().unwrap();
    let shared_s = shared.to_str().unwrap();

    // Device A indexes in standalone mode with relocated state_dir and shared_dir.
    let idx_a = run_kbx(
        &cluster,
        &[
            "--root",
            cluster_s,
            "--state-dir",
            state_a_s,
            "--shared-dir",
            shared_s,
            "index",
        ],
        &[],
    );
    assert!(idx_a.status.success(), "{}", stderr(&idx_a));
    assert!(
        !cluster.join(".kbx").exists(),
        "no .kbx inside synced folder"
    );

    // Generate candidates so we can accept n2 -depends_on-> n1 with reviewer attribution.
    let sug_a = run_kbx(
        &cluster,
        &[
            "--root",
            cluster_s,
            "--state-dir",
            state_a_s,
            "--shared-dir",
            shared_s,
            "suggest",
            "--judge",
            "none",
            "--embed",
            "skip",
        ],
        &[],
    );
    assert!(sug_a.status.success(), "{}", stderr(&sug_a));
    let queue_out = run_kbx(
        &cluster,
        &[
            "--root",
            cluster_s,
            "--state-dir",
            state_a_s,
            "--shared-dir",
            shared_s,
            "review",
            "--json",
        ],
        &[],
    );
    let queue: Value = serde_json::from_str(&stdout(&queue_out)).unwrap();
    let cid = queue
        .as_array()
        .unwrap()
        .iter()
        .find(|item| {
            (item["src"] == "n2" && item["dst"] == "n1")
                || (item["src"] == "n1" && item["dst"] == "n2")
        })
        .expect("n1-n2 candidate should exist")["cid"]
        .as_str()
        .unwrap()
        .to_string();

    let acc_rel = run_kbx(
        &cluster,
        &[
            "--root",
            cluster_s,
            "--state-dir",
            state_a_s,
            "--shared-dir",
            shared_s,
            "accept",
            &cid,
            "--rel",
            "depends_on",
            "--reason",
            "gateway relies on token bucket",
            "--reviewer",
            "alice@acme.io",
        ],
        &[],
    );
    assert!(acc_rel.status.success(), "{}", stderr(&acc_rel));

    let acc_type = run_kbx(
        &cluster,
        &[
            "--root",
            cluster_s,
            "--state-dir",
            state_a_s,
            "--shared-dir",
            shared_s,
            "accept-type",
            "n3",
            "--class",
            "Procedure",
            "--reviewer",
            "bob@acme.io",
        ],
        &[],
    );
    assert!(acc_type.status.success(), "{}", stderr(&acc_type));

    // Shared mergeable text records must exist in .tm/kb/.
    assert!(shared.join("relations").is_dir());
    assert!(shared.join("types").is_dir());
    assert!(shared.join("reviews").is_dir());
    assert!(shared.join("type-reviews").is_dir());

    // Device B has a completely empty disposable state_dir; running `kbx index`
    // imports all shared state back into Device B's local SQLite!
    let idx_b = run_kbx(
        &cluster,
        &[
            "--root",
            cluster_s,
            "--state-dir",
            state_b_s,
            "--shared-dir",
            shared_s,
            "index",
        ],
        &[],
    );
    assert!(idx_b.status.success(), "{}", stderr(&idx_b));

    let neigh_b = run_kbx(
        &cluster,
        &[
            "--root",
            cluster_s,
            "--state-dir",
            state_b_s,
            "--shared-dir",
            shared_s,
            "graph",
            "neighbors",
            "n2",
            "--json",
        ],
        &[],
    );
    assert!(neigh_b.status.success(), "{}", stderr(&neigh_b));
    let neigh_json: Value = serde_json::from_str(&stdout(&neigh_b)).unwrap();
    assert!(
        neigh_json["neighbors"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["id"] == "n1" && n["rel"] == "depends_on" && n["origin"] == "kbx"),
        "{neigh_json}"
    );

    let reviews_b = run_kbx(
        &cluster,
        &[
            "--root",
            cluster_s,
            "--state-dir",
            state_b_s,
            "--shared-dir",
            shared_s,
            "export",
            "reviews",
            "--jsonl",
        ],
        &[],
    );
    assert!(reviews_b.status.success(), "{}", stderr(&reviews_b));
    assert!(
        stdout(&reviews_b).contains("alice@acme.io"),
        "reviewer attribution lost: {}",
        stdout(&reviews_b)
    );

    let types_b = run_kbx(
        &cluster,
        &[
            "--root",
            cluster_s,
            "--state-dir",
            state_b_s,
            "--shared-dir",
            shared_s,
            "review",
            "--types",
            "--accepted",
            "--json",
        ],
        &[],
    );
    assert!(types_b.status.success(), "{}", stderr(&types_b));
    let types_json: Value = serde_json::from_str(&stdout(&types_b)).unwrap();
    assert_eq!(types_json[0]["note_id"], "n3");
    assert_eq!(types_json[0]["class"], "Procedure");
}

#[test]
fn serve_helper_handles_warm_queries_isolation_and_purge() {
    let tmp = TempDir::new().unwrap();
    let org_a = tmp.path().join("org-a");
    let org_b = tmp.path().join("org-b");
    let state_a = tmp.path().join("state/org-a");
    let state_b = tmp.path().join("state/org-b");
    write(
        &org_a,
        "guide.md",
        "---\nid: a1\ntype: Concept\ntitle: Alpha Service\n---\nUnique SERVE_MARKER_A details.\n",
    );
    write(
        &org_b,
        "secret.md",
        "---\nid: b1\ntype: Concept\ntitle: Beta Service\n---\nUnique SERVE_MARKER_B details.\n",
    );

    let mut child = Command::new(env!("CARGO_BIN_EXE_kbx"))
        .current_dir(tmp.path())
        .arg("serve")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());

    let mut rpc = |req: Value| -> Value {
        writeln!(stdin, "{req}").unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("bad json `{line}`: {e}"))
    };

    let ping = rpc(json!({"id": 1, "method": "ping"}));
    assert_eq!(ping["ok"], true);

    // Register two completely isolated clusters dynamically.
    let reg_a = rpc(json!({
        "id": 2,
        "method": "register",
        "params": { "name": "org-a", "root": org_a, "state_dir": state_a }
    }));
    assert_eq!(reg_a["ok"], true, "{reg_a}");
    let reg_b = rpc(json!({
        "id": 3,
        "method": "register",
        "params": { "name": "org-b", "root": org_b, "state_dir": state_b }
    }));
    assert_eq!(reg_b["ok"], true, "{reg_b}");

    // Index both clusters through the resident server.
    let idx_a = rpc(json!({"id": 4, "method": "index", "params": {"cluster": "org-a"}}));
    assert_eq!(idx_a["ok"], true, "{idx_a}");
    assert_eq!(idx_a["result"]["notes"], 1);
    let idx_b = rpc(json!({"id": 5, "method": "index", "params": {"cluster": "org-b"}}));
    assert_eq!(idx_b["ok"], true, "{idx_b}");
    assert_eq!(idx_b["result"]["notes"], 1);

    // Warm search #1 and #2 on org-a: second call MUST NOT reload index from disk!
    let s1 = rpc(json!({
        "id": 6,
        "method": "search",
        "params": {"cluster": "org-a", "query": "SERVE_MARKER_A"}
    }));
    assert_eq!(s1["ok"], true, "{s1}");
    assert_eq!(s1["result"]["hits"][0]["note_id"], "a1");
    let s2 = rpc(json!({
        "id": 7,
        "method": "search",
        "params": {"cluster": "org-a", "query": "Alpha Service"}
    }));
    assert_eq!(s2["ok"], true, "{s2}");
    assert_eq!(
        s2["result"]["reloaded"], false,
        "warm search must not reload: {s2}"
    );
    assert_eq!(s2["result"]["hits"][0]["note_id"], "a1");

    // Cross-cluster isolation inside `kbx serve`: org-a cannot see SERVE_MARKER_B.
    let leak = rpc(json!({
        "id": 8,
        "method": "search",
        "params": {"cluster": "org-a", "query": "SERVE_MARKER_B"}
    }));
    assert_eq!(leak["ok"], true);
    assert!(leak["result"]["hits"].as_array().unwrap().is_empty());

    // Graph stats RPC.
    let stats = rpc(json!({"id": 9, "method": "graph.stats", "params": {"cluster": "org-a"}}));
    assert_eq!(stats["ok"], true);
    assert_eq!(stats["result"]["nodes"], 1);

    // Unregister + purge org-b (org revocation cleanup).
    assert!(state_b.is_dir());
    let unreg = rpc(json!({
        "id": 10,
        "method": "unregister",
        "params": {"name": "org-b", "purge": true}
    }));
    assert_eq!(unreg["ok"], true, "{unreg}");
    assert_eq!(unreg["result"]["purged"], true);
    assert!(!state_b.exists(), "purged org state_dir must be deleted");

    let after_revoke = rpc(json!({
        "id": 11,
        "method": "search",
        "params": {"cluster": "org-b", "query": "SERVE_MARKER_B"}
    }));
    assert_eq!(after_revoke["ok"], false);

    let bye = rpc(json!({"id": 12, "method": "shutdown"}));
    assert_eq!(bye["ok"], true);
    let status = child.wait().unwrap();
    assert!(status.success());
}

#[test]
fn punctuation_variant_cluster_names_get_collision_free_state_dirs() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let state_base = root.join("local-state");
    fs::create_dir_all(root.join(".kbx")).unwrap();
    fs::create_dir_all(root.join("dirs/dot")).unwrap();
    fs::create_dir_all(root.join("dirs/under")).unwrap();
    fs::write(
        root.join(".kbx/kbx.toml"),
        format!(
            "vault = \".\"\nsearch = \"builtin\"\nstate_dir = \"{}\"\n\n[clusters.entries.\"org.a\"]\npath = \"dirs/dot\"\n\n[clusters.entries.\"org_a\"]\npath = \"dirs/under\"\n",
            state_base.to_string_lossy().replace('\\', "/")
        ),
    )
    .unwrap();
    fs::write(
        root.join("dirs/dot/doc.md"),
        "---\nid: DOT-1\ntype: Note\ntitle: Dot Org\n---\nONLY_IN_ORG_DOT_A\n",
    )
    .unwrap();
    fs::write(
        root.join("dirs/under/doc.md"),
        "---\nid: UNDER-1\ntype: Note\ntitle: Under Org\n---\nONLY_IN_ORG_UNDER_A\n",
    )
    .unwrap();

    let listed = run_kbx(root, &["clusters", "list", "--json"], &[]);
    assert!(listed.status.success(), "{}", stderr(&listed));
    let clusters: Value = serde_json::from_str(&stdout(&listed)).unwrap();
    let arr = clusters.as_array().unwrap();
    assert_eq!(arr.len(), 2, "{clusters}");
    assert_ne!(
        arr[0]["state_dir"], arr[1]["state_dir"],
        "org.a and org_a must never share a state_dir: {clusters}"
    );

    let idx_dot = run_kbx(root, &["--cluster", "org.a", "index"], &[]);
    assert!(idx_dot.status.success(), "{}", stderr(&idx_dot));
    let idx_under = run_kbx(root, &["--cluster", "org_a", "index"], &[]);
    assert!(idx_under.status.success(), "{}", stderr(&idx_under));

    let dot_out = run_kbx(
        root,
        &[
            "--cluster",
            "org.a",
            "search",
            "ONLY_IN_ORG_UNDER_A",
            "--json",
        ],
        &[],
    );
    assert!(dot_out.status.success(), "{}", stderr(&dot_out));
    let dot_hits: Value = serde_json::from_str(&stdout(&dot_out)).unwrap();
    assert!(
        dot_hits["hits"].as_array().unwrap().is_empty(),
        "org.a leaked org_a notes: {dot_hits}"
    );

    let under_out = run_kbx(
        root,
        &[
            "--cluster",
            "org_a",
            "search",
            "ONLY_IN_ORG_DOT_A",
            "--json",
        ],
        &[],
    );
    assert!(under_out.status.success(), "{}", stderr(&under_out));
    let under_hits: Value = serde_json::from_str(&stdout(&under_out)).unwrap();
    assert!(
        under_hits["hits"].as_array().unwrap().is_empty(),
        "org_a leaked org.a notes: {under_hits}"
    );
}

#[test]
fn serve_embed_rpc_and_auto_mode_switch_cleanly_between_keyword_and_hybrid() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let vault = root.join("org");
    let state_dir = root.join("state");
    fs::create_dir_all(&vault).unwrap();
    fs::write(
        vault.join("fp.md"),
        "---\nid: FP-1\ntype: Note\ntitle: macOS File Provider\n---\nThe FileProviderExt extension coordinates file sync and materialization.\n",
    )
    .unwrap();
    fs::write(
        vault.join("auth.md"),
        "---\nid: AUTH-1\ntype: Note\ntitle: Credential Rotation\n---\nBearer session credentials expire every hour and refresh via token rotation.\n",
    )
    .unwrap();

    // 1. Without a cached model, `embed` with download=false reports model_present=false
    //    cleanly and `auto` search stays in keyword mode with zero downloads.
    let empty_cache = TempDir::new().unwrap();
    let empty_str = empty_cache.path().to_str().unwrap();
    let mut no_model_child = Command::new(env!("CARGO_BIN_EXE_kbx"))
        .current_dir(root)
        .env("HOME", empty_str)
        .env("XDG_CACHE_HOME", empty_str)
        .env("KBX_MODEL_DIR", empty_cache.path().join("missing-model"))
        .env("KBX_MODEL_URL", CLOSED_PORT)
        .args(["serve"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut stdin = no_model_child.stdin.take().unwrap();
        let mut stdout = BufReader::new(no_model_child.stdout.take().unwrap());
        let mut send = |req: Value| -> Value {
            writeln!(stdin, "{req}").unwrap();
            stdin.flush().unwrap();
            let mut line = String::new();
            stdout.read_line(&mut line).unwrap();
            serde_json::from_str(&line).unwrap()
        };

        let reg = send(json!({
            "id": 1,
            "method": "register",
            "params": { "name": "org", "root": vault, "state_dir": state_dir }
        }));
        assert_eq!(reg["ok"], true, "{reg}");
        let idx = send(json!({ "id": 2, "method": "index", "params": { "cluster": "org" } }));
        assert_eq!(idx["ok"], true, "{idx}");

        let emb = send(json!({
            "id": 3,
            "method": "embed",
            "params": { "cluster": "org", "max_seconds": 2.0, "download": false }
        }));
        assert_eq!(emb["ok"], true, "{emb}");
        assert_eq!(emb["result"]["model_present"], false, "{emb}");
        assert_eq!(emb["result"]["embedded"], 0, "{emb}");
        assert!(emb["result"]["unembedded"].as_u64().unwrap() > 0, "{emb}");

        let auto_kw = send(json!({
            "id": 4,
            "method": "search",
            "params": { "cluster": "org", "query": "token rotation", "mode": "auto" }
        }));
        assert_eq!(auto_kw["ok"], true, "{auto_kw}");
        assert_eq!(auto_kw["result"]["mode"], "keyword", "{auto_kw}");

        let _ = send(json!({ "id": 5, "method": "shutdown" }));
    }
    assert!(no_model_child.wait().unwrap().success());

    // 2. With a cached local embedding model, `embed` embeds incrementally,
    //    re-warms the cluster, and `auto` keeps exact identifiers in keyword
    //    mode while promoting conceptual queries to hybrid mode.
    let mut child = Command::new(env!("CARGO_BIN_EXE_kbx"))
        .current_dir(root)
        .env("HOME", empty_str)
        .env("XDG_CACHE_HOME", empty_str)
        .env("KBX_MODEL_DIR", TINY_MODEL)
        .env("KBX_MODEL_URL", CLOSED_PORT)
        .args(["serve"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut send = |req: Value| -> Value {
            writeln!(stdin, "{req}").unwrap();
            stdin.flush().unwrap();
            let mut line = String::new();
            stdout.read_line(&mut line).unwrap();
            serde_json::from_str(&line).unwrap()
        };

        let reg = send(json!({
            "id": 1,
            "method": "register",
            "params": { "name": "org", "root": vault, "state_dir": state_dir }
        }));
        assert_eq!(reg["ok"], true, "{reg}");

        let emb = send(json!({
            "id": 2,
            "method": "embed",
            "params": { "cluster": "org", "max_seconds": 10.0, "download": false }
        }));
        assert_eq!(emb["ok"], true, "{emb}");
        assert_eq!(emb["result"]["model_present"], true, "{emb}");
        assert!(emb["result"]["embedded"].as_u64().unwrap() > 0, "{emb}");
        assert_eq!(emb["result"]["unembedded"], 0, "{emb}");

        // Exact CamelCase identifier stays in fast keyword mode with zero reload.
        let exact = send(json!({
            "id": 3,
            "method": "search",
            "params": { "cluster": "org", "query": "FileProviderExt", "mode": "auto" }
        }));
        assert_eq!(exact["ok"], true, "{exact}");
        assert_eq!(exact["result"]["mode"], "keyword", "{exact}");
        assert_eq!(exact["result"]["reloaded"], false, "{exact}");
        assert_eq!(exact["result"]["hits"][0]["path"], "fp.md", "{exact}");

        // Conceptual query with omitted `mode` defaults to `auto` and upgrades to hybrid.
        let omitted_mode = send(json!({
            "id": 4,
            "method": "search",
            "params": { "cluster": "org", "query": "how do bearer credentials refresh" }
        }));
        assert_eq!(omitted_mode["ok"], true, "{omitted_mode}");
        assert_eq!(omitted_mode["result"]["mode"], "hybrid", "{omitted_mode}");
        assert_eq!(omitted_mode["result"]["reloaded"], false, "{omitted_mode}");
        assert_eq!(
            omitted_mode["result"]["hits"][0]["path"], "auth.md",
            "{omitted_mode}"
        );

        // Conceptual query with explicit `mode: "auto"` also upgrades to hybrid with zero reload.
        let conceptual = send(json!({
            "id": 5,
            "method": "search",
            "params": { "cluster": "org", "query": "how do bearer credentials refresh", "mode": "auto" }
        }));
        assert_eq!(conceptual["ok"], true, "{conceptual}");
        assert_eq!(conceptual["result"]["mode"], "hybrid", "{conceptual}");
        assert_eq!(conceptual["result"]["reloaded"], false, "{conceptual}");
        assert_eq!(
            conceptual["result"]["hits"][0]["path"], "auth.md",
            "{conceptual}"
        );

        // Explicit keyword mode still stays keyword even when vectors exist.
        let forced_kw = send(json!({
            "id": 6,
            "method": "search",
            "params": { "cluster": "org", "query": "how do bearer credentials refresh", "mode": "keyword" }
        }));
        assert_eq!(forced_kw["ok"], true, "{forced_kw}");
        assert_eq!(forced_kw["result"]["mode"], "keyword", "{forced_kw}");

        // Calling embed again is a zero-work no-op.
        let emb2 = send(json!({
            "id": 7,
            "method": "embed",
            "params": { "cluster": "org", "max_seconds": 5.0, "download": false }
        }));
        assert_eq!(emb2["ok"], true, "{emb2}");
        assert_eq!(emb2["result"]["embedded"], 0, "{emb2}");
        assert_eq!(emb2["result"]["unembedded"], 0, "{emb2}");

        let _ = send(json!({ "id": 8, "method": "shutdown" }));
    }
    assert!(child.wait().unwrap().success());

    // Standalone `kbx embed --json` also reports complete vectors cleanly.
    let cli_embed = run_kbx(
        &vault,
        &[
            "--root",
            vault.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "embed",
            "--json",
        ],
        &[
            ("HOME", empty_str),
            ("XDG_CACHE_HOME", empty_str),
            ("KBX_MODEL_DIR", TINY_MODEL),
            ("KBX_MODEL_URL", CLOSED_PORT),
        ],
    );
    assert!(cli_embed.status.success(), "{}", stderr(&cli_embed));
    let cli_json: Value = serde_json::from_str(&stdout(&cli_embed)).unwrap();
    assert_eq!(cli_json["unembedded"], 0, "{cli_json}");
    assert_eq!(cli_json["model_present"], true, "{cli_json}");
}

#[test]
fn serve_unloads_idle_embedder_and_reloads_on_next_hybrid_query() {
    use std::time::Duration;

    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let vault = root.join("org");
    let state_dir = root.join("state");
    fs::create_dir_all(&vault).unwrap();
    fs::write(
        vault.join("auth.md"),
        "---\nid: AUTH-1\ntype: Note\ntitle: Credential Rotation\n---\nBearer session credentials expire every hour and refresh via token rotation.\n",
    )
    .unwrap();

    let empty_cache = TempDir::new().unwrap();
    let empty_str = empty_cache.path().to_str().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_kbx"))
        .current_dir(root)
        .env("HOME", empty_str)
        .env("XDG_CACHE_HOME", empty_str)
        .env("KBX_MODEL_DIR", TINY_MODEL)
        .env("KBX_MODEL_URL", CLOSED_PORT)
        .args(["serve", "--embed-idle-secs", "1"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut send = |req: Value| -> Value {
            writeln!(stdin, "{req}").unwrap();
            stdin.flush().unwrap();
            let mut line = String::new();
            stdout.read_line(&mut line).unwrap();
            serde_json::from_str(&line).unwrap()
        };

        let p0 = send(json!({ "id": 1, "method": "ping" }));
        assert_eq!(p0["result"]["embedder_loaded"], false, "{p0}");

        let reg = send(json!({
            "id": 2,
            "method": "register",
            "params": { "name": "org", "root": vault, "state_dir": state_dir }
        }));
        assert_eq!(reg["ok"], true, "{reg}");
        let idx = send(json!({ "id": 3, "method": "index", "params": { "cluster": "org" } }));
        assert_eq!(idx["ok"], true, "{idx}");

        // Short 0.2s embed slice succeeds and loads the embedder.
        let emb = send(json!({
            "id": 4,
            "method": "embed",
            "params": { "cluster": "org", "max_seconds": 0.2, "download": false }
        }));
        assert_eq!(emb["ok"], true, "{emb}");
        assert_eq!(emb["result"]["unembedded"], 0, "{emb}");

        let p1 = send(json!({ "id": 5, "method": "ping" }));
        assert_eq!(p1["result"]["embedder_loaded"], true, "{p1}");

        // Wait past the 1s idle TTL with zero traffic -> embedder unloads automatically.
        std::thread::sleep(Duration::from_millis(1300));
        let p2 = send(json!({ "id": 6, "method": "ping" }));
        assert_eq!(
            p2["result"]["embedder_loaded"], false,
            "idle embedder should unload after TTL: {p2}"
        );

        // Pure keyword search must NOT reload the embedder.
        let kw = send(json!({
            "id": 7,
            "method": "search",
            "params": { "cluster": "org", "query": "Credential Rotation", "mode": "keyword" }
        }));
        assert_eq!(kw["ok"], true, "{kw}");
        let p3 = send(json!({ "id": 8, "method": "ping" }));
        assert_eq!(
            p3["result"]["embedder_loaded"], false,
            "keyword search must keep embedder unloaded: {p3}"
        );

        // Conceptual query transparently reloads the embedder and serves hybrid hits.
        let hyb = send(json!({
            "id": 9,
            "method": "search",
            "params": { "cluster": "org", "query": "how do bearer credentials refresh", "mode": "auto" }
        }));
        assert_eq!(hyb["ok"], true, "{hyb}");
        assert_eq!(hyb["result"]["mode"], "hybrid", "{hyb}");
        assert_eq!(hyb["result"]["hits"][0]["path"], "auth.md", "{hyb}");
        let p4 = send(json!({ "id": 10, "method": "ping" }));
        assert_eq!(p4["result"]["embedder_loaded"], true, "{p4}");

        let _ = send(json!({ "id": 11, "method": "shutdown" }));
    }
    assert!(child.wait().unwrap().success());
}

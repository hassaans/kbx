//! Integration tests for the local classifier judge backend (§13 M7):
//! - AC1: `classifier` appears in `kbx doctor` only when configured.
//! - AC2: `kbx train-classifier` + `kbx bakeoff --models classifier:...`.
//! - AC3: `[judge].order = ["classifier", ...]` routes confident pairs locally
//!   at $0 and falls through uncertain pairs to the next ready backend.

mod common;

use std::fs;
use std::sync::{Arc, Mutex};
use std::thread;

use common::{FakePath, Fixture};
use kbx_core::{EXAMPLE_ONTOLOGY, NONE};
use kbx_judge::{CandidateView, NoteView, TrainingExample, train_classifier};
use rusqlite::Connection;
use serde_json::{Value, json};
use tiny_http::{Response, Server};

#[test]
fn doctor_shows_classifier_only_when_model_is_configured() {
    let vault = Fixture::bare(FakePath::empty());
    vault.write(
        "notes/a.md",
        "---\nid: a\ntype: Concept\ntitle: Alpha\n---\nAlpha note.\n",
    );
    vault.ok(&["init"]);
    vault.ok(&["index"]);

    // Default config: `classifier` must NOT appear in `kbx doctor`.
    let out_default = vault.ok(&["doctor"]);
    assert!(
        !out_default.contains("classifier"),
        "unconfigured classifier must be absent from doctor:\n{out_default}"
    );

    // Configured with missing model path: appears as warn / NotInstalled.
    let cfg_path = vault.root().join(".kbx/kbx.toml");
    let base_cfg = fs::read_to_string(&cfg_path).unwrap();
    fs::write(
        &cfg_path,
        format!("{base_cfg}\n[judge.classifier]\nmodel = \".kbx/classifier.json\"\n"),
    )
    .unwrap();
    let out_missing = vault.ok(&["doctor"]);
    assert!(
        out_missing.contains("classifier") && out_missing.contains("NotInstalled"),
        "missing model should show classifier NotInstalled:\n{out_missing}"
    );

    // Write a valid trained model file: appears as ok / Ready!
    let ex = |cid: &str, src_cls: &str, dst_cls: &str, label: &str| TrainingExample {
        view: CandidateView {
            cid: cid.to_string(),
            src: NoteView {
                id: format!("{cid}-s"),
                class: src_cls.to_string(),
                title: "S".to_string(),
                excerpt: "text".to_string(),
            },
            dst: NoteView {
                id: format!("{cid}-d"),
                class: dst_cls.to_string(),
                title: "D".to_string(),
                excerpt: "text".to_string(),
            },
            why_proposed: Vec::new(),
        },
        label: label.to_string(),
        cosine: None,
    };
    let (model, _) = train_classifier(
        &[
            ex("1", "Procedure", "Concept", "depends_on"),
            ex("2", "Procedure", "Concept", "depends_on"),
            ex("3", "Entity", "Note", NONE),
            ex("4", "Entity", "Note", NONE),
        ],
        "local-v1",
        0.1,
        0.85,
    )
    .unwrap();
    model
        .save(&vault.root().join(".kbx/classifier.json"))
        .unwrap();

    let out_ready = vault.ok(&["doctor"]);
    assert!(
        out_ready.contains("classifier") && out_ready.contains("Ready"),
        "configured valid model should show classifier Ready:\n{out_ready}"
    );
}

#[test]
fn classifier_routes_confident_pairs_locally_and_uncertain_pairs_to_next_backend() {
    let vault = Fixture::bare(FakePath::empty());
    // Entity shared by pairs so generators propose them.
    vault.write(
        "concepts/auth.md",
        "---\nid: z-con-auth\ntype: Concept\ntitle: OAuth Token\n---\nOAuth authentication concept.\n",
    );
    vault.write(
        "procedures/login.md",
        "---\nid: proc-login\ntype: Procedure\ntitle: Login Flow\n---\nUses OAuth Token during login.\n",
    );
    vault.write(
        "decisions/d1.md",
        "---\nid: dec-1\ntype: Decision\ntitle: Session Store\n---\nDecides session storage.\n",
    );
    vault.write(
        "decisions/d2.md",
        "---\nid: dec-2\ntype: Decision\ntitle: Session Store Backup\n---\nAlso mentions [[z-con-auth]] and Session Store.\n",
    );
    // Two bridge concepts linking the target notes so `common_neighbors` proposes
    // BOTH `(proc-login, z-con-auth)` and `(dec-1, dec-2)` cleanly.
    vault.write(
        "concepts/bridge1.md",
        "---\nid: con-bridge-1\ntype: Concept\ntitle: Bridge One\nsee_also: [\"[[z-con-auth]]\", \"[[proc-login]]\", \"[[dec-1]]\", \"[[dec-2]]\"]\n---\nConnects all.\n",
    );
    vault.write(
        "concepts/bridge2.md",
        "---\nid: con-bridge-2\ntype: Concept\ntitle: Bridge Two\nsee_also: [\"[[z-con-auth]]\", \"[[proc-login]]\", \"[[dec-1]]\", \"[[dec-2]]\"]\n---\nConnects all too.\n",
    );
    vault.ok(&["init"]);
    vault.ok(&["index"]);

    // Train a classifier strongly confident on `Procedure -> Concept` with `schema_gap:depends_on`,
    // and uncertain (unseen classes -> ~50/50 softmax) on `Decision -> Decision`!
    let mut examples = Vec::new();
    for i in 0..10 {
        examples.push(TrainingExample {
            view: CandidateView {
                cid: format!("pos-{i}"),
                src: NoteView {
                    id: format!("p-{i}"),
                    class: "Procedure".to_string(),
                    title: "Login Flow".to_string(),
                    excerpt: "Uses OAuth Token during login.".to_string(),
                },
                dst: NoteView {
                    id: format!("c-{i}"),
                    class: "Concept".to_string(),
                    title: "OAuth Token".to_string(),
                    excerpt: "OAuth authentication concept.".to_string(),
                },
                why_proposed: vec![
                    "schema_gap:depends_on".to_string(),
                    "common_neighbors:1.00".to_string(),
                ],
            },
            label: "depends_on".to_string(),
            cosine: None,
        });
        examples.push(TrainingExample {
            view: CandidateView {
                cid: format!("neg-{i}"),
                src: NoteView {
                    id: format!("e-{i}"),
                    class: "Entity".to_string(),
                    title: "Vendor".to_string(),
                    excerpt: "External vendor note.".to_string(),
                },
                dst: NoteView {
                    id: format!("n-{i}"),
                    class: "Note".to_string(),
                    title: "Misc".to_string(),
                    excerpt: "Unrelated scratch text.".to_string(),
                },
                why_proposed: vec!["alias_cooccur:'misc'".to_string()],
            },
            label: NONE.to_string(),
            cosine: None,
        });
    }
    let (model, _) = train_classifier(&examples, "cascade-cls", 0.05, 0.80).unwrap();
    model
        .save(&vault.root().join(".kbx/classifier.json"))
        .unwrap();

    // Configure `[judge]` order = ["classifier", "ollama"]!
    let cfg_path = vault.root().join(".kbx/kbx.toml");
    let base_cfg = fs::read_to_string(&cfg_path).unwrap();
    let updated_cfg = base_cfg.replace(
        "order = [\"agy-cli\", \"claude-cli\", \"codex-cli\", \"ollama\", \"llama-server\"]",
        "order = [\"classifier\", \"ollama\"]",
    );
    assert_ne!(
        updated_cfg, base_cfg,
        "kbx.toml must contain default judge.order:\n{base_cfg}"
    );
    fs::write(
        &cfg_path,
        format!(
            "{updated_cfg}\n[judge.classifier]\nmodel = \".kbx/classifier.json\"\nmin_confidence = 0.80\n"
        ),
    )
    .unwrap();

    // Fake local Ollama server capturing every pair CID sent to it.
    let server = Server::http("127.0.0.1:0").unwrap();
    let addr = format!("http://{}", server.server_addr());
    let ollama_cids: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&ollama_cids);

    let handle = thread::spawn(move || {
        // Expect 1 GET /api/tags + 1 POST /api/chat (for uncertain pairs only!)
        // + 1 GET /api/tags on the cached rerun (and ZERO second /api/chat!).
        for _ in 0..3 {
            let Ok(mut req) = server.recv() else { break };
            if req.url() == "/api/tags" {
                let body = json!({"models": [{"name": "qwen3:8b"}]}).to_string();
                let _ = req.respond(Response::from_string(body));
            } else if req.url() == "/api/chat" {
                let mut text = String::new();
                let _ = req.as_reader().read_to_string(&mut text);
                let req_json: Value = serde_json::from_str(&text).unwrap();
                let user_msg = req_json["messages"][1]["content"].as_str().unwrap();
                let batch_json: Value = serde_json::from_str(user_msg).unwrap();
                let pairs = batch_json
                    .as_array()
                    .or_else(|| batch_json.get("pairs").and_then(Value::as_array))
                    .unwrap();
                let mut verdicts = Vec::new();
                for p in pairs {
                    let cid = p["cid"].as_str().unwrap().to_string();
                    captured.lock().unwrap().push(cid.clone());
                    verdicts.push(json!({
                        "cid": cid,
                        "rationale": "Fallback LLM judged this uncertain pair.",
                        "verdict": "accept",
                        "rel": "see_also",
                        "confidence": 0.75
                    }));
                }
                let reply = json!({ "verdicts": verdicts }).to_string();
                let body = json!({
                    "model": "qwen3:8b",
                    "message": {"role": "assistant", "content": reply},
                    "done": true,
                    "done_reason": "stop"
                })
                .to_string();
                let _ = req.respond(Response::from_string(body));
            }
        }
    });

    let out = vault.kbx_with(
        &[
            "suggest",
            "--generators",
            "schema_gap,common_neighbors",
            "--embed",
            "skip",
        ],
        &[("OLLAMA_HOST", &addr), ("KBX_OLLAMA_MODEL", "qwen3:8b")],
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("judged by classifier"), "{stdout}");
    assert!(stdout.contains("routed "), "{stdout}");
    assert!(stdout.contains("judged by ollama"), "{stdout}");

    // Verify in graph.sqlite that `proc-login -> con-auth` was judged by `classifier`
    // at $0, NEVER sent to Ollama, while uncertain pairs were judged by `ollama`!
    let db = Connection::open(vault.root().join(".kbx/graph.sqlite")).unwrap();
    let proc_con_cid = kbx_core::cid("proc-login", "z-con-auth");
    let (backend, verdict, rel, cost): (String, String, String, f64) = db
        .query_row(
            "SELECT backend, verdict, rel, cost_usd FROM verdicts WHERE cid = ?",
            [&proc_con_cid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(backend, "classifier");
    assert_eq!(verdict, "accept");
    assert_eq!(rel, "depends_on");
    assert_eq!(cost, 0.0);

    let sent_to_ollama = ollama_cids.lock().unwrap().clone();
    assert!(
        !sent_to_ollama.contains(&proc_con_cid),
        "confident classifier pair must never be sent to fallback LLM: {sent_to_ollama:?}"
    );
    assert!(
        !sent_to_ollama.is_empty(),
        "uncertain pairs must fall through to fallback LLM"
    );

    let ollama_rows: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM verdicts WHERE backend = 'ollama'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(ollama_rows as usize, sent_to_ollama.len());
    drop(db);

    // Re-run must serve BOTH classifier and fallback verdicts from cache (0 new /api/chat calls)!
    let count_before = ollama_cids.lock().unwrap().len();
    let out2 = vault.kbx_with(
        &[
            "suggest",
            "--generators",
            "schema_gap,common_neighbors",
            "--embed",
            "skip",
        ],
        &[("OLLAMA_HOST", &addr), ("KBX_OLLAMA_MODEL", "qwen3:8b")],
    );
    handle.join().unwrap();
    assert!(
        out2.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    assert_eq!(ollama_cids.lock().unwrap().len(), count_before);
}

#[test]
fn train_classifier_and_bakeoff_work_on_synthetic_labels() {
    let vault = Fixture::new();
    vault.ok(&["index"]);

    let labels = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/bakeoff/synthetic-labels.jsonl");
    let model_out = vault.root().join(".kbx/classifier.json");

    let train_out = vault.ok(&[
        "train-classifier",
        "--input",
        labels.to_str().unwrap(),
        "--output",
        model_out.to_str().unwrap(),
        "--min-confidence",
        "0.60",
    ]);
    assert!(
        train_out.contains("trained local classifier on 6 pairs"),
        "{train_out}"
    );
    assert!(train_out.contains("accuracy:"), "{train_out}");
    assert!(model_out.is_file());

    // Run `kbx bakeoff --models classifier:<path>` on the same synthetic labels!
    let doc_path = vault.root().join("bakeoff-report.md");
    fs::write(
        &doc_path,
        "# Test\n\n<!-- bakeoff:begin -->\nold\n<!-- bakeoff:end -->\n",
    )
    .unwrap();
    let spec = format!("classifier:{}", model_out.display());
    let bake_out = vault.ok(&[
        "bakeoff",
        "--labels",
        labels.to_str().unwrap(),
        "--doc",
        doc_path.to_str().unwrap(),
        "--models",
        &spec,
    ]);
    assert!(bake_out.contains("classifier"), "{bake_out}");
    let report = fs::read_to_string(&doc_path).unwrap();
    assert!(report.contains("classifier"), "{report}");
    assert!(report.contains("$0.00"), "{report}");
    let _ = EXAMPLE_ONTOLOGY;
}

use std::path::PathBuf;

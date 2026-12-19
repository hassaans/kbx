//! Integration tests for `kbx suggest --types`, `kbx review --types`,
//! `kbx accept-type`, and `kbx reject-type`.

mod common;

use std::fs;
use std::sync::{Arc, Mutex};
use std::thread;

use common::{FakePath, Fixture};
use rusqlite::Connection;
use serde_json::{Value, json};
use tiny_http::{Response, Server};

fn typed_vault() -> Fixture {
    let vault = Fixture::bare(FakePath::empty());
    // Typed procedures in procedures/
    vault.write(
        "procedures/deploy.md",
        "---\nid: proc-deploy\ntype: Procedure\ntitle: Deploy Service\n---\nRun kubernetes helm deploy rollout steps.\n",
    );
    vault.write(
        "procedures/rollback.md",
        "---\nid: proc-rollback\ntype: Procedure\ntitle: Rollback Service\n---\nRun kubernetes helm rollback steps.\n",
    );
    // Typed concepts in concepts/
    vault.write(
        "concepts/canary.md",
        "---\nid: con-canary\ntype: Concept\ntitle: Canary Release\n---\nGradual traffic shifting strategy.\n",
    );
    vault.write(
        "concepts/sla.md",
        "---\nid: con-sla\ntype: Concept\ntitle: Service Level Agreement\n---\nUptime target and error budget definition.\n",
    );
    // Typed decisions in decisions/
    vault.write(
        "decisions/adr-1.md",
        "---\nid: dec-1\ntype: Decision\ntitle: Use Postgres\n---\nWe chose Postgres for transactional reliability.\n",
    );

    // Untyped note #1: sits in procedures/, links via depends_on (domain: [Procedure])
    // AND shares kubernetes/helm vocabulary -> all 3 signals point strongly to Procedure!
    vault.write(
        "procedures/restart.md",
        "---\nid: untyped-restart\ntitle: Restart Service\ndepends_on:\n  - \"[[con-canary]]\"\n---\nRun kubernetes helm rollout restart steps for the service.\n",
    );

    // Untyped note #2: plain markdown (no frontmatter at all!), in concepts/, mentions con-canary and con-sla
    vault.write(
        "concepts/slo.md",
        "# Service Level Objective\n\nBuilds on [[con-sla]] and [[con-canary]] with uptime targets.\n",
    );

    // Untyped note #3: unknown type in decisions/ referencing dec-1
    vault.write(
        "decisions/adr-2.md",
        "---\nid: untyped-adr2\ntype: legacy_memo\ntitle: Adopt WAL Mode\n---\nFollows [[dec-1]] on Postgres transactional reliability.\n",
    );

    vault.ok(&["init"]);
    vault.ok(&["index"]);
    vault
}

#[test]
fn suggest_types_proposes_deterministically_without_editing_notes() {
    let vault = typed_vault();
    let restart_before = fs::read_to_string(vault.root().join("procedures/restart.md")).unwrap();
    let slo_before = fs::read_to_string(vault.root().join("concepts/slo.md")).unwrap();

    let out = vault.ok(&["suggest", "--types", "--judge", "none", "--embed", "skip"]);
    assert!(out.contains("proposed types for 3 notes"), "{out}");

    // Notes on disk must be byte-for-byte untouched!
    assert_eq!(
        fs::read_to_string(vault.root().join("procedures/restart.md")).unwrap(),
        restart_before
    );
    assert_eq!(
        fs::read_to_string(vault.root().join("concepts/slo.md")).unwrap(),
        slo_before
    );

    // `kbx review --types --json` exposes proposals with neighbor, folder, and vector/search signals.
    let json_out = vault.ok(&["review", "--types", "--json"]);
    let items: Vec<Value> = serde_json::from_str(&json_out).unwrap();
    assert_eq!(items.len(), 3, "{json_out}");

    let restart = items
        .iter()
        .find(|i| i["note_id"] == "untyped-restart")
        .expect("untyped-restart proposed");
    assert_eq!(restart["proposed_class"], "Procedure");
    assert!(
        !restart["evidence"]["neighbor_votes"]
            .as_object()
            .unwrap()
            .is_empty(),
        "expected neighbor signal: {restart}"
    );
    assert!(
        !restart["evidence"]["folder_votes"]
            .as_object()
            .unwrap()
            .is_empty(),
        "expected folder signal: {restart}"
    );
    assert!(
        !restart["evidence"]["vector_votes"]
            .as_object()
            .unwrap()
            .is_empty(),
        "expected local search/vector signal: {restart}"
    );

    let slo = items
        .iter()
        .find(|i| i["path"] == "concepts/slo.md")
        .expect("slo proposed");
    assert_eq!(slo["proposed_class"], "Concept");

    let adr2 = items
        .iter()
        .find(|i| i["note_id"] == "untyped-adr2")
        .expect("adr2 proposed");
    assert_eq!(adr2["proposed_class"], "Decision");

    // Text mode works without a TTY.
    let text_out = vault.ok(&["review", "--types"]);
    assert!(text_out.contains("untyped-restart"), "{text_out}");
    assert!(text_out.contains("-> Procedure"), "{text_out}");
}

#[test]
fn accept_type_and_reject_type_in_kbx_mode_apply_to_graph_and_survive_rebuild() {
    let vault = typed_vault();
    vault.ok(&["suggest", "--types", "--judge", "none", "--embed", "skip"]);

    let restart_before = fs::read_to_string(vault.root().join("procedures/restart.md")).unwrap();

    // Accept in default non-destructive `.kbx/` mode -> prints unified diff, leaves note file alone!
    let accept_out = vault.ok(&["accept-type", "untyped-restart", "--reason", "looks right"]);
    assert!(
        accept_out.contains("accepted type for untyped-restart, not written: Procedure"),
        "{accept_out}"
    );
    assert!(accept_out.contains("+type: Procedure"), "{accept_out}");
    assert_eq!(
        fs::read_to_string(vault.root().join("procedures/restart.md")).unwrap(),
        restart_before,
        "default mode must never modify note files"
    );

    // Graph immediately reflects the accepted type.
    let db = Connection::open(vault.root().join(".kbx/graph.sqlite")).unwrap();
    let cls: String = db
        .query_row(
            "SELECT type FROM files WHERE id = 'untyped-restart'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(cls, "Procedure");
    drop(db);

    // `kbx review --types --accepted` lists the accepted type.
    let acc_out = vault.ok(&["review", "--types", "--accepted"]);
    assert!(acc_out.contains("untyped-restart"), "{acc_out}");
    assert!(acc_out.contains("Procedure"), "{acc_out}");

    // Full re-index preserves accepted types kept in `.kbx/`!
    vault.ok(&["index", "--full"]);
    let db = Connection::open(vault.root().join(".kbx/graph.sqlite")).unwrap();
    let cls_after_rebuild: String = db
        .query_row(
            "SELECT type FROM files WHERE id = 'untyped-restart'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(cls_after_rebuild, "Procedure");
    drop(db);

    // Rejecting untyped-adr2's proposed Decision prevents re-proposing Decision on next suggest --types.
    let rej_out = vault.ok(&["reject-type", "untyped-adr2", "--reason", "not a decision"]);
    assert!(
        rej_out.contains("rejected type for untyped-adr2: Decision"),
        "{rej_out}"
    );
    vault.ok(&["suggest", "--types", "--judge", "none", "--embed", "skip"]);
    let pending_json = vault.ok(&["review", "--types", "--json"]);
    let pending: Vec<Value> = serde_json::from_str(&pending_json).unwrap();
    assert!(
        !pending
            .iter()
            .any(|p| p["note_id"] == "untyped-adr2" && p["proposed_class"] == "Decision"),
        "rejected class must not be re-proposed: {pending_json}"
    );
    assert!(
        !pending.iter().any(|p| p["note_id"] == "untyped-restart"),
        "accepted note must leave pending proposals: {pending_json}"
    );
}

#[test]
fn accept_type_writes_frontmatter_when_write_frontmatter_is_enabled() {
    let vault = typed_vault();
    let config_path = vault.root().join(".kbx/kbx.toml");
    let config = fs::read_to_string(&config_path).unwrap();
    fs::write(
        &config_path,
        format!("{config}\n[write]\nfrontmatter = true\n"),
    )
    .unwrap();

    vault.ok(&["suggest", "--types", "--judge", "none", "--embed", "skip"]);
    let out = vault.ok(&["accept-type", "untyped-restart"]);
    assert!(
        out.contains("accepted type for untyped-restart: Procedure"),
        "{out}"
    );
    assert!(out.contains("wrote procedures/restart.md"), "{out}");

    let updated = fs::read_to_string(vault.root().join("procedures/restart.md")).unwrap();
    assert!(updated.contains("type: Procedure\n"), "{updated}");
    assert!(
        updated.contains("Run kubernetes helm rollout restart steps"),
        "body must be preserved: {updated}"
    );

    // Once written on disk, accepted_types no longer needs to hold it.
    let acc_json = vault.ok(&["review", "--types", "--accepted", "--json"]);
    let acc: Vec<Value> = serde_json::from_str(&acc_json).unwrap();
    assert!(acc.is_empty(), "{acc_json}");

    // Also works on plain markdown notes with no frontmatter (adds fences + type).
    let pending_json = vault.ok(&["review", "--types", "--json"]);
    let pending: Vec<Value> = serde_json::from_str(&pending_json).unwrap();
    let slo_id = pending
        .iter()
        .find(|p| p["path"] == "concepts/slo.md")
        .unwrap()["note_id"]
        .as_str()
        .unwrap()
        .to_string();
    vault.ok(&["accept-type", &slo_id]);
    let slo_updated = fs::read_to_string(vault.root().join("concepts/slo.md")).unwrap();
    assert!(
        slo_updated.starts_with("---\ntype: Concept\n---\n# Service Level Objective"),
        "{slo_updated}"
    );
}

#[test]
fn suggest_types_supports_optional_batched_judge_confirmation() {
    let vault = typed_vault();
    let server = Server::http("127.0.0.1:0").unwrap();
    let addr = format!("http://{}", server.server_addr());
    let calls: Arc<Mutex<usize>> = Arc::new(Mutex::new(0));
    let calls_bg = Arc::clone(&calls);

    let handle = thread::spawn(move || {
        for _ in 0..2 {
            let Ok(req) = server.recv() else { break };
            if req.url() == "/api/tags" {
                let body = json!({"models": [{"name": "qwen3:8b"}]}).to_string();
                let _ = req.respond(Response::from_string(body));
            } else if req.url() == "/api/chat" {
                *calls_bg.lock().unwrap() += 1;
                let reply = json!({
                    "classifications": [
                        {
                            "note_id": "untyped-restart",
                            "class": "Procedure",
                            "confidence": 0.96,
                            "rationale": "Lists operational steps to restart a service."
                        }
                    ]
                })
                .to_string();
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
            "--types",
            "--judge",
            "ollama",
            "--embed",
            "skip",
            "--note",
            "untyped-restart",
        ],
        &[("OLLAMA_HOST", &addr), ("KBX_OLLAMA_MODEL", "qwen3:8b")],
    );
    handle.join().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(*calls.lock().unwrap(), 1);

    let json_out = vault.ok(&["review", "--types", "--json"]);
    let items: Vec<Value> = serde_json::from_str(&json_out).unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["proposed_class"], "Procedure");
    assert_eq!(items[0]["evidence"]["judge_class"], "Procedure");
    assert!(
        items[0]["evidence"]["judge_rationale"]
            .as_str()
            .unwrap()
            .contains("operational steps")
    );
}

#[test]
fn suggest_types_honors_judge_overrides_and_omits_deterministic_proposal_from_prompt() {
    let vault = typed_vault();
    let cfg_path = vault.root().join(".kbx/kbx.toml");
    let cfg = fs::read_to_string(&cfg_path).unwrap().replace(
        "[judge.overrides]",
        "[judge.overrides]\n\"decisions\" = \"none\"",
    );
    fs::write(&cfg_path, cfg).unwrap();

    let server = Server::http("127.0.0.1:0").unwrap();
    let addr = format!("http://{}", server.server_addr());
    let seen_body: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let seen_bg = Arc::clone(&seen_body);

    let handle = thread::spawn(move || {
        for _ in 0..2 {
            let Ok(mut req) = server.recv() else { break };
            if req.url() == "/api/tags" {
                let body = json!({"models": [{"name": "qwen3:8b"}]}).to_string();
                let _ = req.respond(Response::from_string(body));
            } else if req.url() == "/api/chat" {
                let mut body_text = String::new();
                let _ = req.as_reader().read_to_string(&mut body_text);
                *seen_bg.lock().unwrap() = body_text;
                let reply = json!({
                    "classifications": [
                        {
                            "note_id": "untyped-restart",
                            "class": "Procedure",
                            "confidence": 0.95,
                            "rationale": "Operational restart steps."
                        }
                    ]
                })
                .to_string();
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
        &["suggest", "--types", "--judge", "ollama", "--embed", "skip"],
        &[("OLLAMA_HOST", &addr), ("KBX_OLLAMA_MODEL", "qwen3:8b")],
    );
    handle.join().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(
        err.contains("1 type proposals kept from ollama by judge.overrides"),
        "{err}"
    );

    let sent = seen_body.lock().unwrap().clone();
    assert!(
        !sent.contains("untyped-adr2") && !sent.contains("Adopt WAL Mode"),
        "note pinned to none must never be sent to judge: {sent}"
    );
    assert!(
        !sent.contains("deterministic_proposal") && !sent.contains("deterministic_score"),
        "deterministic_proposal must be omitted to prevent anchoring bias: {sent}"
    );
    assert!(sent.contains("untyped-restart"), "{sent}");

    // The pinned note still retains its deterministic proposal locally without judge fields.
    let json_out = vault.ok(&["review", "--types", "--json"]);
    let items: Vec<Value> = serde_json::from_str(&json_out).unwrap();
    let adr2 = items
        .iter()
        .find(|i| i["note_id"] == "untyped-adr2")
        .expect("untyped-adr2 should still have deterministic proposal");
    assert_eq!(adr2["proposed_class"], "Decision");
    assert!(adr2["evidence"].get("judge_class").is_none());
}

#[test]
fn suggest_types_ranks_multi_signal_notes_above_folder_only_notes() {
    let vault = Fixture::bare(FakePath::empty());
    // Folder with 2 typed Reference notes and 1 untyped note with ZERO links/vectors (folder-only).
    vault.write(
        "refs/r1.md",
        "---\nid: ref-1\ntype: Reference\ntitle: Ref One\n---\nStatic spec one.\n",
    );
    vault.write(
        "refs/r2.md",
        "---\nid: ref-2\ntype: Reference\ntitle: Ref Two\n---\nStatic spec two.\n",
    );
    vault.write("refs/r3.md", "---\nid: folder-only\ntitle: Misc\n---\n\n");

    // Folder with 2 typed Procedure notes + 1 untyped note with BOTH folder AND ontology-domain edge!
    vault.write(
        "procs/p1.md",
        "---\nid: proc-1\ntype: Procedure\ntitle: Deploy\n---\nDeploy steps.\n",
    );
    vault.write(
        "procs/p2.md",
        "---\nid: proc-2\ntype: Procedure\ntitle: Rollback\n---\nRollback steps.\n",
    );
    vault.write(
        "concepts/c1.md",
        "---\nid: con-1\ntype: Concept\ntitle: Canary\n---\nCanary concept.\n",
    );
    vault.write(
        "procs/p3.md",
        "---\nid: multi-signal\ntitle: Restart\ndepends_on:\n  - \"[[con-1]]\"\n---\nDeploy and rollback restart steps.\n",
    );

    vault.ok(&["init"]);
    vault.ok(&["index"]);

    let out = vault.ok(&[
        "suggest", "--types", "--judge", "none", "--embed", "skip", "--budget", "1",
    ]);
    assert!(out.contains("proposed types for 1 notes"), "{out}");
    let json_out = vault.ok(&["review", "--types", "--json"]);
    let items: Vec<Value> = serde_json::from_str(&json_out).unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(
        items[0]["note_id"], "multi-signal",
        "multi-signal hub must outrank single-signal folder-only note: {json_out}"
    );
}

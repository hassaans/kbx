//! Integration tests for `kbx ontology infer`, `kbx ontology health`, and `kbx ontology diff`.

mod common;

use std::fs;
use std::sync::{Arc, Mutex};
use std::thread;

use common::{FakePath, Fixture};
use kbx_core::{Ontology, ValueFormat};
use rusqlite::Connection;
use serde_json::{Value, json};
use tiny_http::{Response, Server};

fn secret_vault() -> Fixture {
    let vault = Fixture::bare(FakePath::empty());
    vault.write(
        "companies/acme.md",
        "---\nid: company-acme\ntype: company\ntitle: Acme Corp\n---\nSECRET_BODY_ACME_DO_NOT_LEAK\n",
    );
    vault.write(
        "companies/globex.md",
        "---\nid: company-globex\ntype: company\ntitle: Globex\n---\nSECRET_BODY_GLOBEX\n",
    );
    vault.write(
        "journal/2026-01-01.md",
        "---\nid: j-1\ntype: journal-entry\ntitle: Day One\ncompany_id: company-acme\n---\nSECRET_JOURNAL_BODY\n",
    );
    vault.write(
        "journal/2026-01-02.md",
        "---\nid: j-2\ntype: journal-entry\ntitle: Day Two\ncompany_id: company-globex\n---\nMore body.\n",
    );
    vault.write(
        "decisions/d1.md",
        "---\nid: dec-1\ntype: decision\ntitle: Old Decision\n---\nOld choice.\n",
    );
    vault.write(
        "decisions/d2.md",
        "---\nid: dec-2\ntype: decision\ntitle: New Decision\nsupersedes: dec-1\n---\nNew choice.\n",
    );
    vault.write(
        "ops/run.md",
        "---\nid: proc-1\ntype: runbook\ntitle: Deploy\ndepends_on:\n  - dec-1\n---\nSteps.\n",
    );
    vault.ok(&["init"]);
    vault.ok(&["index"]);
    vault
}

#[test]
fn ontology_infer_offline_discovers_classes_aliases_and_plain_id_relations() {
    let vault = secret_vault();
    let out = vault.ok(&["ontology", "infer"]);
    assert!(out.contains("inferred "), "{out}");
    assert!(out.contains("ontology.proposed.yaml"), "{out}");

    let proposed_path = vault.root().join(".kbx/ontology.proposed.yaml");
    let yaml = fs::read_to_string(&proposed_path).unwrap();
    let ont = Ontology::parse(&yaml).expect("inferred ontology must be valid");

    // Discovered classes and hyphenated alias
    assert_eq!(ont.resolve_class("company"), Some("Company"));
    assert_eq!(ont.resolve_class("journal-entry"), Some("JournalEntry"));
    assert_eq!(ont.resolve_class("runbook"), Some("Runbook"));
    assert_eq!(ont.classes["Company"].extends.as_deref(), Some("Entity"));
    assert_eq!(ont.classes["Runbook"].extends.as_deref(), Some("Procedure"));

    // Plain-ID `supersedes` and `depends_on` avoid rel.unknown collisions, and `company_id` is discovered.
    assert_eq!(ont.relations["supersedes"].value_format, ValueFormat::Any);
    assert_eq!(ont.relations["depends_on"].value_format, ValueFormat::Any);
    let cid_rel = ont.lookup("company_id").expect("company_id discovered");
    assert_eq!(cid_rel.relation.value_format, ValueFormat::Id);

    // Apply and re-index: lint should have ZERO type.unknown and ZERO rel.unknown!
    vault.ok(&["ontology", "infer", "--apply"]);
    vault.ok(&["index"]);
    let lint = vault.ok(&["lint"]);
    assert!(
        lint.contains("no findings"),
        "expected clean lint after infer --apply:\n{lint}"
    );
}

#[test]
fn ontology_infer_propose_makes_one_schema_only_call_without_note_bodies() {
    let vault = secret_vault();
    let server = Server::http("127.0.0.1:0").unwrap();
    let addr = format!("http://{}", server.server_addr());
    let chat_bodies: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&chat_bodies);

    let handle = thread::spawn(move || {
        // Expect 1 GET /api/tags (availability probe) + 1 POST /api/chat (--propose).
        for _ in 0..2 {
            let Ok(mut req) = server.recv() else { break };
            if req.url() == "/api/tags" {
                let body = json!({"models": [{"name": "qwen3:8b"}]}).to_string();
                let _ = req.respond(Response::from_string(body));
            } else if req.url() == "/api/chat" {
                let mut text = String::new();
                let _ = req.as_reader().read_to_string(&mut text);
                captured.lock().unwrap().push(text);
                let reply = json!({
                    "classes": [
                        {
                            "name": "Company",
                            "description": "A commercial organization tracked in the vault.",
                            "extends": "Entity"
                        }
                    ],
                    "relations": [
                        {
                            "name": "company_id",
                            "description": "Associates a note with the primary company it pertains to.",
                            "yes_examples": ["'Day One' -> 'Acme Corp'"],
                            "no_examples": ["'Day One' -> 'Industry trend'"],
                            "disjoint_with": ["contradicts"]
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
            "ontology",
            "infer",
            "--propose",
            "--judge",
            "ollama",
            "--output",
            "proposed.yaml",
        ],
        &[("OLLAMA_HOST", &addr), ("KBX_OLLAMA_MODEL", "qwen3:8b")],
    );
    handle.join().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let calls = chat_bodies.lock().unwrap();
    assert_eq!(calls.len(), 1, "expected exactly one LLM synthesis call");
    assert!(
        !calls[0].contains("SECRET_BODY_ACME_DO_NOT_LEAK")
            && !calls[0].contains("SECRET_JOURNAL_BODY")
            && !calls[0].contains("Acme Corp"),
        "schema-only --propose prompt must never include note bodies or titles:\n{}",
        calls[0]
    );
    assert!(calls[0].contains("Company"), "{}", calls[0]);
    assert!(calls[0].contains("company_id"), "{}", calls[0]);

    let yaml = fs::read_to_string(vault.root().join("proposed.yaml")).unwrap();
    let ont = Ontology::parse(&yaml).unwrap();
    assert_eq!(
        ont.classes["Company"].description,
        "A commercial organization tracked in the vault."
    );
    assert_eq!(
        ont.relations["company_id"].disjoint_with,
        vec!["contradicts".to_string()]
    );
}

#[test]
fn ontology_health_reports_coverage_reviews_cycles_disjoints_and_staleness() {
    let vault = Fixture::bare(FakePath::empty());
    vault.write(
        ".kbx/ontology.yaml",
        r#"version: 2
classes:
  Concept:   {description: "A concept."}
  Decision:  {description: "A decision."}
  Procedure: {description: "A procedure."}
  Note:      {description: "Default note."}
relations:
  part_of:     {inverse: has_part, domain: [any], range: [any], weight: 1.0, direction: from_model, acyclic: true, disjoint_with: [contradicts]}
  depends_on:  {inverse: required_by, domain: [any], range: [any], weight: 0.9, acyclic: true}
  supersedes:  {inverse: superseded_by, domain: [Decision], range: [Decision], weight: 0.8, exclusive: true, acyclic: true}
  contradicts: {inverse: contradicts, domain: [any], range: [any], weight: 0.7, symmetric: true}
  see_also:    {inverse: see_also, domain: [any], range: [any], weight: 0.3, symmetric: true}
judge:
  vocabulary: [part_of, depends_on, supersedes, contradicts, see_also, none]
  direction: from_schema
"#,
    );
    vault.write(
        "notes/hub.md",
        "---\nid: hub\ntitle: Untyped Hub\npart_of: [\"[[c1]]\"]\ncontradicts: [\"[[c1]]\"]\n---\nHub.\n",
    );
    vault.write(
        "notes/c1.md",
        "---\nid: c1\ntype: Concept\ntitle: Cycle One\npart_of: [\"[[hub]]\"]\n---\nCycle.\n",
    );
    vault.write(
        "notes/old_dec.md",
        "---\nid: old-dec\ntype: Decision\ntitle: Old\n---\nOld.\n",
    );
    vault.write(
        "notes/new_dec.md",
        "---\nid: new-dec\ntype: Decision\ntitle: New\nsupersedes: [\"[[old-dec]]\"]\n---\nNew.\n",
    );
    vault.write(
        "notes/proc.md",
        "---\nid: proc-1\ntype: Procedure\ntitle: Runbook\ndepends_on: [\"[[old-dec]]\"]\n---\nUses old.\n",
    );
    vault.write(
        "notes/mystery.md",
        "---\nid: myst\ntype: alien_widget\ntitle: Mystery\n---\nUnknown type.\n",
    );
    vault.ok(&["init"]);
    vault.ok(&["index"]);

    // Seed review & verdict history to verify accept/edit rate reporting.
    let db = Connection::open(vault.root().join(".kbx/graph.sqlite")).unwrap();
    db.execute(
        "INSERT INTO candidates (cid, src, dst, score, created_at) VALUES ('cid1', 'proc-1', 'c1', 0.8, 1)",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO verdicts (cid, backend, model, prompt_hash, verdict, rel, confidence, rationale, created_at)
         VALUES ('cid1', 'ollama', 'qwen3:8b', 'h', 'accept', 'see_also', 0.8, 'r', 1)",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO reviews (src, dst, rel, decision, strikes, decided_at)
         VALUES ('proc-1', 'c1', 'depends_on', 'accept', 0, 2)",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO reviews (src, dst, rel, decision, strikes, decided_at)
         VALUES ('hub', 'new-dec', 'see_also', 'reject', 1, 2)",
        [],
    )
    .unwrap();
    drop(db);

    let text = vault.ok(&["ontology", "health"]);
    assert!(
        text.contains("class coverage: 4/6 typed notes (66.7%)"),
        "{text}"
    );
    assert!(text.contains("alien_widget: 1"), "{text}");
    assert!(text.contains("acyclic violations: 1"), "{text}");
    assert!(text.contains("disjoint violations: 1"), "{text}");
    assert!(
        text.contains("superseded-dependency staleness: 1"),
        "{text}"
    );
    assert!(
        text.contains("proc-1 -depends_on-> old-dec (superseded by new-dec)"),
        "{text}"
    );

    let json_text = vault.ok(&["ontology", "health", "--format", "json"]);
    let parsed: Value = serde_json::from_str(&json_text).unwrap();
    assert_eq!(parsed["total_notes"], 6);
    assert_eq!(parsed["unknown_class_notes"], 1);
    assert_eq!(parsed["cycles"].as_array().unwrap().len(), 1);
    assert_eq!(parsed["disjoint_violations"].as_array().unwrap().len(), 1);
    assert_eq!(parsed["stale_dependencies"].as_array().unwrap().len(), 1);
    let rev_stats = parsed["review_stats"].as_array().unwrap();
    let dep_stat = rev_stats
        .iter()
        .find(|s| s["relation"] == "depends_on")
        .unwrap();
    assert_eq!(dep_stat["accepts"], 1);
    assert_eq!(dep_stat["edited_accepts"], 1);
}

#[test]
fn ontology_diff_previews_class_edge_and_scoped_verdict_impact() {
    let vault = secret_vault();
    let db = Connection::open(vault.root().join(".kbx/graph.sqlite")).unwrap();
    db.execute(
        "INSERT INTO candidates (cid, src, dst, score, created_at) VALUES ('c_dec', 'dec-1', 'dec-2', 0.9, 1)",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO candidates (cid, src, dst, score, created_at) VALUES ('c_co', 'company-acme', 'company-globex', 0.9, 1)",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO verdicts (cid, backend, model, prompt_hash, verdict, rel, confidence, rationale, created_at)
         VALUES ('c_dec', 'claude-cli', 'haiku', 'h', 'accept', 'supersedes', 0.9, 'r', 1)",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO verdicts (cid, backend, model, prompt_hash, verdict, rel, confidence, rationale, created_at)
         VALUES ('c_co', 'claude-cli', 'haiku', 'h', 'accept', 'see_also', 0.9, 'r', 1)",
        [],
    )
    .unwrap();
    drop(db);

    // Candidate ontology adds `Company` (doesn't touch `Decision` or relations admitting `(Decision, Decision)`).
    let current_yaml = fs::read_to_string(vault.root().join(".kbx/ontology.yaml")).unwrap();
    let candidate_yaml = current_yaml.replace(
        "  Note:      {description: \"A note that doesn't say what it is.\"}",
        "  Note:      {description: \"A note that doesn't say what it is.\"}\n  Company:   {description: \"A company.\", extends: Entity}",
    );
    let candidate_path = vault.root().join("next-ontology.yaml");
    fs::write(&candidate_path, candidate_yaml).unwrap();

    let json_text = vault.ok(&[
        "ontology",
        "diff",
        candidate_path.to_str().unwrap(),
        "--format",
        "json",
    ]);
    let diff: Value = serde_json::from_str(&json_text).unwrap();
    assert_eq!(diff["added_classes"], json!(["Company"]));
    assert_eq!(diff["notes_gained_known_class"], 2);
    // `(dec-1, dec-2)` is unaffected -> preserved! `(company-acme, company-globex)` gained `Company` -> invalidated!
    assert_eq!(diff["verdicts_preserved"], 1);
    assert_eq!(diff["verdicts_invalidated"], 1);
}

//! `kbx train-classifier`: train a compact local logistic-regression judge
//! from exported review decisions (`kbx export reviews --jsonl`) or `.kbx/graph.sqlite`.

use std::collections::BTreeMap;
use std::env;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use kbx_core::{Graph, IndexState, NONE, Ontology, Project, cid, excerpt_of, index_state, ordered};
use kbx_judge::{
    CandidateView, DEFAULT_L2, DEFAULT_MIN_CONFIDENCE, NoteView, TrainingExample, cosine_between,
    load_note_vectors, train_classifier, why_proposed,
};
use serde::Deserialize;

pub struct Options {
    pub input: Option<PathBuf>,
    pub output: Option<PathBuf>,
    pub min_confidence: f64,
    pub l2: f64,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            input: None,
            output: None,
            min_confidence: DEFAULT_MIN_CONFIDENCE,
            l2: DEFAULT_L2,
        }
    }
}

#[derive(Deserialize)]
struct ReviewLine {
    src: String,
    dst: String,
    rel: Option<String>,
    decision: Option<String>,
    decided_at: Option<i64>,
    #[serde(default)]
    generators: Vec<String>,
}

struct LabeledPair {
    src: String,
    dst: String,
    label: String,
    generators: Vec<String>,
}

pub fn run(options: Options) -> Result<ExitCode, Box<dyn Error>> {
    let project = Project::discover(&env::current_dir()?)?;
    let yaml = fs::read_to_string(&project.ontology)
        .map_err(|e| format!("{}: {e}", project.ontology.display()))?;
    let ontology = Ontology::parse(&yaml)?;
    if !project.graph.is_file() {
        return Err("the vault has no index yet; run `kbx index`".into());
    }
    let graph = Graph::open_read_only(&project.graph)?;
    if index_state(&graph, &yaml, &project.config.type_defaults())? == IndexState::Unbuilt {
        return Err("the vault has no index yet; run `kbx index`".into());
    }

    let pairs = match &options.input {
        Some(path) => load_jsonl(path, &ontology)?,
        None => load_from_graph(&graph, &ontology)?,
    };
    if pairs.is_empty() {
        return Err("no accept/reject review decisions found to train on".into());
    }

    let vectors = load_note_vectors(&project.vault, &graph);
    let mut examples = Vec::new();
    let mut skipped = 0usize;
    for pair in pairs {
        let Some(src_node) = graph.node(&pair.src)? else {
            skipped += 1;
            continue;
        };
        let Some(dst_node) = graph.node(&pair.dst)? else {
            skipped += 1;
            continue;
        };
        let src_excerpt = excerpt_of(&graph, &project.vault, &pair.src, None)
            .ok()
            .flatten()
            .unwrap_or_default();
        let dst_excerpt = excerpt_of(&graph, &project.vault, &pair.dst, None)
            .ok()
            .flatten()
            .unwrap_or_default();
        let pair_cid = cid(&pair.src, &pair.dst);
        let why = lookup_why(&graph, &pair_cid, &pair.generators)?;
        let cosine = cosine_between(&vectors, &pair.src, &pair.dst);
        examples.push(TrainingExample {
            view: CandidateView {
                cid: pair_cid,
                src: NoteView {
                    id: src_node.id,
                    class: src_node.class,
                    title: src_node.title,
                    excerpt: src_excerpt,
                },
                dst: NoteView {
                    id: dst_node.id,
                    class: dst_node.class,
                    title: dst_node.title,
                    excerpt: dst_excerpt,
                },
                why_proposed: why,
            },
            label: pair.label,
            cosine,
        });
    }

    let dest = options
        .output
        .unwrap_or_else(|| project.ontology.with_file_name("classifier.json"));
    let model_name = dest
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("classifier")
        .to_string();

    let (model, metrics) =
        train_classifier(&examples, &model_name, options.l2, options.min_confidence)?;
    model.save(&dest)?;

    let display_dest = dest.strip_prefix(&project.vault).unwrap_or(&dest);
    println!(
        "trained local classifier on {} pairs ({} labels, {} features){}",
        metrics.examples,
        metrics.labels,
        metrics.features,
        if skipped > 0 {
            format!(", skipped {skipped} missing notes")
        } else {
            String::new()
        }
    );
    print!("accuracy: {:.1}% train", metrics.train_accuracy * 100.0);
    if let Some(loo) = metrics.loo_accuracy {
        print!(", {:.1}% leave-one-out", loo * 100.0);
    }
    println!();
    println!("wrote {}", display_dest.display());
    println!("enable in .kbx/kbx.toml:");
    println!("  [judge]");
    println!(
        "  order = [\"classifier\", \"agy-cli\", \"claude-cli\", \"codex-cli\", \"ollama\", \"llama-server\"]"
    );
    println!("  [judge.classifier]");
    println!("  model = \"{}\"", display_dest.display());
    println!("  min_confidence = {:.2}", options.min_confidence);
    Ok(ExitCode::SUCCESS)
}

fn load_jsonl(path: &Path, ontology: &Ontology) -> Result<Vec<LabeledPair>, Box<dyn Error>> {
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut latest: BTreeMap<String, (Option<i64>, u8, Option<LabeledPair>)> = BTreeMap::new();
    for (idx, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let row: ReviewLine =
            serde_json::from_str(line).map_err(|e| format!("line {}: {e}", idx + 1))?;
        let (rank, label) = match row.decision.as_deref() {
            Some("accept") => {
                let raw_rel = row.rel.as_deref().unwrap_or(NONE);
                let canon = ontology
                    .lookup(raw_rel)
                    .map(|k| k.name.to_string())
                    .unwrap_or_else(|| raw_rel.to_string());
                (2u8, Some(canon))
            }
            Some("reject") => (1u8, Some(NONE.to_string())),
            Some("defer") | None => (0u8, None),
            Some(other) => {
                return Err(format!("line {}: unknown decision `{other}`", idx + 1).into());
            }
        };
        let (a, b) = ordered(&row.src, &row.dst);
        let key = cid(&a, &b);
        let item = label.map(|lbl| LabeledPair {
            src: row.src,
            dst: row.dst,
            label: lbl,
            generators: row.generators,
        });
        match latest.get(&key) {
            Some(held) if (held.0, held.1) > (row.decided_at, rank) => {}
            _ => {
                latest.insert(key, (row.decided_at, rank, item));
            }
        }
    }
    Ok(latest.into_values().filter_map(|(_, _, p)| p).collect())
}

fn load_from_graph(g: &Graph, ontology: &Ontology) -> Result<Vec<LabeledPair>, Box<dyn Error>> {
    let mut stmt = g.connection().prepare(
        "SELECT src, dst, rel, decision, decided_at FROM reviews ORDER BY decided_at, rowid",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, Option<i64>>(4)?,
        ))
    })?;
    let mut latest: BTreeMap<String, (Option<i64>, u8, Option<LabeledPair>)> = BTreeMap::new();
    for row in rows {
        let (src, dst, rel, decision, decided_at) = row?;
        let (rank, label) = match decision.as_str() {
            "accept" => {
                let canon = ontology
                    .lookup(&rel)
                    .map(|k| k.name.to_string())
                    .unwrap_or(rel);
                (2u8, Some(canon))
            }
            "reject" => (1u8, Some(NONE.to_string())),
            _ => (0u8, None),
        };
        let (a, b) = ordered(&src, &dst);
        let key = cid(&a, &b);
        let item = label.map(|lbl| LabeledPair {
            src,
            dst,
            label: lbl,
            generators: Vec::new(),
        });
        match latest.get(&key) {
            Some(held) if (held.0, held.1) > (decided_at, rank) => {}
            _ => {
                latest.insert(key, (decided_at, rank, item));
            }
        }
    }
    Ok(latest.into_values().filter_map(|(_, _, p)| p).collect())
}

fn lookup_why(
    g: &Graph,
    pair_cid: &str,
    fallback_generators: &[String],
) -> rusqlite::Result<Vec<String>> {
    let mut stmt = g
        .connection()
        .prepare("SELECT features FROM candidates WHERE cid = ?")?;
    let mut rows = stmt.query([pair_cid])?;
    if let Some(row) = rows.next()?
        && let Ok(Some(json_str)) = row.get::<_, Option<String>>(0)
        && let Ok(serde_json::Value::Object(map)) = serde_json::from_str(&json_str)
    {
        let proposal = kbx_gen::Proposal {
            cid: pair_cid.to_string(),
            src: String::new(),
            dst: String::new(),
            generators: Vec::new(),
            features: map,
            score: 0.0,
            src_section: None,
            dst_section: None,
        };
        let why = why_proposed(&proposal);
        if !why.is_empty() {
            return Ok(why);
        }
    }
    Ok(fallback_generators.to_vec())
}

//! `kbx ontology`: infer, inspect health, and diff ontology schemas.

use std::env;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Subcommand, ValueEnum};
use kbx_core::{
    Graph, Ontology, OntologyDiff, OntologyHealth, Project, diff_ontologies, infer_ontology,
    ontology_health, write_atomic,
};
use kbx_judge::{
    Judge as Backend, JudgeId, SYSTEM_PROMPT, backend, backends, first_ready, pair_prompt_hash,
    propose_ontology,
};
use tokio::runtime;

use crate::suggest::Judge;

/// Subcommands under `kbx ontology`.
#[derive(Subcommand)]
pub enum OntologyCommand {
    /// Infer a valid v2 ontology from the vault's actual types and frontmatter
    /// keys (offline by default; add `--propose` for a single schema-summary
    /// LLM refinement call with zero note bodies).
    Infer {
        /// Minimum number of notes required to promote a discovered class or key.
        #[arg(long)]
        min_count: Option<usize>,
        /// Refine the deterministic draft with one LLM call over compact schema
        /// stats (never note bodies or titles).
        #[arg(long)]
        propose: bool,
        /// Which judge backend to use with `--propose`.
        #[arg(long, value_enum, default_value_t = Judge::Auto)]
        judge: Judge,
        /// Apply the inferred ontology directly to `.kbx/ontology.yaml`.
        #[arg(long)]
        apply: bool,
        /// Where to write the inferred draft when `--apply` is not set.
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Report ontology class coverage, untyped hubs, review accept/edit rates,
    /// cycle/disjoint violations, and superseded-dependency staleness.
    Health {
        /// Output format.
        #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
        format: OutputFormat,
    },
    /// Preview the impact of switching `.kbx/ontology.yaml` to another file:
    /// added/removed/changed classes & relations, impacted notes/edges, and
    /// preserved vs invalidated cached verdicts.
    Diff {
        /// Path to the candidate ontology YAML file.
        file: PathBuf,
        /// Output format.
        #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
        format: OutputFormat,
    },
}

#[derive(Clone, Copy, ValueEnum)]
pub enum OutputFormat {
    Text,
    Json,
}

pub fn run(command: OntologyCommand) -> Result<ExitCode, Box<dyn Error>> {
    let project = Project::discover(&env::current_dir()?)?;
    match command {
        OntologyCommand::Infer {
            min_count,
            propose,
            judge,
            apply,
            output,
        } => run_infer(&project, min_count, propose, judge, apply, output),
        OntologyCommand::Health { format } => run_health(&project, format),
        OntologyCommand::Diff { file, format } => run_diff(&project, &file, format),
    }
}

fn run_infer(
    project: &Project,
    min_count: Option<usize>,
    propose: bool,
    judge_choice: Judge,
    apply: bool,
    output: Option<PathBuf>,
) -> Result<ExitCode, Box<dyn Error>> {
    let exclusions = project.exclusions()?;
    let defaults = project.config.type_defaults();
    let inferred = infer_ontology(&project.vault, &exclusions, &defaults, min_count)?;

    let (final_ont, final_yaml) = if propose {
        let chosen = pick_backend(project, judge_choice)?;
        let rt = runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        rt.block_on(propose_ontology(
            chosen.as_ref(),
            &inferred.ontology,
            &inferred.summary,
        ))?
    } else {
        (inferred.ontology, inferred.yaml)
    };

    let current_yaml = fs::read_to_string(&project.ontology).ok();
    let current_ont = current_yaml
        .as_deref()
        .and_then(|y| Ontology::parse(y).ok());
    let graph = project
        .graph
        .is_file()
        .then(|| Graph::open_read_only(&project.graph).ok())
        .flatten();

    let dest = if apply {
        project.ontology.clone()
    } else {
        output.unwrap_or_else(|| project.ontology.with_file_name("ontology.proposed.yaml"))
    };
    let backup = if apply && dest.exists() {
        let bak = dest.with_file_name("ontology.yaml.bak");
        let prev = fs::read(&dest)?;
        write_ontology_file(&bak, &prev)?;
        Some(bak)
    } else {
        None
    };
    write_ontology_file(&dest, final_yaml.as_bytes())?;

    let display_dest = dest.strip_prefix(&project.vault).unwrap_or(&dest).display();
    println!(
        "inferred {} classes and {} relations from {} notes (min_count={})",
        final_ont.classes.len(),
        final_ont.relations.len(),
        inferred.summary.total_notes,
        inferred.min_count
    );
    if let Some(bak) = backup {
        let display_bak = bak.strip_prefix(&project.vault).unwrap_or(&bak).display();
        println!("backed up previous ontology to {display_bak}");
    }
    if apply {
        println!("applied to {display_dest}");
    } else {
        println!("wrote draft to {display_dest}; review it or pass `--apply`");
    }
    if let Some(current) = &current_ont {
        let diff = diff_ontologies(current, &final_ont, graph.as_ref(), |ont, sc, dc| {
            pair_prompt_hash(SYSTEM_PROMPT, ont, sc, dc)
        })?;
        print_diff_text(&diff);
    }
    Ok(ExitCode::SUCCESS)
}

fn write_ontology_file(dest: &Path, bytes: &[u8]) -> Result<(), Box<dyn Error>> {
    if dest.exists() {
        write_atomic(dest, bytes)?;
        return Ok(());
    }
    if let Some(parent) = dest.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    fs::write(dest, bytes)?;
    Ok(())
}

fn pick_backend(project: &Project, choice: Judge) -> Result<Box<dyn Backend>, Box<dyn Error>> {
    let vault = Some(project.vault.as_path());
    let named = match choice {
        Judge::None => {
            return Err("`--propose` requires a judge backend; drop `--judge none`".into());
        }
        Judge::Auto => None,
        Judge::AgyCli => Some(JudgeId::AgyCli),
        Judge::ClaudeCli => Some(JudgeId::ClaudeCli),
        Judge::CodexCli => Some(JudgeId::CodexCli),
        Judge::Ollama => Some(JudgeId::Ollama),
        Judge::LlamaServer => Some(JudgeId::LlamaServer),
        Judge::Classifier => {
            return Err(
                "`--propose` requires an LLM backend; `classifier` cannot synthesize ontology YAML"
                    .into(),
            );
        }
    };
    let candidates: Vec<Box<dyn Backend>> = match named {
        Some(id) => vec![backend(id, &project.config.judge, vault)],
        None => backends(&project.config.judge, vault),
    };
    let rt = runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let selection = rt.block_on(first_ready(candidates, None));
    selection
        .chosen
        .ok_or_else(|| "no judge backend is ready for `--propose`".into())
}

fn run_health(project: &Project, format: OutputFormat) -> Result<ExitCode, Box<dyn Error>> {
    let yaml = fs::read_to_string(&project.ontology)
        .map_err(|e| format!("{}: {e}", project.ontology.display()))?;
    let ontology = Ontology::parse(&yaml)?;
    if !project.graph.is_file() {
        return Err("the vault has no index yet; run `kbx index`".into());
    }
    let graph = Graph::open_read_only(&project.graph)?;
    let health = ontology_health(&graph, &ontology)?;
    match format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(&health)?);
        }
        OutputFormat::Text => print_health_text(&health),
    }
    Ok(ExitCode::SUCCESS)
}

fn run_diff(
    project: &Project,
    candidate_path: &Path,
    format: OutputFormat,
) -> Result<ExitCode, Box<dyn Error>> {
    let current_yaml = fs::read_to_string(&project.ontology)
        .map_err(|e| format!("{}: {e}", project.ontology.display()))?;
    let current = Ontology::parse(&current_yaml)?;
    let proposed_yaml = fs::read_to_string(candidate_path)
        .map_err(|e| format!("{}: {e}", candidate_path.display()))?;
    let proposed = Ontology::parse(&proposed_yaml)?;
    let graph = project
        .graph
        .is_file()
        .then(|| Graph::open_read_only(&project.graph).ok())
        .flatten();
    let diff = diff_ontologies(&current, &proposed, graph.as_ref(), |ont, sc, dc| {
        pair_prompt_hash(SYSTEM_PROMPT, ont, sc, dc)
    })?;
    match format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(&diff)?);
        }
        OutputFormat::Text => print_diff_text(&diff),
    }
    Ok(ExitCode::SUCCESS)
}

fn print_health_text(health: &OntologyHealth) {
    let typed = health
        .known_class_notes
        .saturating_sub(health.default_note_class_count);
    println!(
        "class coverage: {typed}/{} typed notes ({:.1}%), {} default Note, {} unknown",
        health.total_notes,
        health.coverage_pct,
        health.default_note_class_count,
        health.unknown_class_notes
    );
    if !health.unknown_classes.is_empty() {
        println!("unknown classes:");
        for (class, count) in health.unknown_classes.iter().take(15) {
            println!("  {class}: {count}");
        }
    }
    if !health.untyped_hubs.is_empty() {
        println!("top untyped hubs:");
        for hub in &health.untyped_hubs {
            println!(
                "  {} ({}, degree {}): {}",
                hub.id, hub.class, hub.degree, hub.title
            );
        }
    }
    if !health.dead_relations.is_empty() {
        println!("unused relations: {}", health.dead_relations.join(", "));
    }
    if !health.review_stats.is_empty() {
        println!("review stats:");
        for stat in &health.review_stats {
            println!(
                "  {}: {} accepted, {} rejected, {} deferred (accept {:.0}%, edit {:.0}%)",
                stat.relation,
                stat.accepts,
                stat.rejects,
                stat.defers,
                stat.accept_rate * 100.0,
                stat.edit_rate * 100.0
            );
        }
    }
    println!("acyclic violations: {}", health.cycles.len());
    for cycle in &health.cycles {
        println!("  {}: {}", cycle.relation, cycle.path.join(" -> "));
    }
    println!("disjoint violations: {}", health.disjoint_violations.len());
    for v in &health.disjoint_violations {
        println!("  {} <-> {}: {} vs {}", v.src, v.dst, v.rel_a, v.rel_b);
    }
    println!(
        "superseded-dependency staleness: {}",
        health.stale_dependencies.len()
    );
    for stale in &health.stale_dependencies {
        println!(
            "  {} -{}-> {} (superseded by {})",
            stale.note, stale.relation, stale.target, stale.superseded_by
        );
    }
}

fn print_diff_text(diff: &OntologyDiff) {
    if !diff.added_classes.is_empty() {
        println!("+ classes: {}", diff.added_classes.join(", "));
    }
    if !diff.removed_classes.is_empty() {
        println!("- classes: {}", diff.removed_classes.join(", "));
    }
    if !diff.changed_classes.is_empty() {
        println!("~ classes: {}", diff.changed_classes.join(", "));
    }
    if !diff.added_relations.is_empty() {
        println!("+ relations: {}", diff.added_relations.join(", "));
    }
    if !diff.removed_relations.is_empty() {
        println!("- relations: {}", diff.removed_relations.join(", "));
    }
    if !diff.changed_relations.is_empty() {
        println!("~ relations: {}", diff.changed_relations.join(", "));
    }
    println!(
        "notes impact: +{} newly recognized, -{} newly unknown, {} retyped",
        diff.notes_gained_known_class, diff.notes_lost_known_class, diff.notes_retyped
    );
    println!(
        "edges impact: {} lost relation, {} domain/range invalid",
        diff.edges_lost_relation, diff.edges_domain_range_invalid
    );
    println!(
        "verdicts impact: {} preserved, {} invalidated",
        diff.verdicts_preserved, diff.verdicts_invalidated
    );
}

//! `kbx doctor`: one row per check. A failed check doesn't stop the others.

use std::env;
use std::error::Error;
use std::fmt;
use std::path::Path;
use std::process::ExitCode;

use kbx_core::{
    ConfigError, Graph, IndexState, JudgeConfig, Ontology, Project, Search, count_note_files,
    gitignore_counts, index_state,
};
use kbx_gen::MODEL;
use kbx_judge::{Availability, JudgeId, backend_in_state};
use sysinfo::System;
use tokio::runtime;

use crate::{emptied, plural, qmd};

const GIB: f64 = (1u64 << 30) as f64;

/// Classes the `types` row names before it says how many more there are.
const SHOWN_CLASSES: usize = 5;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Status {
    Ok,
    /// Worth acting on, but nothing is broken.
    Warn,
    Fail,
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad(match self {
            Status::Ok => "ok",
            Status::Warn => "warn",
            Status::Fail => "fail",
        })
    }
}

type Check = (Status, String);

pub fn run(fix: bool) -> Result<ExitCode, Box<dyn Error>> {
    let mut healthy = true;
    let mut report = |name: &str, (status, detail): Check| {
        println!("{name:<14}{status:<5}{detail}");
        healthy &= status != Status::Fail;
    };

    let mut found = Project::discover_with(&env::current_dir()?, &crate::project_overrides());
    let config = found.as_mut().ok().map(|p| check_config(p, fix));
    match &found {
        Ok(project) => {
            report("vault", (Status::Ok, project.vault.display().to_string()));
            if let Some(cluster) = &project.cluster {
                report("cluster", (Status::Ok, cluster.clone()));
            }
            report("config", config.unwrap_or((Status::Ok, String::new())));
            report("write", check_write(project));
            let yaml = project.read_ontology_or_default().ok();
            let ontology = check_ontology(project, yaml.as_deref());
            // Staleness means nothing against a file `kbx index` would refuse.
            let usable = yaml.as_deref().filter(|_| ontology.0 == Status::Ok);
            let index = check_index(project, usable);
            let types = usable.map(|yaml| check_types(project, yaml));
            report("ontology", ontology);
            report("exclude", check_exclude(project));
            if let Some(gitignore) = check_gitignore(project) {
                report("gitignore", gitignore);
            }
            for line in project
                .exclusions()
                .map_or(Vec::new(), |e| emptied::lines(project, &e))
            {
                report("left out", (Status::Warn, line));
            }
            report("index", index);
            if let Some(types) = types {
                report("types", types);
            }
        }
        Err(error @ ConfigError::NotInitialised) => {
            report("vault", (Status::Warn, error.to_string()));
        }
        Err(error) => report("vault", (Status::Fail, error.to_string())),
    }
    report("ram", check_ram());

    let project = found.as_ref().ok();
    let default = JudgeConfig::default();
    let config = project.map_or(&default, |project| &project.config.judge);
    let vault = project.map(|project| project.vault.as_path());
    let state_dir = project.map(|project| project.state_dir.as_path());
    for (name, check) in check_judges(config, vault, state_dir)? {
        report(&name, check);
    }

    // Last, so that its report is the end of the output. Only a vault on QMD
    // has anything to do with qmd: it's Node, and nothing else needs it.
    let backend = found
        .as_ref()
        .map_or(Search::Builtin, |p| p.config.backend());
    report("search", check_search(found.as_ref().ok(), backend));
    if backend == Search::Qmd {
        match qmd::ensure() {
            Ok(path) => {
                report("qmd", (Status::Ok, path.display().to_string()));
                if let Ok(project) = &mut found {
                    let changes = match fix {
                        true => qmd::set_up_collections(project),
                        false => qmd::collection_changes(project),
                    };
                    report("collections", check_collections(project, &changes, fix));
                    let changes = changes.unwrap_or_default();
                    if let Some(warning) = changes.mask_warning() {
                        report("masks", (Status::Warn, warning));
                    }
                    for (name, error) in &changes.failed {
                        eprintln!("error: collection {name}: {error}");
                    }
                }
            }
            Err(error) => {
                report("qmd", (Status::Fail, "not installed".to_string()));
                eprintln!("error: {error}");
            }
        }
    }

    Ok(if healthy {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// The config file belongs in `.kbx/`. One at the root works, but it's the only
/// thing kbx would have added to the vault's root.
fn check_config(project: &mut Project, fix: bool) -> Check {
    let file = project.config_file.display().to_string();
    if !project.config_at_root() {
        return (Status::Ok, file);
    }
    if !fix {
        let detail = format!("{file} is at the vault root; `kbx doctor --fix` moves it to .kbx/");
        return (Status::Warn, detail);
    }
    match project.move_config() {
        Ok(path) => (Status::Ok, format!("moved to {}", path.display())),
        Err(error) => (Status::Fail, error.to_string()),
    }
}

/// Whether kbx writes to notes, so a user can see it won't without reading
/// kbx.toml. Either way is a choice, so neither is a warning.
fn check_write(project: &Project) -> Check {
    let detail = match project.config.write.frontmatter {
        false => "frontmatter off: kbx won't edit your notes; accepted relations stay in .kbx/",
        true => {
            "frontmatter on: accepted relations are written into notes ([write] frontmatter = true)"
        }
    };
    (Status::Ok, detail.to_string())
}

fn check_ontology(project: &Project, yaml: Option<&str>) -> Check {
    let path = project.ontology.display();
    let Some(yaml) = yaml else {
        return (Status::Fail, format!("{path} can't be read"));
    };
    match Ontology::parse(yaml) {
        Ok(ontology) => {
            let (classes, relations) = (ontology.classes.len(), ontology.relations.len());
            let detail = format!("{path}: {classes} classes, {relations} relations");
            (Status::Ok, detail)
        }
        Err(error) => (Status::Fail, format!("{path}: {error}")),
    }
}

fn check_index(project: &Project, ontology: Option<&str>) -> Check {
    if !project.graph.is_file() {
        return (Status::Warn, "not built; run `kbx index`".to_string());
    }
    let read = Graph::open(&project.graph).and_then(|graph| {
        let defaults = project.config.type_defaults();
        let state = ontology.map(|yaml| index_state(&graph, yaml, &defaults));
        Ok((graph.stats()?, state.transpose()?))
    });
    let (stats, state) = match read {
        Ok(found) => found,
        Err(error) => {
            return (
                Status::Fail,
                format!("{}: {error}", project.graph.display()),
            );
        }
    };
    let counts = format!(
        "{} notes, {} edges, {} sections, {} hidden links",
        stats.nodes, stats.edges, stats.sections, stats.hidden
    );
    match state {
        Some(IndexState::Unbuilt) => (Status::Warn, "not built; run `kbx index`".to_string()),
        Some(IndexState::Stale) => (Status::Warn, format!("{counts}; stale, run `kbx index`")),
        Some(IndexState::Current) | None if stats.nodes == 0 => empty_index(project, counts),
        Some(IndexState::Current) | None => (Status::Ok, counts),
    }
}

/// Whether `exclude` says what it's taken to say. A scope that's excluded is
/// no scope, and a file with no list has the defaults, which it doesn't show.
fn check_exclude(project: &Project) -> Check {
    let exclusions = match project.exclusions() {
        Ok(exclusions) => exclusions,
        Err(error) => return (Status::Fail, error.to_string()),
    };
    let barred = project.config.scopes.iter();
    let barred: Vec<&str> = barred
        .filter(|scope| exclusions.why(scope, true).is_some())
        .map(String::as_str)
        .collect();
    let mut notes = Vec::new();
    if project.config.exclude.is_none() {
        let defaults = project.config.exclude().join(", ");
        notes.push(format!(
            "kbx.toml has no `exclude`, so the defaults apply: {defaults}"
        ));
    }
    if !barred.is_empty() {
        let scopes = barred.join(", ");
        notes.push(format!("excluded, so left out: scope {scopes}"));
    }
    if notes.is_empty() {
        let count = project.config.exclude().len();
        return (
            Status::Ok,
            format!("{count} patterns, and .gitignore files"),
        );
    }
    (Status::Warn, notes.join("; "))
}

/// What `.gitignore` files cost the vault and what `include` wins back, which
/// says what a change to `include` would do before a run. Nothing if the rule
/// can't be read, as the `exclude` row says.
fn check_gitignore(project: &Project) -> Option<Check> {
    let exclusions = project.exclusions().ok()?;
    let counts = gitignore_counts(&project.vault, &exclusions);
    let removed = plural(counts.removed, "markdown file");
    let detail = format!(
        ".gitignore files remove {removed}; `include` brings back {}",
        counts.restored
    );
    let idle = !project.config.include.is_empty() && counts.restored == 0;
    Some((if idle { Status::Warn } else { Status::Ok }, detail))
}

/// Says what `ontology.yaml` needs for the classes notes are given: a note of
/// a class it lacks is `type.unknown` in `kbx lint`. Those are the classes
/// `default_type` gives, and what the index found in notes' own `type` keys.
fn check_types(project: &Project, yaml: &str) -> Check {
    let Ok(ontology) = Ontology::parse(yaml) else {
        return (Status::Ok, "nothing to check".to_string());
    };
    let known = |class: &str| ontology.resolve_class(class).is_some();
    let defaults = project.config.type_defaults();
    let path = project.ontology.display();
    let missing: Vec<&str> = defaults
        .classes()
        .into_iter()
        .filter(|class| !known(class))
        .collect();
    if let Some(class) = missing.first() {
        let detail = format!(
            "`default_type` gives {}, not a class in {path}; add `{class}: {{description: \"…\"}}` \
             under `classes`, or change `default_type` in kbx.toml",
            quoted(&missing)
        );
        return (Status::Warn, detail);
    }
    let counts = Graph::open_read_only(&project.graph).and_then(|graph| graph.class_counts());
    let unknown: Vec<(String, i64)> = counts
        .unwrap_or_default()
        .into_iter()
        .filter(|(class, _)| !known(class))
        .collect();
    if unknown.is_empty() {
        return (Status::Ok, format!("every note's class is in {path}"));
    }
    let shown = unknown.iter().take(SHOWN_CLASSES);
    let shown: Vec<String> = shown.map(|(class, n)| format!("`{class}` ({n})")).collect();
    let more = match unknown.len().saturating_sub(SHOWN_CLASSES) {
        0 => String::new(),
        rest => format!(" and {rest} more"),
    };
    let detail = format!(
        "{}{more} are in notes but not in {path}; add them under `classes`",
        shown.join(", ")
    );
    (Status::Warn, detail)
}

fn quoted(classes: &[&str]) -> String {
    let quoted: Vec<String> = classes.iter().map(|class| format!("`{class}`")).collect();
    quoted.join(", ")
}

/// An index with no notes is right only for a vault with no markdown. Excluded
/// files count, as `kbx index` fails on a vault of nothing else.
fn empty_index(project: &Project, counts: String) -> Check {
    match count_note_files(&project.vault) {
        0 => (Status::Ok, counts),
        files => {
            let found = plural(files, "markdown file");
            let why = "run `kbx index` to see why nothing was stored";
            (
                Status::Warn,
                format!("{counts}; the vault has {found}, {why}"),
            )
        }
    }
}

/// A row per backend, whatever is chosen and whether or not `judge.order` has
/// it, then the one that would be chosen.
fn check_judges(
    config: &JudgeConfig,
    vault: Option<&Path>,
    state_dir: Option<&Path>,
) -> Result<Vec<(String, Check)>, Box<dyn Error>> {
    let runtime = runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let order: Vec<JudgeId> = config
        .order
        .iter()
        .filter_map(|name| JudgeId::parse(name))
        .collect();
    let mut rest: Vec<JudgeId> = JudgeId::ALL
        .into_iter()
        .filter(|id| !order.contains(id))
        .collect();
    // Show `classifier` only when a model is configured or listed in `[judge].order`.
    if config.classifier.model.is_some() && !order.contains(&JudgeId::Classifier) {
        rest.push(JudgeId::Classifier);
    }
    let mut rows = Vec::new();
    let mut chosen = None;
    let mut fallback = None;
    for id in order.iter().copied().chain(rest) {
        let backend = backend_in_state(id, config, vault, state_dir);
        let availability = runtime.block_on(backend.available());
        let ready = availability == Availability::Ready;
        let status = if ready { Status::Ok } else { Status::Warn };
        // Ollama's depends on the memory free, and classifier's shows its model + threshold.
        let detail = match id {
            JudgeId::Ollama => format!("{availability} ({})", backend.model()),
            JudgeId::Classifier if ready => format!(
                "{availability} ({}, min_confidence={:.2})",
                backend.model(),
                backend.min_confidence().unwrap_or(0.85)
            ),
            _ => availability.to_string(),
        };
        rows.push((id.to_string(), (status, detail)));
        if ready && order.contains(&id) {
            if chosen.is_none() {
                chosen = Some(id);
            } else if chosen == Some(JudgeId::Classifier) && fallback.is_none() {
                fallback = Some(id);
            }
        }
    }
    rows.push((
        "judge".to_string(),
        match (chosen, fallback) {
            (Some(JudgeId::Classifier), Some(next)) => (
                Status::Ok,
                format!("classifier would be chosen (uncertain pairs -> {next})"),
            ),
            (Some(id), _) => (Status::Ok, format!("{id} would be chosen")),
            (None, _) => {
                let detail = "none ready; `kbx suggest` would leave candidates unjudged";
                (Status::Warn, detail.to_string())
            }
        },
    ));
    Ok(rows)
}

/// Which backend is active, and for the built-in engine where its model stands.
fn check_search(project: Option<&Project>, backend: Search) -> Check {
    let chosen = project.is_some_and(|project| project.config.search.is_some());
    let detail = match backend {
        Search::Qmd if chosen => "qmd".to_string(),
        Search::Qmd => "qmd, as kbx.toml lists qmd collections and sets no `search`".to_string(),
        Search::Builtin if MODEL.is_present() => "builtin, model ready".to_string(),
        Search::Builtin => format!(
            "builtin; `kbx suggest` downloads its model ({} MB) once",
            MODEL.megabytes
        ),
    };
    (Status::Ok, detail)
}

/// Missing collections stop `qmd_knn` alone, so they are worth a warning, and
/// so is one reading what's excluded, though nothing it finds goes further. A
/// fix that was asked for and didn't work is a failure.
fn check_collections(
    project: &Project,
    changes: &Result<qmd::Changes, String>,
    fix: bool,
) -> Check {
    if fix {
        return match changes {
            Ok(changes) if !changes.failed.is_empty() => {
                let failed = changes.failed.iter().map(|(name, _)| name.as_str());
                let failed = format!("failed for {}", failed.collect::<Vec<_>>().join(", "));
                let done = describe(changes, FIXED);
                let parts = [failed, done].into_iter().filter(|part| !part.is_empty());
                (Status::Fail, parts.collect::<Vec<_>>().join("; "))
            }
            Ok(changes) if changes.is_empty() => collections_present(project),
            Ok(changes) => (Status::Ok, describe(changes, FIXED)),
            Err(error) => (Status::Fail, error.clone()),
        };
    }
    match changes {
        Ok(changes) if changes.is_empty() => collections_present(project),
        Ok(changes) if only_missing(changes) => {
            let names = changes.missing.join(", ");
            let detail = format!("missing {names}; run `kbx doctor --fix` to create them");
            (Status::Warn, detail)
        }
        Ok(changes) => {
            let found = describe(changes, FOUND);
            (Status::Warn, format!("{found}; run `kbx doctor --fix`"))
        }
        Err(error) => (Status::Warn, format!("can't be listed: {error}")),
    }
}

fn only_missing(changes: &qmd::Changes) -> bool {
    changes.barred.is_empty() && changes.leftover.is_empty() && changes.narrowing.is_empty()
}

/// Labels for what's missing, barred, left over and narrowing, before a fix.
const FOUND: [&str; 4] = ["missing", "excluded", "left over", "mask out of date for"];
/// The same labels, once fixed.
const FIXED: [&str; 4] = ["created", "removed", "removed left over", "narrowed"];

/// The collections in `changes`, each kind under its label.
fn describe(changes: &qmd::Changes, labels: [&str; 4]) -> String {
    let [missing, barred, leftover, narrowing] = labels;
    let kinds = [
        (missing, &changes.missing),
        (barred, &changes.barred),
        (leftover, &changes.leftover),
        (narrowing, &changes.narrowing),
    ];
    let kinds = kinds.iter().filter(|(_, names)| !names.is_empty());
    let parts = kinds.map(|(label, names)| format!("{label} {}", names.join(", ")));
    parts.collect::<Vec<_>>().join("; ")
}

fn collections_present(project: &Project) -> Check {
    let qmd = &project.config.qmd;
    let searched = qmd.searched();
    let unrooted: Vec<&str> = qmd
        .collections
        .iter()
        .filter(|name| !searched.contains_key(*name))
        .map(String::as_str)
        .collect();
    if unrooted.is_empty() {
        let detail = format!("{} in index {}", searched.len(), project.qmd_index());
        return (Status::Ok, detail);
    }
    let names = unrooted.join(", ");
    let detail = format!("no root in kbx.toml for {names}, so they find nothing");
    (Status::Warn, detail)
}

fn check_ram() -> Check {
    let unknown = (Status::Warn, "can't be read on this machine".to_string());
    let Ok(mut system) = System::new() else {
        return unknown;
    };
    system.refresh_memory();
    let total = system.total_memory() as f64 / GIB;
    let available = system.available_memory() as f64 / GIB;
    if total == 0.0 {
        return unknown;
    }
    let detail = format!("{total:.1} GiB total, {available:.1} GiB available");
    (Status::Ok, detail)
}

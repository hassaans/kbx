mod bakeoff;
mod builtin;
mod doctor;
mod embedding;
mod emptied;
mod export;
mod hook;
mod ontology_cmd;
mod qmd;
mod review;
mod search_cmd;
mod serve;
mod suggest;
mod train;
mod tui;
mod watch;

use std::env;
use std::error::Error;
use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::OnceLock;
use std::time::Duration;

use clap::{Args, Parser, Subcommand, ValueEnum};
use kbx_core::{
    Finding, Graph, IndexOptions, IndexReport, Neighbor, Node, Ontology, Project, ProjectOverrides,
    Search, Severity, accepted_relations, export_shared_state, import_shared_state, index_vault,
    init, lint_vault,
};
use serde_json::json;
use tracing_subscriber::EnvFilter;

static CLI_OVERRIDES: OnceLock<ProjectOverrides> = OnceLock::new();

pub(crate) fn project_overrides() -> ProjectOverrides {
    CLI_OVERRIDES.get().cloned().unwrap_or_default().with_env()
}

pub(crate) fn discover_project() -> Result<Project, Box<dyn Error>> {
    Ok(Project::discover_with(
        &env::current_dir()?,
        &project_overrides(),
    )?)
}

const LINT_CODES: &str = "\
Finding codes:
  type.unknown     `type` is not a class in the ontology
  rel.unknown      a key holds wikilinks but is not a relation, or a relation
                   key holds something other than wikilinks
  rel.range        a link's target has a class outside the relation's range
  rel.domain       the note's class is outside the domain of a relation it holds
  schema.gap       a relation the note's class requires is missing or empty
  rel.cardinality  an exclusive relation has more than one target
  rel.cycle        an acyclic relation forms a cycle or self-loop
  rel.disjoint     two disjoint relations link the same pair of notes
  link.unstable    a link resolves by filename to a note with its own id (warning)
  link.unresolved  a link resolves to no note, or to more than one
  note.invalid     a file can't be read as a note, so `kbx index` leaves it out
  id.duplicate     several files claim one id; live paths beat underscore
                   folders and backup/archive/copy paths (lowest path breaks
                   ties), and links and `kbx graph` go there

Every code is an error except link.unstable, a warning. Only errors make kbx lint
exit 1; --strict promotes warnings to errors.

Plain markdown is a note too: kbx infers the id, type and title a note leaves out.
Paths in the output are relative to the vault root.";

/// Turn a markdown vault into a typed knowledge graph.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
    /// How to write logs, which go to stderr. KBX_LOG sets the level.
    #[arg(long, global = true, value_enum, default_value_t = LogFormat::Text)]
    log: LogFormat,
    /// Select a named cluster inside a multi-cluster root folder (also `KBX_CLUSTER`).
    #[arg(long, global = true, value_name = "NAME")]
    cluster: Option<String>,
    /// Relocate device-local SQLite caches outside the vault (also `KBX_STATE_DIR`).
    #[arg(long, global = true, value_name = "DIR")]
    state_dir: Option<PathBuf>,
    /// Mergeable shared team state directory (also `KBX_SHARED_DIR`; default `<cluster>/.tm/kb`).
    #[arg(long, global = true, value_name = "DIR")]
    shared_dir: Option<PathBuf>,
    /// Explicit vault or cluster root directory (also `KBX_ROOT`).
    #[arg(long, global = true, value_name = "DIR")]
    root: Option<PathBuf>,
}

#[derive(Clone, Copy, ValueEnum)]
enum LogFormat {
    Text,
    Json,
}

#[derive(Clone, Copy, ValueEnum)]
enum LintFormat {
    Text,
    Json,
}

/// A value of `search` in `kbx.toml`.
#[derive(Clone, Copy, ValueEnum)]
enum SearchChoice {
    /// The engine inside kbx: no Node, no qmd.
    Builtin,
    /// QMD, installed with npm if it's missing. Needs Node >= 22.
    Qmd,
}

impl From<SearchChoice> for Search {
    fn from(choice: SearchChoice) -> Search {
        match choice {
            SearchChoice::Builtin => Search::Builtin,
            SearchChoice::Qmd => Search::Qmd,
        }
    }
}

#[derive(Subcommand)]
enum Command {
    /// Create .kbx/ with kbx.toml and the example ontology in it, and nothing
    /// else in the vault. With `--search qmd`, also install qmd if it's missing
    /// and create a qmd collection per scope.
    Init {
        /// Use this ontology file instead of the example.
        #[arg(long)]
        ontology: Option<PathBuf>,
        /// The search backend of a new vault.
        #[arg(long, value_enum)]
        search: Option<SearchChoice>,
        /// Does nothing: kbx.toml goes in .kbx/ anyway.
        #[arg(long, hide = true)]
        in_kbx: bool,
    },
    /// Compile the vault into graph.sqlite (and refresh keyword search), by content hash.
    Index {
        /// Ignore the stored hashes and rebuild.
        #[arg(long)]
        full: bool,
        /// Index every configured cluster under a multi-cluster root in isolation.
        #[arg(long)]
        all_clusters: bool,
        /// Limit the run to these files and folders.
        paths: Vec<PathBuf>,
    },
    /// Search indexed notes with BM25, title/path/heading boost, snippets, and optional hybrid vectors.
    Search {
        /// The query string (supports `"exact phrases"` and free text).
        query: String,
        /// Print structured JSON output.
        #[arg(long)]
        json: bool,
        /// Maximum hits to return.
        #[arg(long, default_value_t = 10, value_parser = parse_positive_usize)]
        limit: usize,
        /// Restrict results to paths under this prefix (relative to cluster root).
        #[arg(long, value_name = "PREFIX")]
        path: Option<String>,
        /// Restrict results to notes of this ontology class (resolves aliases).
        #[arg(long = "type", value_name = "CLASS")]
        class: Option<String>,
        /// Restrict results to notes in this top-level scope folder.
        #[arg(long, value_name = "SCOPE")]
        scope: Option<String>,
        /// Keyword-only search (never loads the embedding model).
        #[arg(long, conflicts_with_all = ["hybrid", "auto"])]
        keyword_only: bool,
        /// Adaptive mode (default): keyword-first on exact/identifier queries and
        /// vaults without vectors; blends cached local embeddings on conceptual queries.
        #[arg(long, conflicts_with_all = ["keyword_only", "hybrid"])]
        auto: bool,
        /// Always fuse keyword results with local vector embeddings when available.
        #[arg(long, conflicts_with_all = ["keyword_only", "auto"])]
        hybrid: bool,
    },
    /// Incrementally embed unembedded markdown sections for local semantic search.
    Embed {
        /// Time budget in seconds for this incremental embedding pass.
        #[arg(long, default_value_t = 30.0, value_parser = parse_minutes)]
        seconds: f64,
        /// Download the local embedding model (~134 MB) if not cached yet.
        #[arg(long)]
        download: bool,
        /// Print structured JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Inspect configured clusters in a multi-cluster root folder.
    Clusters {
        #[command(subcommand)]
        action: ClustersAction,
    },
    /// Sync mergeable team state (`--shared-dir` / `<cluster>/.tm/kb`) with local SQLite.
    SyncShared {
        /// Pull shared team decisions from `--shared-dir` into local SQLite.
        #[arg(long, conflicts_with = "push")]
        pull: bool,
        /// Push local SQLite decisions into `--shared-dir`.
        #[arg(long, conflicts_with = "pull")]
        push: bool,
    },
    /// Run a resident line-delimited JSON-RPC helper over stdio for low-latency daemon queries.
    Serve {
        /// Preload discovered clusters into warm memory on startup.
        #[arg(long)]
        preload: bool,
        /// Unload the local embedding model after this many idle seconds to
        /// reclaim RAM (reloads transparently on the next hybrid/embed request;
        /// 0 keeps the model loaded permanently; also `KBX_EMBED_IDLE_SECS`, default 300).
        #[arg(long, value_name = "SECS")]
        embed_idle_secs: Option<u64>,
    },
    /// Check notes against the ontology. Exits 1 if there are errors.
    #[command(after_help = LINT_CODES)]
    Lint {
        /// How to print the findings.
        #[arg(long, value_enum, default_value_t = LintFormat::Text)]
        format: LintFormat,
        /// Promote warnings to errors.
        #[arg(long)]
        strict: bool,
        /// Lint every configured cluster under a multi-cluster root in isolation.
        #[arg(long)]
        all_clusters: bool,
        /// Report on these files and folders alone, such as the ones you
        /// changed. They are still checked against the whole vault.
        paths: Vec<PathBuf>,
    },
    /// Query the index.
    Graph {
        /// Print structured JSON output.
        #[arg(long, global = true)]
        json: bool,
        #[command(subcommand)]
        query: GraphQuery,
    },
    /// Propose missing links and store them as candidates.
    Suggest {
        /// Keep only pairs touching this note.
        #[arg(long)]
        note: Option<String>,
        /// Run only these generators, and fail if one can't run.
        #[arg(long, value_delimiter = ',')]
        generators: Option<Vec<String>>,
        /// Who judges the candidates. `auto` sends excerpts of the notes to the
        /// first logged-in CLI in `judge.order`.
        #[arg(long, value_enum, default_value_t = suggest::Judge::Auto)]
        judge: suggest::Judge,
        /// Keep at most this many candidates; qmd_knn stops searching there.
        #[arg(long, value_name = "CANDIDATES")]
        budget: Option<usize>,
        /// Also write the proposals under `kbx.proposed` in the notes, for an
        /// editor to show. `kbx sync-stage` takes back what's decided there.
        /// Needs `[write] frontmatter = true`.
        #[arg(long)]
        stage: bool,
        /// Pairs per judge call, from 10 to 25. Defaults to `judge.batch`.
        #[arg(long, value_name = "PAIRS")]
        batch: Option<usize>,
        /// Stop judging before this run would spend more than this.
        #[arg(long, value_name = "USD", value_parser = parse_usd)]
        budget_usd: Option<f64>,
        /// What to do about notes with no vector yet: `auto` embeds them if
        /// that should take under 15 minutes, `wait` always does, and `skip`
        /// never does. Without them, a search uses the vectors there are and
        /// keywords.
        #[arg(long, value_enum, default_value_t = embedding::Embed::Auto, value_name = "WHEN")]
        embed: embedding::Embed,
        /// Cap built-in embedding to this many minutes, committing completed
        /// 64-section batches cleanly before generating candidates. Also reads
        /// `KBX_EMBED_MINUTES`.
        #[arg(long, value_name = "MINUTES", value_parser = parse_minutes, conflicts_with = "dry_run")]
        embed_minutes: Option<f64>,
        /// Maximum notes searched per run by `qmd_knn` (overrides
        /// `[generators].knn_limit`; defaults to 1000 for builtin, 100 for QMD).
        #[arg(long, value_name = "NOTES", value_parser = parse_positive_usize)]
        knn_limit: Option<usize>,
        /// Print counts and token estimates; leave the database alone.
        #[arg(long, conflicts_with = "embed")]
        dry_run: bool,
        /// Score each generator's precision and recall against the reviews
        /// table, and change nothing.
        #[arg(long, conflicts_with_all = [
            "note", "judge", "budget", "stage", "batch", "budget_usd", "embed", "embed_minutes", "knn_limit", "dry_run", "types",
        ])]
        eval: bool,
        /// Propose ontology classes for untyped notes using neighbor edges,
        /// folder priors, and local vector kNN, stored in `.kbx/graph.sqlite`.
        #[arg(long, conflicts_with_all = ["stage", "eval"])]
        types: bool,
    },
    /// Score judge backends and models against human labels, or prepare the
    /// pairs to label. See docs/judge-bakeoff.md.
    Bakeoff {
        /// Choose pairs to label and print them as JSON Lines. Changes nothing.
        #[arg(long, conflicts_with_all = [
            "enqueue", "labels", "doc", "models", "batch", "budget_usd",
        ])]
        prepare: bool,
        /// Add the pairs in FILE to the candidates, for `kbx review` to show.
        #[arg(long, value_name = "FILE", conflicts_with_all = [
            "labels", "doc", "models", "batch", "budget_usd",
        ])]
        enqueue: Option<PathBuf>,
        /// The labelled pairs: `kbx export reviews --jsonl`, or a filled-in
        /// `--prepare` file.
        #[arg(long, value_name = "FILE", default_value = bakeoff::LABELS)]
        labels: PathBuf,
        /// The Markdown file to write the results into, between its markers.
        #[arg(long, value_name = "FILE", default_value = bakeoff::DOC)]
        doc: PathBuf,
        /// What to compare. A backend alone means the model it would normally
        /// use. Defaults to the §14 line-up. Excerpts go to each of these.
        #[arg(long, value_name = "BACKEND[:MODEL]", value_delimiter = ',')]
        models: Option<Vec<String>>,
        /// Pairs per judge call, from 10 to 25. Defaults to `judge.batch`.
        #[arg(long, value_name = "PAIRS")]
        batch: Option<usize>,
        /// Stop judging before this run would spend more than this, across all
        /// the models.
        #[arg(long, value_name = "USD", value_parser = parse_usd)]
        budget_usd: Option<f64>,
        /// With --prepare, how many pairs to choose.
        #[arg(long, default_value_t = 100, requires = "prepare")]
        pairs: usize,
        /// With --prepare, write to this file and not to stdout.
        #[arg(long, value_name = "FILE", requires = "prepare")]
        out: Option<PathBuf>,
        /// With --prepare, replace each excerpt with a stand-in that quotes
        /// nothing, for a file that gets published.
        #[arg(long, requires = "prepare")]
        synthetic: bool,
        /// With --prepare, run only these generators.
        #[arg(long, value_delimiter = ',', requires = "prepare")]
        generators: Option<Vec<String>>,
    },
    /// Keep the index current: re-index saved notes and lint them.
    Watch {
        /// Also run `kbx suggest` once the saves stop.
        #[arg(long)]
        suggest: bool,
        /// Wait this long after the last save before indexing what was saved.
        #[arg(long, default_value_t = 500, value_parser = clap::value_parser!(u64).range(1..))]
        debounce_ms: u64,
        /// Hash the whole vault this often, for filesystems that drop events.
        /// 0 turns it off.
        #[arg(long, default_value_t = 300)]
        reconcile_secs: u64,
        /// How long after the last save `--suggest` runs (§8).
        #[arg(long, default_value_t = 45)]
        suggest_debounce_secs: u64,
    },
    /// Set up checks that run outside kbx.
    Hook {
        #[command(subcommand)]
        action: HookAction,
    },
    /// Go through the candidates in a terminal, best first: a accepts, r
    /// rejects, d defers, e edits the relation, s skips, q quits.
    Review {
        /// Print the queue as JSON and change nothing.
        #[arg(long)]
        json: bool,
        /// List the relations (or types with `--types`) accepted and kept in .kbx instead.
        #[arg(long)]
        accepted: bool,
        /// Show pending (or `--accepted`) node type proposals instead of link candidates.
        #[arg(long)]
        types: bool,
    },
    /// Accept proposed (or explicit `--class`) types for untyped notes. Stored
    /// in `.kbx/` with a preview diff unless `[write] frontmatter = true`.
    AcceptType {
        /// Note ids to classify.
        #[arg(required = true)]
        notes: Vec<String>,
        /// Class to assign (overrides or substitutes for a pending proposal).
        #[arg(long)]
        class: Option<String>,
        /// Why, kept in `type_reviews`.
        #[arg(long)]
        reason: Option<String>,
        /// Who approved this decision (defaults to `KBX_REVIEWER`).
        #[arg(long)]
        reviewer: Option<String>,
        /// Keep the accepted type in `.kbx/` even with `[write] frontmatter = true`.
        #[arg(long)]
        no_write: bool,
    },
    /// Reject proposed (or previously accepted) types for notes so they are not
    /// re-proposed.
    RejectType {
        /// Note ids whose proposed type is rejected.
        #[arg(required = true)]
        notes: Vec<String>,
        /// Class rejected, if not the current proposal.
        #[arg(long)]
        class: Option<String>,
        /// Why, kept in `type_reviews`.
        #[arg(long)]
        reason: Option<String>,
        /// Who recorded this decision (defaults to `KBX_REVIEWER`).
        #[arg(long)]
        reviewer: Option<String>,
    },
    /// Accept candidates: the relation becomes a graph edge kept in .kbx, its
    /// inverse is derived, and a diff shows what writing it would do. Refused if
    /// either note changed since `kbx suggest`. With `[write] frontmatter = true`
    /// it's written to the notes instead.
    Accept {
        /// The candidates.
        #[arg(required = true)]
        cids: Vec<String>,
        /// The relation, where no judge named one or to overrule it.
        #[arg(long)]
        rel: Option<String>,
        /// Why, kept in the reviews table.
        #[arg(long)]
        reason: Option<String>,
        /// Who approved this decision (defaults to `KBX_REVIEWER`).
        #[arg(long)]
        reviewer: Option<String>,
        /// Keep it in .kbx even with `[write] frontmatter = true`. Without that
        /// setting nothing is written anyway.
        #[arg(long)]
        no_write: bool,
    },
    /// Write the relations kept in .kbx into the notes' frontmatter, printing
    /// the diff first. Needs `[write] frontmatter = true`.
    Apply {
        /// Print the diff and change nothing. This needs no setting.
        #[arg(long)]
        dry_run: bool,
    },
    /// Lock notes from new proposals until their content changes, in .kbx or
    /// with `[write] frontmatter = true` as `kbx.reviewed` in the note.
    MarkReviewed {
        /// The notes' ids.
        #[arg(required = true)]
        notes: Vec<String>,
    },
    /// Take candidates out of the queue. Three rejections of a pair suppress
    /// it from every generator.
    Reject {
        /// The candidates.
        #[arg(required = true)]
        cids: Vec<String>,
        /// The relation rejected, if not the one the judge named.
        #[arg(long)]
        rel: Option<String>,
        /// Why, kept in the reviews table.
        #[arg(long)]
        reason: Option<String>,
        /// Who recorded this decision (defaults to `KBX_REVIEWER`).
        #[arg(long)]
        reviewer: Option<String>,
    },
    /// Put off a decision, leaving candidates in the queue.
    Defer {
        /// The candidates.
        #[arg(required = true)]
        cids: Vec<String>,
        /// The relation in question, if not the one the judge named.
        #[arg(long)]
        rel: Option<String>,
        /// Why, kept in the reviews table.
        #[arg(long)]
        reason: Option<String>,
        /// Who recorded this decision (defaults to `KBX_REVIEWER`).
        #[arg(long)]
        reviewer: Option<String>,
    },
    /// Clear a pair's strikes, so generators can propose it again.
    Unreject {
        /// The pairs' cids, which `--list` prints.
        #[arg(required_unless_present = "list")]
        cids: Vec<String>,
        /// Print the suppressed pairs instead.
        #[arg(long, conflicts_with = "cids")]
        list: bool,
    },
    /// Take edits made under `kbx.proposed` as decisions: a line removed is a
    /// rejection, a line moved into a relation key an acceptance. Needs
    /// `[write] frontmatter = true`.
    SyncStage {
        /// Also set `kbx.reviewed` on each note this run finished, which locks
        /// it from new proposals until its content changes.
        #[arg(long)]
        mark_reviewed: bool,
    },
    /// Print the graph or the review decisions, for other tools.
    Export {
        #[command(subcommand)]
        what: ExportWhat,
    },
    /// Load what `kbx export` printed.
    Import {
        #[command(subcommand)]
        what: ImportWhat,
    },
    /// Check the vault, the index, RAM, the judges and search. On QMD, install
    /// qmd if it's missing.
    Doctor {
        /// Move a kbx.toml at the vault root into .kbx/, and create the qmd
        /// collections that are missing.
        #[arg(long)]
        fix: bool,
    },
    /// Infer, inspect health, and diff ontology schemas.
    Ontology {
        #[command(subcommand)]
        command: ontology_cmd::OntologyCommand,
    },
    /// Train a compact local classifier judge from `reviews` or an exported
    /// `kbx export reviews --jsonl` file.
    TrainClassifier {
        /// Optional JSONL file from `kbx export reviews --jsonl` (defaults to
        /// reading the vault's `reviews` table directly).
        #[arg(long, value_name = "FILE")]
        input: Option<PathBuf>,
        /// Where to write the trained JSON model (defaults to `.kbx/classifier.json`).
        #[arg(long, value_name = "FILE")]
        output: Option<PathBuf>,
        /// Default confidence threshold in (0, 1] for local decisions before
        /// falling through to the next judge backend.
        #[arg(long, default_value_t = 0.85, value_parser = parse_confidence)]
        min_confidence: f64,
        /// L2 regularization strength.
        #[arg(long, default_value_t = 0.1, value_parser = parse_minutes)]
        l2: f64,
    },
}

#[derive(Subcommand)]
enum ClustersAction {
    /// List discovered and configured isolated clusters.
    List {
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum HookAction {
    /// Add a git pre-commit hook that lints staged notes, and print a recipe
    /// for Obsidian's Shell commands plugin.
    Install {
        /// Replace an existing pre-commit hook instead of adding to it.
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand)]
enum ExportWhat {
    /// The edges table.
    Edges(Jsonl),
    /// The reviews table, which `kbx import reviews` reads back.
    Reviews(Jsonl),
    /// The graph as Turtle, with predicates from the ontology's `iri` keys.
    Rdf,
}

#[derive(Subcommand)]
enum ImportWhat {
    /// Add to the reviews table. A row that's already there keeps a newer
    /// decision, and notes aren't touched.
    Reviews {
        #[command(flatten)]
        format: Jsonl,
        /// What `kbx export reviews` printed. Without one, stdin.
        file: Option<PathBuf>,
    },
}

#[derive(Args)]
struct Jsonl {
    /// One JSON object per line: the default, and so far the only format.
    #[arg(long)]
    #[allow(dead_code)]
    jsonl: bool,
}

#[derive(Subcommand)]
enum GraphQuery {
    /// List the edges at a note.
    Neighbors {
        /// The note's id.
        id: String,
    },
    /// Find a shortest path between two notes.
    Path {
        /// The id to start from.
        from: String,
        /// The id to reach.
        to: String,
    },
    /// Print node, edge and section counts.
    Stats,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let _ = CLI_OVERRIDES.set(ProjectOverrides {
        cluster: cli.cluster,
        state_dir: cli.state_dir,
        shared_dir: cli.shared_dir,
        root: cli.root,
    });
    let filter = EnvFilter::try_from_env("KBX_LOG").unwrap_or_else(|_| EnvFilter::new("warn"));
    let logs = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr);
    match cli.log {
        LogFormat::Text => logs.with_ansi(std::io::stderr().is_terminal()).init(),
        LogFormat::Json => logs.json().init(),
    }

    let result = match cli.command {
        Command::Init {
            ontology, search, ..
        } => run_init(ontology, search.map(Search::from)),
        Command::Index {
            full,
            all_clusters,
            paths,
        } => run_index(
            IndexOptions {
                full,
                paths,
                ..IndexOptions::default()
            },
            all_clusters,
        ),
        Command::Search {
            query,
            json,
            limit,
            path,
            class,
            scope,
            keyword_only,
            auto: _,
            hybrid,
        } => {
            let mode = if keyword_only {
                kbx_gen::SearchMode::Keyword
            } else if hybrid {
                kbx_gen::SearchMode::Hybrid
            } else {
                kbx_gen::SearchMode::Auto
            };
            search_cmd::run(search_cmd::Options {
                query,
                json,
                limit,
                path,
                class,
                scope,
                mode,
            })
        }
        Command::Embed {
            seconds,
            download,
            json,
        } => run_embed(seconds, download, json),
        Command::Clusters {
            action: ClustersAction::List { json },
        } => run_clusters_list(json),
        Command::SyncShared { pull, push } => run_sync_shared(pull, push),
        Command::Serve {
            preload,
            embed_idle_secs,
        } => {
            let idle_secs = embed_idle_secs
                .or_else(|| {
                    env::var("KBX_EMBED_IDLE_SECS")
                        .ok()
                        .and_then(|v| v.trim().parse::<u64>().ok())
                })
                .unwrap_or(300);
            serve::run(preload, idle_secs)
        }
        Command::Lint {
            format,
            strict,
            all_clusters,
            paths,
        } => run_lint(format, strict, all_clusters, &paths),
        Command::Graph { json, query } => run_graph(query, json),
        Command::Suggest {
            note,
            generators,
            judge,
            budget,
            stage,
            batch,
            budget_usd,
            embed,
            embed_minutes,
            knn_limit,
            dry_run,
            eval,
            types,
        } => suggest::run(suggest::Options {
            note,
            generators,
            judge,
            budget,
            stage,
            batch,
            budget_usd,
            embed,
            embed_minutes,
            knn_limit,
            dry_run,
            eval,
            types,
        }),
        Command::Bakeoff {
            prepare: true,
            pairs,
            out,
            synthetic,
            generators,
            ..
        } => bakeoff::prepare(bakeoff::Preparing {
            pairs,
            out,
            synthetic,
            generators,
        }),
        Command::Bakeoff {
            enqueue: Some(file),
            ..
        } => bakeoff::enqueue(&file),
        Command::Bakeoff {
            labels,
            doc,
            models,
            batch,
            budget_usd,
            ..
        } => bakeoff::run(bakeoff::Options {
            labels,
            doc,
            models,
            batch,
            budget_usd,
        }),
        Command::Watch {
            suggest,
            debounce_ms,
            reconcile_secs,
            suggest_debounce_secs,
        } => watch::run(watch::Options {
            debounce: Duration::from_millis(debounce_ms),
            reconcile: (reconcile_secs > 0).then(|| Duration::from_secs(reconcile_secs)),
            suggest: suggest.then(|| Duration::from_secs(suggest_debounce_secs)),
        }),
        Command::Hook {
            action: HookAction::Install { force },
        } => hook::install(force),
        Command::Review {
            json,
            accepted,
            types,
        } => review::run(json, accepted, types),
        Command::AcceptType {
            notes,
            class,
            reason,
            reviewer,
            no_write,
        } => review::accept_type(&notes, &class, &reason, &reviewer, no_write),
        Command::RejectType {
            notes,
            class,
            reason,
            reviewer,
        } => review::reject_type(&notes, &class, &reason, &reviewer),
        Command::Accept {
            cids,
            rel,
            reason,
            reviewer,
            no_write,
        } => review::accept(&cids, &rel, &reason, &reviewer, no_write),
        Command::Apply { dry_run } => review::apply(dry_run),
        Command::MarkReviewed { notes } => review::mark_reviewed(&notes),
        Command::Reject {
            cids,
            rel,
            reason,
            reviewer,
        } => review::reject(&cids, &rel, &reason, &reviewer),
        Command::Defer {
            cids,
            rel,
            reason,
            reviewer,
        } => review::defer(&cids, &rel, &reason, &reviewer),
        Command::Unreject { cids, list: false } => review::unreject(&cids),
        Command::Unreject { list: true, .. } => review::list_suppressed(),
        Command::SyncStage { mark_reviewed } => review::sync_stage(mark_reviewed),
        Command::Export { what } => match what {
            ExportWhat::Edges(_) => export::edges(),
            ExportWhat::Reviews(_) => export::reviews(),
            ExportWhat::Rdf => export::rdf(),
        },
        Command::Import {
            what: ImportWhat::Reviews { file, .. },
        } => export::import_reviews(file.as_deref()),
        Command::Doctor { fix } => doctor::run(fix),
        Command::Ontology { command } => ontology_cmd::run(command),
        Command::TrainClassifier {
            input,
            output,
            min_confidence,
            l2,
        } => train::run(train::Options {
            input,
            output,
            min_confidence,
            l2,
        }),
    };
    match result {
        Ok(code) => code,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run_init(ontology: Option<PathBuf>, search: Option<Search>) -> Result<ExitCode, Box<dyn Error>> {
    let dir = env::current_dir()?;
    let backend = search.unwrap_or(Search::Builtin);
    let report = init(&dir, ontology.as_deref(), backend)?;
    let mut project = Project::discover(&dir)?;
    if report.config {
        let file = project.config_file.strip_prefix(&dir)?;
        println!("created {}", file.display());
    }
    for (folder, why) in &report.skipped {
        println!("skipped {folder}: {why}");
    }
    for line in emptied::lines(&project, &project.exclusions()?) {
        println!("left out {line}");
    }
    if report.ontology {
        println!("created .kbx/ontology.yaml");
    }
    let backend = project.config.backend();
    if search.is_some_and(|wanted| wanted != backend) {
        let file = project.config_file.display();
        return Err(format!("{file} already chooses another backend; edit `search` there").into());
    }
    if backend == Search::Builtin {
        println!(
            "searching with the built-in engine; `kbx suggest` downloads its model ({} MB) once",
            kbx_gen::MODEL.megabytes
        );
        return Ok(ExitCode::SUCCESS);
    }
    println!("found qmd at {}", qmd::ensure()?.display());
    // The vault works without search, so this doesn't fail the command.
    match qmd::set_up_collections(&mut project) {
        Ok(changes) => {
            for name in &changes.missing {
                println!("created qmd collection {name}");
            }
            for name in changes.barred.iter().chain(&changes.leftover) {
                println!("removed qmd collection {name}");
            }
            if let Some(warning) = changes.mask_warning() {
                eprintln!("warning: {warning}");
            }
            for (name, error) in &changes.failed {
                eprintln!("warning: qmd collection {name} not set up: {error}");
            }
            if !changes.failed.is_empty() {
                eprintln!("run `kbx doctor --fix` to try again");
            }
        }
        Err(error) => {
            eprintln!("warning: qmd collections not created: {error}");
            eprintln!("run `kbx doctor --fix` to try again");
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn read_ontology(project: &Project) -> Result<String, String> {
    project
        .read_ontology_or_default()
        .map_err(|error| error.to_string())
}

fn run_index(options: IndexOptions, all_clusters: bool) -> Result<ExitCode, Box<dyn Error>> {
    if all_clusters {
        let cwd = env::current_dir()?;
        let overrides = project_overrides();
        let clusters = Project::list_clusters(&cwd, &overrides)?;
        let mut code = ExitCode::SUCCESS;
        for info in clusters {
            let mut ov = overrides.clone();
            ov.cluster = Some(info.name.clone());
            let project = Project::discover_with(&cwd, &ov)?;
            println!("[cluster: {}]", info.name);
            if let Err(error) = index_project(&project, &options) {
                eprintln!("error: [{}]: {error}", info.name);
                code = ExitCode::FAILURE;
            }
        }
        return Ok(code);
    }
    let project = discover_project()?;
    index_project(&project, &options)?;
    Ok(ExitCode::SUCCESS)
}

fn index_project(project: &Project, options: &IndexOptions) -> Result<(), Box<dyn Error>> {
    let ontology_yaml = read_ontology(project)?;
    let ontology = Ontology::parse(&ontology_yaml)?;
    project.ensure_state_dir()?;
    let mut graph = Graph::open(&project.graph)?;
    let exclusions = project.exclusions()?;
    let defaults = project.config.type_defaults();
    let report = index_vault(
        &mut graph,
        &project.vault,
        &ontology_yaml,
        &exclusions,
        &defaults,
        options,
    )?;
    if let Some(shared_dir) = &project.shared_dir
        && shared_dir.is_dir()
    {
        import_shared_state(&graph, &ontology, shared_dir)?;
    }
    if project.config.backend() == Search::Builtin
        && report.notes > 0
        && let Err(error) = builtin::sync_keywords(project, &graph)
    {
        eprintln!("warning: could not refresh keyword search index: {error}");
    }
    if report.rebuilt_for_upgrade {
        println!(
            "rebuilt the index because kbx was upgraded (reviews, accepted relations, and candidates were kept)"
        );
    }
    print_index_report(&report);
    print_left_out(&report);
    print_duplicates(&report);
    if report.stored_nothing() {
        return Err(stored_nothing(&report).into());
    }
    Ok(())
}

fn run_clusters_list(json_out: bool) -> Result<ExitCode, Box<dyn Error>> {
    let cwd = env::current_dir()?;
    let overrides = project_overrides();
    let clusters = Project::list_clusters(&cwd, &overrides)?;
    let mut rows = Vec::with_capacity(clusters.len());
    for info in &clusters {
        let graph_path = info.state_dir.join("graph.sqlite");
        let notes = if graph_path.is_file() {
            Graph::open_read_only(&graph_path)
                .ok()
                .and_then(|g| g.stats().ok())
                .map(|s| s.nodes)
        } else {
            None
        };
        rows.push(json!({
            "name": info.name,
            "relative_path": info.relative_path,
            "vault": info.vault.to_string_lossy(),
            "state_dir": info.state_dir.to_string_lossy(),
            "shared_dir": info.shared_dir.to_string_lossy(),
            "ontology": info.ontology.to_string_lossy(),
            "notes": notes,
        }));
    }
    if json_out {
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(ExitCode::SUCCESS);
    }
    if clusters.is_empty() {
        println!("no clusters found");
        return Ok(ExitCode::SUCCESS);
    }
    for (info, row) in clusters.iter().zip(&rows) {
        let count = row["notes"]
            .as_i64()
            .map(|n| format!("{n} notes"))
            .unwrap_or_else(|| "unindexed".to_string());
        println!(
            "{}  ({})  state={}  [{}]",
            info.name,
            info.relative_path,
            info.state_dir.display(),
            count
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn run_embed(seconds: f64, download: bool, json_out: bool) -> Result<ExitCode, Box<dyn Error>> {
    let project = discover_project()?;
    if !project.graph.is_file() {
        return Err("the vault has no index yet; run `kbx index`".into());
    }
    let graph = Graph::open_read_only(&project.graph)?;
    builtin::sync_keywords(&project, &graph)?;
    let (embedded_before, total_sections) = builtin::vector_counts(&project)?;
    let unembedded_before = total_sections.saturating_sub(embedded_before);
    let mut model_present = kbx_gen::MODEL.is_present();
    if unembedded_before == 0 {
        if download && !model_present {
            let _ = builtin::load_model_quiet()?;
            model_present = kbx_gen::MODEL.is_present();
        }
        if json_out {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "cluster": project.cluster,
                    "embedded": 0,
                    "unembedded": 0,
                    "embedded_sections": embedded_before,
                    "total_sections": total_sections,
                    "model_present": model_present,
                }))?
            );
        } else {
            println!(
                "all {total_sections} sections already embedded (model_present={model_present})"
            );
        }
        return Ok(ExitCode::SUCCESS);
    }

    let embedder = if model_present {
        builtin::load_model_if_present()?
    } else if download {
        Some(builtin::load_model_quiet()?)
    } else {
        None
    };

    let Some(model) = embedder else {
        if json_out {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "cluster": project.cluster,
                    "embedded": 0,
                    "unembedded": unembedded_before,
                    "embedded_sections": embedded_before,
                    "total_sections": total_sections,
                    "model_present": false,
                }))?
            );
        } else {
            eprintln!(
                "embedding model not cached locally ({unembedded_before} sections unembedded); pass `--download` to fetch it once"
            );
        }
        return Ok(ExitCode::SUCCESS);
    };

    let synced = builtin::embed_slice(&project, &graph, model.as_ref(), seconds)?;
    let (embedded_after, total_after) = builtin::vector_counts(&project)?;
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "cluster": project.cluster,
                "embedded": synced.embedded,
                "unembedded": synced.unembedded,
                "embedded_sections": embedded_after,
                "total_sections": total_after,
                "model_present": true,
            }))?
        );
    } else {
        println!(
            "embedded {} sections ({}/{} complete, {} remaining)",
            synced.embedded, embedded_after, total_after, synced.unembedded
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn run_sync_shared(pull_only: bool, push_only: bool) -> Result<ExitCode, Box<dyn Error>> {
    let project = discover_project()?;
    let shared_dir = project
        .shared_dir
        .clone()
        .unwrap_or_else(|| project.vault.join(kbx_core::DEFAULT_SHARED_DIR));
    let ontology_yaml = read_ontology(&project)?;
    let ontology = Ontology::parse(&ontology_yaml)?;
    project.ensure_state_dir()?;
    let graph = Graph::open(&project.graph)?;

    if !push_only {
        let pulled = import_shared_state(&graph, &ontology, &shared_dir)?;
        println!(
            "pulled from {}: {} relations, {} types, {} reviews, {} type reviews",
            shared_dir.display(),
            pulled.relations,
            pulled.types,
            pulled.reviews,
            pulled.type_reviews
        );
    }
    if !pull_only {
        let pushed = export_shared_state(&graph, &shared_dir, Some(&project.ontology))?;
        println!(
            "pushed to {}: {} relations, {} types, {} reviews, {} type reviews",
            shared_dir.display(),
            pushed.relations,
            pushed.types,
            pushed.reviews,
            pushed.type_reviews
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn print_index_report(report: &IndexReport) {
    println!(
        "indexed {}, {} unchanged, removed {}, {} skipped, {} failed, {} hidden links, {} inferred",
        report.indexed,
        report.unchanged,
        report.removed,
        report.skipped,
        report.failed,
        report.hidden,
        report.inferred
    );
}

/// Why files stayed out of the index, by cause, with a few paths for each.
fn print_left_out(report: &IndexReport) {
    let causes = report.causes();
    if causes.is_empty() {
        return;
    }
    let total = report.left_out_count();
    println!("left out {}, by cause:", plural(total, "file"));
    let width = causes.first().map_or(0, |(_, f)| f.count.to_string().len());
    for (cause, files) in causes {
        println!("  {:>width$}  {}: {cause}", files.count, cause.code());
        for path in &files.examples {
            println!("    {path}");
        }
        let more = files.count - files.examples.len();
        if more > 0 {
            println!("    and {more} more");
        }
    }
}

/// Every duplicate id seen in this run, with the winning path kept and the
/// paths skipped.
fn print_duplicates(report: &IndexReport) {
    if report.duplicates.is_empty() {
        return;
    }
    let ids = report.duplicates.len();
    let skipped: usize = report.duplicates.values().map(|d| d.skipped.len()).sum();
    println!(
        "duplicate ids ({}, {} skipped):",
        plural(ids, "id"),
        plural(skipped, "file"),
    );
    for (id, dup) in &report.duplicates {
        let skipped_list: Vec<_> = dup.skipped.iter().map(String::as_str).collect();
        println!(
            "  {id}: kept {}, skipped {} ({})",
            dup.kept,
            skipped_list.join(", "),
            plural(skipped_list.len(), "skipped file"),
        );
    }
}

/// The error for a run that left the index with no notes. It goes by what the
/// run found, because which causes a vault can hit changes with the parser.
fn stored_nothing(report: &IndexReport) -> String {
    let found = plural(report.left_out_count(), "markdown file");
    match report.causes().first() {
        Some((cause, files)) => format!(
            "stored no notes from {found}; the most common cause is {} ({}): {cause}. \
             To fix this, {}",
            cause.code(),
            plural(files.count, "file"),
            cause.fix()
        ),
        None => format!("stored no notes from {found}"),
    }
}

fn run_lint(
    format: LintFormat,
    strict: bool,
    all_clusters: bool,
    paths: &[PathBuf],
) -> Result<ExitCode, Box<dyn Error>> {
    if all_clusters {
        let cwd = env::current_dir()?;
        let overrides = project_overrides();
        let clusters = Project::list_clusters(&cwd, &overrides)?;
        let mut code = ExitCode::SUCCESS;
        for info in clusters {
            let mut ov = overrides.clone();
            ov.cluster = Some(info.name.clone());
            let project = Project::discover_with(&cwd, &ov)?;
            if matches!(format, LintFormat::Text) {
                println!("[cluster: {}]", info.name);
            }
            if lint_project(&project, format, strict, paths)? != ExitCode::SUCCESS {
                code = ExitCode::FAILURE;
            }
        }
        return Ok(code);
    }
    let project = discover_project()?;
    lint_project(&project, format, strict, paths)
}

fn lint_project(
    project: &Project,
    format: LintFormat,
    strict: bool,
    paths: &[PathBuf],
) -> Result<ExitCode, Box<dyn Error>> {
    let ontology = read_ontology(project)?;
    let exclusions = project.exclusions()?;
    let defaults = project.config.type_defaults();
    // The graph is there to read, not to build: a hook may lint without one.
    let accepted = match project.graph.is_file() {
        true => accepted_relations(Graph::open_read_only(&project.graph)?.connection())?,
        false => Vec::new(),
    };
    let findings = lint_vault(
        &project.vault,
        &ontology,
        &exclusions,
        &defaults,
        paths,
        &accepted,
    )?;
    let severity = |finding: &Finding| match finding.code.severity() {
        Severity::Warning if strict => Severity::Error,
        severity => severity,
    };
    let rated: Vec<_> = findings.iter().map(|f| (f, severity(f))).collect();
    let errors = rated.iter().filter(|(_, s)| *s == Severity::Error).count();
    let warnings = rated.len() - errors;
    match format {
        LintFormat::Text => print_findings(&rated, errors, warnings),
        LintFormat::Json => {
            let rows: Vec<_> = rated.iter().map(|(f, s)| finding_json(f, *s)).collect();
            let report = json!({ "findings": rows, "errors": errors, "warnings": warnings });
            println!("{report}");
        }
    }
    Ok(if errors == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn print_findings(rated: &[(&Finding, Severity)], errors: usize, warnings: usize) {
    for (finding, severity) in rated {
        println!(
            "{severity}: {}:{}: {}: {}",
            finding.path.display(),
            finding.line,
            finding.code,
            finding.message
        );
    }
    if rated.is_empty() {
        println!("no findings");
    } else {
        println!(
            "{}, {}",
            plural(errors, "error"),
            plural(warnings, "warning")
        );
    }
}

fn plural(count: usize, noun: &str) -> String {
    let ending = if count == 1 { "" } else { "s" };
    format!("{count} {noun}{ending}")
}

fn finding_json(finding: &Finding, severity: Severity) -> serde_json::Value {
    json!({
        "code": finding.code.as_str(),
        "severity": severity.as_str(),
        "path": finding.path.to_string_lossy(),
        "line": finding.line,
        "message": finding.message,
    })
}

fn run_graph(query: GraphQuery, json_out: bool) -> Result<ExitCode, Box<dyn Error>> {
    let project = discover_project()?;
    if !project.graph.is_file() {
        return Err("the vault has no index yet; run `kbx index`".into());
    }
    let graph = Graph::open_read_only(&project.graph)?;
    match query {
        GraphQuery::Neighbors { id } => {
            let node = find_node(&graph, &id)?;
            let neighbors = graph.neighbors(&id)?;
            if json_out {
                let paths = graph.node_paths()?;
                let rows: Vec<_> = neighbors
                    .iter()
                    .map(|n| neighbor_json(n, paths.get(&n.node.id).map(String::as_str)))
                    .collect();
                let payload = json!({
                    "node": node_json(&node, paths.get(&node.id).map(String::as_str)),
                    "neighbors": rows,
                });
                println!("{}", serde_json::to_string_pretty(&payload)?);
            } else {
                for neighbor in neighbors {
                    println!("{}", hop(&neighbor));
                }
            }
        }
        GraphQuery::Path { from, to } => {
            let start = find_node(&graph, &from)?;
            let end = find_node(&graph, &to)?;
            let hops = graph
                .path(&from, &to)?
                .ok_or_else(|| format!("no path from {from} to {to}"))?;
            if json_out {
                let paths = graph.node_paths()?;
                let rows: Vec<_> = hops
                    .iter()
                    .map(|n| neighbor_json(n, paths.get(&n.node.id).map(String::as_str)))
                    .collect();
                let payload = json!({
                    "from": node_json(&start, paths.get(&start.id).map(String::as_str)),
                    "to": node_json(&end, paths.get(&end.id).map(String::as_str)),
                    "hops": rows,
                });
                println!("{}", serde_json::to_string_pretty(&payload)?);
            } else {
                println!("{}", label(&start));
                for neighbor in &hops {
                    println!("  {}", hop(neighbor));
                }
            }
        }
        GraphQuery::Stats => {
            let stats = graph.stats()?;
            if json_out {
                let payload = json!({
                    "nodes": stats.nodes,
                    "edges": stats.edges,
                    "accepted": stats.accepted,
                    "sections": stats.sections,
                    "hidden": stats.hidden,
                });
                println!("{}", serde_json::to_string_pretty(&payload)?);
            } else {
                println!("nodes {}", stats.nodes);
                println!("edges {}", stats.edges);
                if stats.accepted > 0 {
                    println!("accepted in .kbx {}", stats.accepted);
                }
                println!("sections {}", stats.sections);
                println!("hidden links {}", stats.hidden);
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn node_json(node: &Node, path: Option<&str>) -> serde_json::Value {
    json!({
        "id": node.id,
        "type": node.class,
        "title": node.title,
        "path": path,
    })
}

fn neighbor_json(neighbor: &Neighbor, path: Option<&str>) -> serde_json::Value {
    json!({
        "id": neighbor.node.id,
        "type": neighbor.node.class,
        "title": neighbor.node.title,
        "path": path,
        "rel": neighbor.rel,
        "origin": neighbor.origin,
        "weight": neighbor.weight,
        "incoming": neighbor.incoming,
    })
}

fn find_node(graph: &Graph, id: &str) -> Result<Node, Box<dyn Error>> {
    let node = graph.node(id)?;
    Ok(node.ok_or_else(|| format!("no note with id {id} in the index; run `kbx index`"))?)
}

fn label(node: &Node) -> String {
    format!("{} ({}) {}", node.id, node.class, node.title)
}

/// An edge as `-rel-> note`, or `<-rel- note` when it points this way.
fn hop(neighbor: &Neighbor) -> String {
    let (start, end) = if neighbor.incoming {
        ("<-", "-")
    } else {
        ("-", "->")
    };
    let weight = neighbor
        .weight
        .map(|w| format!(", {w}"))
        .unwrap_or_default();
    format!(
        "{start}{}{end} {} [{}{weight}]",
        neighbor.rel,
        label(&neighbor.node),
        neighbor.origin
    )
}

/// An amount of money: `NaN` would pass every budget check and spend without limit.
fn parse_usd(text: &str) -> Result<f64, String> {
    match text.parse::<f64>() {
        Ok(usd) if usd.is_finite() && usd >= 0.0 => Ok(usd),
        _ => Err(format!("`{text}` isn't an amount in USD")),
    }
}

/// Positive finite duration in minutes for `--embed-minutes`.
fn parse_minutes(text: &str) -> Result<f64, String> {
    match text.parse::<f64>() {
        Ok(mins) if mins.is_finite() && mins > 0.0 => Ok(mins),
        _ => Err(format!("`{text}` isn't a positive number of minutes")),
    }
}

/// Positive integer count for `--knn-limit`.
fn parse_positive_usize(text: &str) -> Result<usize, String> {
    match text.parse::<usize>() {
        Ok(n) if n > 0 => Ok(n),
        _ => Err(format!("`{text}` must be a positive integer")),
    }
}

/// Confidence threshold in `(0, 1]` for `kbx train-classifier --min-confidence`.
fn parse_confidence(text: &str) -> Result<f64, String> {
    match text.parse::<f64>() {
        Ok(c) if c.is_finite() && c > 0.0 && c <= 1.0 => Ok(c),
        _ => Err(format!("`{text}` must be in (0, 1]")),
    }
}

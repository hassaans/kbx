//! `kbx search`: keyword-first and optional hybrid search over a vault or
//! isolated cluster with path:line hits, snippets, filters, and JSON output.

use std::error::Error;
use std::process::ExitCode;

use kbx_core::{Graph, Ontology, Project};
use kbx_gen::{RichHit, SearchIndex, SearchMode, SearchOptions, SearchStats};
use serde::Serialize;

use crate::builtin;

pub struct Options {
    pub query: String,
    pub json: bool,
    pub limit: usize,
    pub path: Option<String>,
    pub class: Option<String>,
    pub scope: Option<String>,
    pub mode: SearchMode,
}

#[derive(Debug, Serialize)]
pub struct SearchResponse {
    pub query: String,
    pub mode: SearchMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cluster: Option<String>,
    pub total_notes: usize,
    pub embedded_sections: usize,
    pub total_sections: usize,
    pub hits: Vec<RichHit>,
}

pub fn run(options: Options) -> Result<ExitCode, Box<dyn Error>> {
    let project = crate::discover_project()?;
    let response = execute(&project, &options)?;
    if options.json {
        println!("{}", serde_json::to_string_pretty(&response)?);
    } else {
        print_text(&response);
    }
    Ok(ExitCode::SUCCESS)
}

pub fn execute(project: &Project, options: &Options) -> Result<SearchResponse, Box<dyn Error>> {
    if !project.graph.is_file() {
        return Err("the vault has no index yet; run `kbx index`".into());
    }
    let graph = Graph::open_read_only(&project.graph)?;
    let ontology = project
        .read_ontology_or_default()
        .ok()
        .and_then(|yaml| Ontology::parse(&yaml).ok());

    let resolved_class = options.class.as_deref().map(|raw| {
        ontology
            .as_ref()
            .and_then(|ont| ont.resolve_class(raw))
            .unwrap_or(raw)
            .to_string()
    });

    let search_path = project.search_index();
    let index = match SearchIndex::open_read_only(&search_path) {
        Some(idx) => idx,
        None => {
            // Legacy vaults indexed before FTS5 sync ran in `kbx index`: build
            // the keyword index lazily without downloading any model.
            let _ = builtin::sync_keywords(project, &graph)?;
            SearchIndex::open_read_only(&search_path)
                .ok_or("the search index could not be opened; run `kbx index`")?
        }
    };

    let searcher = index.searcher(&graph, None)?;
    let stats: SearchStats = searcher.stats();
    let base_opts = SearchOptions {
        limit: options.limit.max(1),
        path_prefix: options.path.clone(),
        class: resolved_class,
        scope: options.scope.clone(),
        mode: options.mode,
    };

    let embedder = match options.mode {
        SearchMode::Keyword => None,
        SearchMode::Auto => {
            if searcher.needs_embedder(&options.query, &base_opts)? {
                builtin::load_model_if_present().ok().flatten()
            } else {
                None
            }
        }
        SearchMode::Hybrid => {
            if !searcher.has_vectors() {
                eprintln!(
                    "note: search index has no vectors yet; searching in keyword mode (run `kbx embed --download` or `kbx suggest --embed wait` to embed)"
                );
                None
            } else {
                match builtin::load_model_if_present() {
                    Ok(Some(model)) => Some(model),
                    Ok(None) => {
                        eprintln!(
                            "note: embedding model not cached locally; searching in keyword mode (run `kbx embed --download` or `kbx suggest --embed wait` to download/embed)"
                        );
                        None
                    }
                    Err(error) => {
                        eprintln!(
                            "warning: could not load embedding model ({error}); falling back to keyword mode"
                        );
                        None
                    }
                }
            }
        }
    };
    let (hits, effective_mode) =
        searcher.search_rich_with_embedder(&options.query, &base_opts, embedder.as_deref())?;
    Ok(SearchResponse {
        query: options.query.clone(),
        mode: effective_mode,
        cluster: project.cluster.clone(),
        total_notes: stats.total_notes,
        embedded_sections: stats.embedded_sections,
        total_sections: stats.total_sections,
        hits,
    })
}

fn print_text(response: &SearchResponse) {
    if response.hits.is_empty() {
        println!("no matches");
        return;
    }
    for hit in &response.hits {
        let range = if hit.line_end > hit.line_start {
            format!("{}-{}", hit.line_start, hit.line_end)
        } else {
            hit.line_start.to_string()
        };
        println!(
            "{}:{}  [{}] {}  (score {:.2})",
            hit.path, range, hit.class, hit.title, hit.score
        );
        if !hit.heading_path.is_empty() {
            println!("  # {}", hit.heading_path);
        }
        if !hit.snippet.is_empty() {
            println!("  {}", hit.snippet);
        }
    }
}

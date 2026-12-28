//! `kbx serve`: resident line-delimited JSON-RPC helper over stdio that keeps
//! per-cluster `BuiltinSearch` indexes (and optional shared local embedder) warm
//! in memory for sub-10ms queries without reloading vectors per call.

use std::collections::HashMap;
use std::env;
use std::error::Error;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use kbx_core::{
    Graph, IndexOptions, Ontology, Project, ProjectOverrides, import_shared_state, index_vault,
};
use kbx_gen::{BuiltinSearch, Embedder, SearchIndex, SearchMode, SearchOptions};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::builtin;

#[derive(Deserialize)]
struct Request {
    #[serde(default)]
    id: Value,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Deserialize)]
struct RegisterParams {
    name: String,
    root: PathBuf,
    #[serde(default)]
    state_dir: Option<PathBuf>,
    #[serde(default)]
    shared_dir: Option<PathBuf>,
}

#[derive(Deserialize)]
struct UnregisterParams {
    name: String,
    #[serde(default)]
    purge: bool,
}

#[derive(Deserialize)]
struct SearchParams {
    #[serde(default)]
    cluster: Option<String>,
    query: String,
    #[serde(default = "default_limit")]
    limit: usize,
    #[serde(default)]
    path: Option<String>,
    #[serde(default, rename = "type")]
    class: Option<String>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default = "default_search_mode")]
    mode: SearchMode,
}

fn default_search_mode() -> SearchMode {
    SearchMode::Auto
}

#[derive(Deserialize)]
struct IndexParams {
    #[serde(default)]
    cluster: Option<String>,
    #[serde(default)]
    full: bool,
    #[serde(default)]
    paths: Vec<PathBuf>,
}

#[derive(Deserialize)]
struct EmbedParams {
    #[serde(default)]
    cluster: Option<String>,
    #[serde(default = "default_embed_seconds")]
    max_seconds: f64,
    #[serde(default)]
    download: bool,
}

fn default_embed_seconds() -> f64 {
    5.0
}

#[derive(Deserialize)]
struct GraphNeighborsParams {
    #[serde(default)]
    cluster: Option<String>,
    id: String,
}

#[derive(Deserialize)]
struct GraphPathParams {
    #[serde(default)]
    cluster: Option<String>,
    from: String,
    to: String,
}

#[derive(Deserialize)]
struct GraphStatsParams {
    #[serde(default)]
    cluster: Option<String>,
}

fn default_limit() -> usize {
    10
}

struct WarmCluster {
    project: Project,
    graph: Option<Graph>,
    graph_version: i64,
    searcher: Option<BuiltinSearch>,
    search_version: i64,
    ontology: Option<Ontology>,
}

impl WarmCluster {
    fn new(project: Project) -> WarmCluster {
        WarmCluster {
            project,
            graph: None,
            graph_version: -1,
            searcher: None,
            search_version: -1,
            ontology: None,
        }
    }

    /// Ensures the in-memory `Graph` and `BuiltinSearch` are warm and current.
    /// Returns `true` if the index was loaded or reloaded from disk, `false` if
    /// served straight from warm memory (zero vector reload).
    fn ensure_warm(&mut self) -> Result<bool, String> {
        if !self.project.graph.is_file() {
            return Err("the cluster has no index yet; run `index` first".to_string());
        }

        // Fast path: check SQLite `PRAGMA data_version` on both open read-only
        // handles without re-reading rows or vectors.
        if let (Some(graph), Some(searcher)) = (&self.graph, &self.searcher) {
            let g_ver = data_version(graph.connection()).unwrap_or(-1);
            let s_ver = searcher.data_version().unwrap_or(-1);
            if g_ver == self.graph_version
                && s_ver == self.search_version
                && g_ver >= 0
                && s_ver >= 0
            {
                return Ok(false);
            }
        }

        let graph =
            Graph::open_read_only(&self.project.graph).map_err(|e| format!("open graph: {e}"))?;
        let g_ver = data_version(graph.connection()).unwrap_or(0);
        let search_path = self.project.search_index();
        let index = match SearchIndex::open_read_only(&search_path) {
            Some(idx) => idx,
            None => {
                builtin::sync_keywords(&self.project, &graph)
                    .map_err(|e| format!("sync keywords: {e}"))?;
                SearchIndex::open_read_only(&search_path)
                    .ok_or_else(|| "could not open search index".to_string())?
            }
        };
        let searcher = index
            .searcher(&graph, None)
            .map_err(|e| format!("load search index: {e}"))?;
        let s_ver = searcher.data_version().unwrap_or(0);
        let ontology = self
            .project
            .read_ontology_or_default()
            .ok()
            .and_then(|y| Ontology::parse(&y).ok());

        self.graph = Some(graph);
        self.graph_version = g_ver;
        self.searcher = Some(searcher);
        self.search_version = s_ver;
        self.ontology = ontology;
        Ok(true)
    }

    fn invalidate(&mut self) {
        self.graph = None;
        self.graph_version = -1;
        self.searcher = None;
        self.search_version = -1;
    }
}

struct Server {
    clusters: HashMap<String, WarmCluster>,
    default_cluster: Option<String>,
    embedder: Option<Box<dyn Embedder>>,
    last_embed_used: Option<Instant>,
    embed_idle_ttl: Option<Duration>,
}

impl Server {
    fn new(preload: bool, embed_idle_ttl: Option<Duration>) -> Result<Server, Box<dyn Error>> {
        let mut server = Server {
            clusters: HashMap::new(),
            default_cluster: None,
            embedder: None,
            last_embed_used: None,
            embed_idle_ttl,
        };

        let cwd = env::current_dir()?;
        let overrides = crate::project_overrides();
        if let Ok(list) = Project::list_clusters(&cwd, &overrides) {
            if list.len() == 1 {
                if let Ok(project) = Project::discover_with(&cwd, &overrides) {
                    let name = project
                        .cluster
                        .clone()
                        .unwrap_or_else(|| list[0].name.clone());
                    let mut warm = WarmCluster::new(project);
                    if preload {
                        let _ = warm.ensure_warm();
                    }
                    server.default_cluster = Some(name.clone());
                    server.clusters.insert(name, warm);
                }
            } else {
                for info in list {
                    let mut cluster_ov = overrides.clone();
                    cluster_ov.cluster = Some(info.name.clone());
                    if let Ok(project) = Project::discover_with(&cwd, &cluster_ov) {
                        let mut warm = WarmCluster::new(project);
                        if preload {
                            let _ = warm.ensure_warm();
                        }
                        server.clusters.insert(info.name, warm);
                    }
                }
            }
        }
        Ok(server)
    }

    fn resolve_cluster_mut(
        &mut self,
        requested: Option<&str>,
    ) -> Result<(String, &mut WarmCluster), String> {
        let name = match requested {
            Some(name) if !name.trim().is_empty() => name.trim().to_string(),
            _ => {
                if let Some(default) = &self.default_cluster {
                    default.clone()
                } else if self.clusters.len() == 1 {
                    self.clusters.keys().next().cloned().unwrap()
                } else {
                    let mut names: Vec<&str> = self.clusters.keys().map(String::as_str).collect();
                    names.sort();
                    return Err(format!(
                        "multiple clusters mounted ({}); specify `cluster` in params",
                        names.join(", ")
                    ));
                }
            }
        };
        if !self.clusters.contains_key(&name) {
            let mut names: Vec<&str> = self.clusters.keys().map(String::as_str).collect();
            names.sort();
            return Err(format!(
                "unknown cluster `{name}` (mounted: {})",
                names.join(", ")
            ));
        }
        let entry = self.clusters.get_mut(&name).expect("checked above");
        Ok((name, entry))
    }

    fn ensure_embedder(&mut self, allow_download: bool) -> Result<Option<&dyn Embedder>, String> {
        if self.embedder.is_none() {
            if kbx_gen::MODEL.is_present() {
                if let Some(model) = builtin::load_model_if_present()
                    .map_err(|e| format!("load embedding model: {e}"))?
                {
                    self.embedder = Some(model);
                }
            } else if allow_download {
                let model = builtin::load_model_quiet()
                    .map_err(|e| format!("download/load embedding model: {e}"))?;
                self.embedder = Some(model);
            }
        }
        if self.embedder.is_some() {
            self.last_embed_used = Some(Instant::now());
        }
        Ok(self.embedder.as_deref())
    }

    /// Drops the resident embedding model once it has sat unused for
    /// `embed_idle_ttl` and returns freed allocator pages to the OS.
    fn maybe_unload_idle_embedder(&mut self, now: Instant) -> bool {
        let Some(ttl) = self.embed_idle_ttl else {
            return false;
        };
        if self.embedder.is_none() {
            return false;
        }
        let idle = self
            .last_embed_used
            .is_none_or(|used| now.saturating_duration_since(used) >= ttl);
        if !idle {
            return false;
        }
        self.embedder = None;
        self.last_embed_used = None;
        reclaim_allocator_memory();
        true
    }

    fn time_until_embedder_idle(&self, now: Instant) -> Option<Duration> {
        self.embedder.as_ref()?;
        let ttl = self.embed_idle_ttl?;
        let elapsed = self
            .last_embed_used
            .map_or(ttl, |used| now.saturating_duration_since(used));
        Some(ttl.saturating_sub(elapsed))
    }

    fn handle(&mut self, req: Request) -> (Value, bool) {
        let id = req.id;
        let result = match req.method.as_str() {
            "ping" => {
                let mut names: Vec<&str> = self.clusters.keys().map(String::as_str).collect();
                names.sort();
                Ok(json!({
                    "status": "ok",
                    "version": env!("CARGO_PKG_VERSION"),
                    "clusters": names,
                    "embedder_loaded": self.embedder.is_some(),
                }))
            }
            "clusters" => {
                let mut rows: Vec<Value> = self
                    .clusters
                    .iter()
                    .map(|(name, warm)| {
                        json!({
                            "name": name,
                            "vault": warm.project.vault.to_string_lossy(),
                            "state_dir": warm.project.state_dir.to_string_lossy(),
                            "shared_dir": warm.project.shared_dir.as_ref().map(|p| p.to_string_lossy().into_owned()),
                            "warm": warm.searcher.is_some(),
                        })
                    })
                    .collect();
                rows.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
                Ok(json!({ "clusters": rows }))
            }
            "register" => self.handle_register(req.params),
            "unregister" => self.handle_unregister(req.params),
            "index" => self.handle_index(req.params),
            "embed" => self.handle_embed(req.params),
            "search" => self.handle_search(req.params),
            "graph.neighbors" => self.handle_graph_neighbors(req.params),
            "graph.path" => self.handle_graph_path(req.params),
            "graph.stats" => self.handle_graph_stats(req.params),
            "shutdown" => {
                return (
                    json!({"id": id, "ok": true, "result": {"status": "bye"}}),
                    true,
                );
            }
            other => Err(format!("unknown method `{other}`")),
        };
        let reply = match result {
            Ok(value) => json!({ "id": id, "ok": true, "result": value }),
            Err(error) => json!({ "id": id, "ok": false, "error": error }),
        };
        (reply, false)
    }

    fn handle_register(&mut self, params: Value) -> Result<Value, String> {
        let p: RegisterParams =
            serde_json::from_value(params).map_err(|e| format!("invalid params: {e}"))?;
        let overrides = ProjectOverrides {
            cluster: Some(p.name.clone()),
            state_dir: p.state_dir,
            shared_dir: p.shared_dir,
            root: Some(p.root.clone()),
        };
        let project = Project::load_standalone(&p.root, &overrides)
            .map_err(|e| format!("register cluster `{}`: {e}", p.name))?;
        let vault = project.vault.to_string_lossy().into_owned();
        let state_dir = project.state_dir.to_string_lossy().into_owned();
        self.clusters
            .insert(p.name.clone(), WarmCluster::new(project));
        Ok(json!({
            "name": p.name,
            "vault": vault,
            "state_dir": state_dir,
        }))
    }

    fn handle_unregister(&mut self, params: Value) -> Result<Value, String> {
        let p: UnregisterParams =
            serde_json::from_value(params).map_err(|e| format!("invalid params: {e}"))?;
        let removed = self.clusters.remove(&p.name);
        if self.default_cluster.as_deref() == Some(p.name.as_str()) {
            self.default_cluster = None;
        }
        let mut purged = false;
        if p.purge
            && let Some(warm) = &removed
            && warm.project.state_dir.exists()
        {
            fs::remove_dir_all(&warm.project.state_dir).map_err(|e| {
                format!("purge state_dir {}: {e}", warm.project.state_dir.display())
            })?;
            purged = true;
        }
        Ok(json!({
            "name": p.name,
            "removed": removed.is_some(),
            "purged": purged,
        }))
    }

    fn handle_index(&mut self, params: Value) -> Result<Value, String> {
        let p: IndexParams =
            serde_json::from_value(params).map_err(|e| format!("invalid params: {e}"))?;
        let (name, warm) = self.resolve_cluster_mut(p.cluster.as_deref())?;
        warm.invalidate();
        warm.project
            .ensure_state_dir()
            .map_err(|e| format!("create state_dir: {e}"))?;
        let ontology_yaml = warm
            .project
            .read_ontology_or_default()
            .map_err(|e| format!("read ontology: {e}"))?;
        let ontology = Ontology::parse(&ontology_yaml).map_err(|e| format!("ontology: {e}"))?;
        let mut graph = Graph::open(&warm.project.graph).map_err(|e| format!("open graph: {e}"))?;
        let exclusions = warm
            .project
            .exclusions()
            .map_err(|e| format!("exclusions: {e}"))?;
        let defaults = warm.project.config.type_defaults();
        let options = IndexOptions {
            full: p.full,
            paths: p.paths,
            missing_ok: true,
        };
        let report = index_vault(
            &mut graph,
            &warm.project.vault,
            &ontology_yaml,
            &exclusions,
            &defaults,
            &options,
        )
        .map_err(|e| format!("index: {e}"))?;

        if let Some(shared_dir) = &warm.project.shared_dir
            && shared_dir.is_dir()
        {
            import_shared_state(&graph, &ontology, shared_dir)
                .map_err(|e| format!("import shared state: {e}"))?;
        }
        if report.notes > 0 {
            builtin::sync_keywords(&warm.project, &graph)
                .map_err(|e| format!("sync keywords: {e}"))?;
        }
        drop(graph);
        let _ = warm.ensure_warm();
        Ok(json!({
            "cluster": name,
            "indexed": report.indexed,
            "unchanged": report.unchanged,
            "removed": report.removed,
            "notes": report.notes,
            "failed": report.failed,
        }))
    }

    fn handle_embed(&mut self, params: Value) -> Result<Value, String> {
        let p: EmbedParams =
            serde_json::from_value(params).map_err(|e| format!("invalid params: {e}"))?;
        let cluster_name = {
            let (name, warm) = self.resolve_cluster_mut(p.cluster.as_deref())?;
            if !warm.project.graph.is_file() {
                return Err("the cluster has no index yet; run `index` first".to_string());
            }
            name
        };
        let project = self.clusters[&cluster_name].project.clone();
        let graph =
            Graph::open_read_only(&project.graph).map_err(|e| format!("open graph: {e}"))?;
        // Keep the keyword index aligned with `graph` before measuring
        // unembedded sections so recently indexed notes aren't missed.
        builtin::sync_keywords(&project, &graph).map_err(|e| format!("sync keywords: {e}"))?;
        let (embedded_before, total_sections) =
            builtin::vector_counts(&project).map_err(|e| format!("vector counts: {e}"))?;
        let unembedded_before = total_sections.saturating_sub(embedded_before);
        if unembedded_before == 0 {
            if p.download && !kbx_gen::MODEL.is_present() {
                let _ = self.ensure_embedder(true)?;
            }
            return Ok(json!({
                "cluster": cluster_name,
                "embedded": 0,
                "unembedded": 0,
                "embedded_sections": embedded_before,
                "total_sections": total_sections,
                "model_present": kbx_gen::MODEL.is_present(),
            }));
        }

        let Some(model) = self.ensure_embedder(p.download)? else {
            return Ok(json!({
                "cluster": cluster_name,
                "embedded": 0,
                "unembedded": unembedded_before,
                "embedded_sections": embedded_before,
                "total_sections": total_sections,
                "model_present": false,
            }));
        };

        let max_seconds = if p.max_seconds.is_finite() && p.max_seconds > 0.0 {
            p.max_seconds.clamp(0.1, 300.0)
        } else {
            5.0
        };
        let synced = builtin::embed_slice(&project, &graph, model, max_seconds)
            .map_err(|e| format!("embed: {e}"))?;
        drop(graph);
        if synced.embedded > 0 {
            self.last_embed_used = Some(Instant::now());
            // Batch forward passes allocate large temporary attention/FFN buffers
            // that system allocators retain as dirty empty regions unless purged.
            reclaim_allocator_memory();
        }

        let (embedded_after, total_after) =
            builtin::vector_counts(&project).map_err(|e| format!("vector counts: {e}"))?;
        if (synced.embedded > 0 || synced.added > 0 || synced.removed > 0)
            && let Some(warm) = self.clusters.get_mut(&cluster_name)
        {
            warm.invalidate();
            let _ = warm.ensure_warm();
        }
        Ok(json!({
            "cluster": cluster_name,
            "embedded": synced.embedded,
            "unembedded": synced.unembedded,
            "embedded_sections": embedded_after,
            "total_sections": total_after,
            "model_present": true,
        }))
    }

    fn handle_search(&mut self, params: Value) -> Result<Value, String> {
        let p: SearchParams =
            serde_json::from_value(params).map_err(|e| format!("invalid params: {e}"))?;
        let (cluster_name, reloaded, opts, needs_embedder) = {
            let (name, warm) = self.resolve_cluster_mut(p.cluster.as_deref())?;
            let reloaded = warm.ensure_warm()?;
            let resolved_class = p.class.as_deref().map(|raw| {
                warm.ontology
                    .as_ref()
                    .and_then(|ont| ont.resolve_class(raw))
                    .unwrap_or(raw)
                    .to_string()
            });
            let opts = SearchOptions {
                limit: p.limit.max(1),
                path_prefix: p.path,
                class: resolved_class,
                scope: p.scope,
                mode: p.mode,
            };
            let needs_embedder = warm
                .searcher
                .as_ref()
                .unwrap()
                .needs_embedder(&p.query, &opts)
                .map_err(|e| format!("search: {e}"))?;
            (name, reloaded, opts, needs_embedder)
        };
        if needs_embedder {
            let _ = self.ensure_embedder(false);
        }
        let embedder_ptr = self.embedder.as_deref();
        let warm = self.clusters.get_mut(&cluster_name).unwrap();
        let searcher = warm.searcher.as_ref().unwrap();
        let stats = searcher.stats();
        let (hits, effective_mode) = searcher
            .search_rich_with_embedder(&p.query, &opts, embedder_ptr)
            .map_err(|e| format!("search: {e}"))?;
        Ok(json!({
            "query": p.query,
            "mode": effective_mode,
            "cluster": cluster_name,
            "reloaded": reloaded,
            "total_notes": stats.total_notes,
            "embedded_sections": stats.embedded_sections,
            "total_sections": stats.total_sections,
            "hits": hits,
        }))
    }

    fn handle_graph_neighbors(&mut self, params: Value) -> Result<Value, String> {
        let p: GraphNeighborsParams =
            serde_json::from_value(params).map_err(|e| format!("invalid params: {e}"))?;
        let (name, warm) = self.resolve_cluster_mut(p.cluster.as_deref())?;
        warm.ensure_warm()?;
        let graph = warm.graph.as_ref().unwrap();
        let node = graph
            .node(&p.id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("no note with id {} in cluster `{name}`", p.id))?;
        let paths = graph.node_paths().map_err(|e| e.to_string())?;
        let neighbors: Vec<Value> = graph
            .neighbors(&p.id)
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|n| {
                json!({
                    "id": n.node.id,
                    "type": n.node.class,
                    "title": n.node.title,
                    "path": paths.get(&n.node.id),
                    "rel": n.rel,
                    "origin": n.origin,
                    "weight": n.weight,
                    "incoming": n.incoming,
                })
            })
            .collect();
        Ok(json!({
            "cluster": name,
            "node": {
                "id": node.id,
                "type": node.class,
                "title": node.title,
                "path": paths.get(&node.id),
            },
            "neighbors": neighbors,
        }))
    }

    fn handle_graph_path(&mut self, params: Value) -> Result<Value, String> {
        let p: GraphPathParams =
            serde_json::from_value(params).map_err(|e| format!("invalid params: {e}"))?;
        let (name, warm) = self.resolve_cluster_mut(p.cluster.as_deref())?;
        warm.ensure_warm()?;
        let graph = warm.graph.as_ref().unwrap();
        let from_node = graph
            .node(&p.from)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("no note with id {} in cluster `{name}`", p.from))?;
        let to_node = graph
            .node(&p.to)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("no note with id {} in cluster `{name}`", p.to))?;
        let hops = graph
            .path(&p.from, &p.to)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("no path from {} to {}", p.from, p.to))?;
        let paths = graph.node_paths().map_err(|e| e.to_string())?;
        let hops_json: Vec<Value> = hops
            .into_iter()
            .map(|n| {
                json!({
                    "id": n.node.id,
                    "type": n.node.class,
                    "title": n.node.title,
                    "path": paths.get(&n.node.id),
                    "rel": n.rel,
                    "origin": n.origin,
                    "weight": n.weight,
                    "incoming": n.incoming,
                })
            })
            .collect();
        Ok(json!({
            "cluster": name,
            "from": {
                "id": from_node.id,
                "type": from_node.class,
                "title": from_node.title,
                "path": paths.get(&from_node.id),
            },
            "to": {
                "id": to_node.id,
                "type": to_node.class,
                "title": to_node.title,
                "path": paths.get(&to_node.id),
            },
            "hops": hops_json,
        }))
    }

    fn handle_graph_stats(&mut self, params: Value) -> Result<Value, String> {
        let p: GraphStatsParams =
            serde_json::from_value(params).map_err(|e| format!("invalid params: {e}"))?;
        let (name, warm) = self.resolve_cluster_mut(p.cluster.as_deref())?;
        warm.ensure_warm()?;
        let stats = warm
            .graph
            .as_ref()
            .unwrap()
            .stats()
            .map_err(|e| e.to_string())?;
        Ok(json!({
            "cluster": name,
            "nodes": stats.nodes,
            "edges": stats.edges,
            "accepted": stats.accepted,
            "sections": stats.sections,
            "hidden": stats.hidden,
        }))
    }
}

pub fn run(preload: bool, embed_idle_secs: u64) -> Result<ExitCode, Box<dyn Error>> {
    let idle_ttl = (embed_idle_secs > 0).then(|| Duration::from_secs(embed_idle_secs));
    let mut server = Server::new(preload, idle_ttl)?;
    let (tx, rx) = mpsc::channel::<io::Result<String>>();
    thread::Builder::new()
        .name("kbx-serve-stdin".to_string())
        .spawn(move || {
            let stdin = io::stdin();
            let mut reader = BufReader::new(stdin.lock());
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        if tx.send(Ok(line)).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(e));
                        break;
                    }
                }
            }
        })?;

    let stdout = io::stdout();
    let mut out = stdout.lock();
    loop {
        let next = match server.time_until_embedder_idle(Instant::now()) {
            Some(wait) if wait.is_zero() => {
                server.maybe_unload_idle_embedder(Instant::now());
                continue;
            }
            Some(wait) => match rx.recv_timeout(wait) {
                Ok(line) => Some(line),
                Err(RecvTimeoutError::Timeout) => {
                    server.maybe_unload_idle_embedder(Instant::now());
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => None,
            },
            // When the embedder is already unloaded (or TTL disabled), block
            // completely with zero timer wakeups.
            None => rx.recv().ok(),
        };
        let Some(line) = next else {
            break;
        };
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        server.maybe_unload_idle_embedder(Instant::now());
        let (reply, should_exit) = match serde_json::from_str::<Request>(trimmed) {
            Ok(req) => server.handle(req),
            Err(error) => (
                json!({
                    "id": Value::Null,
                    "ok": false,
                    "error": format!("invalid request JSON: {error}")
                }),
                false,
            ),
        };
        serde_json::to_writer(&mut out, &reply)?;
        out.write_all(b"\n")?;
        out.flush()?;
        if should_exit {
            break;
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// Hint the platform allocator to return freed large/empty heap pages back to
/// the operating system immediately (especially after Candle BERT batch passes
/// or after dropping the idle embedding model).
fn reclaim_allocator_memory() {
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
        }
        // SAFETY: Passing NULL requests pressure relief across all default
        // zones and usize::MAX asks libmalloc to purge as many empty regions as
        // possible back to the kernel.
        unsafe {
            malloc_zone_pressure_relief(std::ptr::null_mut(), usize::MAX);
        }
    }
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        unsafe extern "C" {
            fn malloc_trim(pad: usize) -> std::ffi::c_int;
        }
        // SAFETY: `malloc_trim(0)` is glibc's thread-safe heap-shrink hint.
        unsafe {
            malloc_trim(0);
        }
    }
}

fn data_version(conn: &rusqlite::Connection) -> rusqlite::Result<i64> {
    conn.query_row("PRAGMA data_version", [], |row| row.get(0))
}

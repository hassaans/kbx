use std::collections::BTreeMap;
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::de::Error as _;
use serde::{Deserialize, Deserializer};
use sha2::{Digest, Sha256};
use toml::Value;
use toml_edit::{Array, DocumentMut, InlineTable, Key, value};

use crate::exclude::{
    DEFAULT_CLUSTER_EXCLUDE, DEFAULT_EXCLUDE, ExcludeError, Excluded, Exclusions,
};
use crate::graph::Graph;
use crate::index::{emptied_folder, slash_path};
use crate::infer::{DEFAULT_CLASS, TypeDefaults};
use crate::ontology::{Ontology, OntologyError};
use crate::path::canonical_path;

/// The config file's name.
pub const CONFIG_FILE: &str = "kbx.toml";

/// Default relative directory inside a cluster for mergeable synced team state
/// (ontology, accepted relations/types, reviews).
pub const DEFAULT_SHARED_DIR: &str = ".tm/kb";

/// Environment variable overriding the device-local SQLite state directory.
pub const STATE_DIR_VAR: &str = "KBX_STATE_DIR";

/// Environment variable overriding the mergeable shared team state directory.
pub const SHARED_DIR_VAR: &str = "KBX_SHARED_DIR";

/// Environment variable selecting a cluster in a multi-cluster root folder.
pub const CLUSTER_VAR: &str = "KBX_CLUSTER";

/// Environment variable overriding the vault / cluster root directory.
pub const ROOT_VAR: &str = "KBX_ROOT";

/// The ontology `kbx init` starts a vault with. A copy of
/// `schema/ontology.example.yaml`, because `cargo publish` packages only the
/// crate.
pub const EXAMPLE_ONTOLOGY: &str = include_str!("../assets/ontology.example.yaml");

/// What an inline link counts for next to a typed edge of weight 1, in the
/// structural generators. Under `see_also`, the weakest relation of the example
/// ontology. See `docs/generators.md`.
pub const DEFAULT_MENTION_WEIGHT: f64 = 0.25;

/// The folder kbx keeps its own files in, at the vault root.
const KBX_DIR: &str = ".kbx";

const DEFAULT_ONTOLOGY: &str = ".kbx/ontology.yaml";

/// The parts of `kbx.toml` that are read so far. Other keys are left for the
/// tasks that use them.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Config {
    /// The vault root. `~` is the home folder, and a relative path starts at
    /// the folder holding `kbx.toml`, or at the one holding `.kbx/` if the file
    /// is in there.
    pub vault: String,
    /// The top-level folders that are ACL scopes.
    #[serde(default)]
    pub scopes: Vec<String>,
    /// What kbx leaves alone, as `.gitignore` patterns from the vault root.
    /// Use [`exclude`](Config::exclude), which says what a file without this
    /// key means.
    #[serde(default)]
    pub exclude: Option<Vec<String>>,
    /// What `.gitignore` files don't get to keep out, as `.gitignore` patterns
    /// from the vault root. Hidden paths and `exclude` still win.
    #[serde(default)]
    pub include: Vec<String>,
    /// The class of a note with no `type` key, unless its scope has its own.
    #[serde(default = "default_type")]
    pub default_type: String,
    /// What's set per scope, by folder.
    #[serde(default)]
    pub scope: BTreeMap<String, ScopeConfig>,
    /// The ontology file. A relative path starts at the vault root.
    #[serde(default = "default_ontology")]
    pub ontology: String,
    /// Optional device-local directory for SQLite caches (`graph.sqlite`,
    /// `search-index.sqlite`, `judge-cache.json`). Defaults to `<vault>/.kbx`.
    #[serde(default)]
    pub state_dir: Option<String>,
    /// Optional mergeable shared team state directory (e.g. `.tm/kb`).
    #[serde(default)]
    pub shared_dir: Option<String>,
    /// Multi-cluster layout inside a single root folder (e.g. `personal/` and
    /// `organizations/*`), where every cluster has isolated search, ontology,
    /// labels, relations, and SQLite caches.
    #[serde(default)]
    pub clusters: Option<ClustersConfig>,
    /// The search backend. Use [`backend`](Config::backend), which says what
    /// a file without this key means.
    #[serde(default)]
    pub search: Option<Search>,
    /// How to reach QMD.
    #[serde(default)]
    pub qmd: Qmd,
    /// How to judge candidates.
    #[serde(default)]
    pub judge: JudgeConfig,
    /// What kbx writes into notes, which by default is nothing.
    #[serde(default)]
    pub write: WriteConfig,
    /// How the candidate generators read the graph.
    #[serde(default)]
    pub generators: GeneratorsConfig,
}

impl Config {
    /// What kbx leaves alone. A file from before `exclude` gets the defaults.
    pub fn exclude(&self) -> Vec<String> {
        self.exclude.clone().unwrap_or_else(default_exclude)
    }

    /// The classes of notes with no `type` key.
    pub fn type_defaults(&self) -> TypeDefaults {
        let scopes = self.scope.iter().filter_map(|(folder, scope)| {
            let class = scope.default_type.clone()?;
            Some((folder.clone(), class))
        });
        TypeDefaults {
            global: self.default_type.clone(),
            scopes: scopes.collect(),
        }
    }

    /// The search backend in use. `kbx init` always writes the key, so a file
    /// without one was written by hand: if it lists qmd collections it was set
    /// up for QMD, and stays there. Anything else gets the built-in engine.
    pub fn backend(&self) -> Search {
        let for_qmd = !self.qmd.collections.is_empty() || !self.qmd.roots.is_empty();
        self.search.unwrap_or(match for_qmd {
            true => Search::Qmd,
            false => Search::Builtin,
        })
    }
}

fn default_exclude() -> Vec<String> {
    DEFAULT_EXCLUDE.map(String::from).to_vec()
}

fn default_type() -> String {
    DEFAULT_CLASS.to_string()
}

fn default_ontology() -> String {
    DEFAULT_ONTOLOGY.to_string()
}

/// Multi-cluster configuration under `[clusters]` in a root `kbx.toml`.
///
/// Each cluster gets completely separate `graph.sqlite`, `search-index.sqlite`,
/// ontology/labels, accepted relations, and `.syncignore`/`.gitignore` exclusions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct ClustersConfig {
    /// Folder patterns relative to the root that define isolated clusters, e.g.
    /// `["personal", "organizations/*"]`. Supports exact relative paths and
    /// single-level `prefix/*` or `*` directory globs.
    #[serde(default)]
    pub discover: Vec<String>,
    /// Extra exclusion patterns applied to every cluster (defaults to
    /// `["repos", "worktrees"]` when omitted).
    #[serde(default)]
    pub exclude: Option<Vec<String>>,
    /// Default relative shared team state folder inside each cluster (defaults
    /// to `.tm/kb`).
    #[serde(default)]
    pub shared_dir: Option<String>,
    /// Explicitly named cluster definitions.
    #[serde(default)]
    pub entries: BTreeMap<String, ClusterEntry>,
}

impl ClustersConfig {
    /// Whether this table defines any clusters via `discover` or `entries`.
    pub fn is_active(&self) -> bool {
        !self.discover.is_empty() || !self.entries.is_empty()
    }

    fn extra_exclude(&self) -> Vec<String> {
        self.exclude
            .clone()
            .unwrap_or_else(|| vec!["repos".to_string(), "worktrees".to_string()])
    }
}

/// One named cluster under `[clusters.entries.<name>]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct ClusterEntry {
    /// Relative path to the cluster folder from the multi-cluster root
    /// (defaults to the cluster name).
    pub path: Option<String>,
    /// Optional cluster-specific ontology path (relative to the cluster root).
    pub ontology: Option<String>,
    /// Optional cluster-specific shared state directory (relative to the
    /// cluster root or absolute).
    pub shared_dir: Option<String>,
    /// Optional cluster-specific default note class.
    pub default_type: Option<String>,
    /// Extra exclusion patterns for this cluster alone.
    #[serde(default)]
    pub exclude: Vec<String>,
}

/// Runtime overrides for project/cluster discovery (from CLI flags and/or env).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectOverrides {
    /// Select a named cluster inside a multi-cluster root (`--cluster` / `KBX_CLUSTER`).
    pub cluster: Option<String>,
    /// Device-local directory for SQLite caches (`--state-dir` / `KBX_STATE_DIR`).
    pub state_dir: Option<PathBuf>,
    /// Mergeable shared team state directory (`--shared-dir` / `KBX_SHARED_DIR`).
    pub shared_dir: Option<PathBuf>,
    /// Explicit vault or cluster root directory (`--root` / `KBX_ROOT`).
    pub root: Option<PathBuf>,
}

impl ProjectOverrides {
    /// Reads unset overrides from `KBX_CLUSTER`, `KBX_STATE_DIR`,
    /// `KBX_SHARED_DIR`, and `KBX_ROOT`.
    pub fn from_env() -> ProjectOverrides {
        ProjectOverrides::default().with_env()
    }

    /// Fills any `None` fields from the corresponding `KBX_*` environment variables.
    pub fn with_env(mut self) -> ProjectOverrides {
        if self.cluster.is_none() {
            self.cluster = non_empty_env(CLUSTER_VAR);
        }
        if self.state_dir.is_none() {
            self.state_dir = non_empty_env(STATE_DIR_VAR).map(|v| expand_home(&v));
        }
        if self.shared_dir.is_none() {
            self.shared_dir = non_empty_env(SHARED_DIR_VAR).map(|v| expand_home(&v));
        }
        if self.root.is_none() {
            self.root = non_empty_env(ROOT_VAR).map(|v| expand_home(&v));
        }
        self
    }
}

/// Summary of one discovered or configured cluster under a multi-cluster root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClusterInfo {
    /// Canonical cluster identifier (unique within the root).
    pub name: String,
    /// Relative slash path from the multi-cluster root (e.g. `organizations/acme`).
    pub relative_path: String,
    /// Canonical filesystem path of the cluster root.
    pub vault: PathBuf,
    /// Device-local cache directory for this cluster's SQLite databases.
    pub state_dir: PathBuf,
    /// Mergeable shared team state directory for this cluster.
    pub shared_dir: PathBuf,
    /// Ontology YAML path for this cluster.
    pub ontology: PathBuf,
}

/// One folder's table under `[scope]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct ScopeConfig {
    /// The class of a note here with no `type` key. Unset means the global one.
    pub default_type: Option<String>,
}

/// The `[generators]` table of `kbx.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(default)]
pub struct GeneratorsConfig {
    /// What an inline link counts for in the structural generators, from 0 to
    /// 1. At 0 they read typed edges alone.
    #[serde(deserialize_with = "unit_weight")]
    pub mention_weight: f64,
    /// Maximum notes searched per `kbx suggest` run by `qmd_knn`. Unset uses
    /// `1000` for the built-in engine (rotating across runs) and `100` for QMD.
    #[serde(default)]
    pub knn_limit: Option<usize>,
}

impl Default for GeneratorsConfig {
    fn default() -> GeneratorsConfig {
        GeneratorsConfig {
            mention_weight: DEFAULT_MENTION_WEIGHT,
            knn_limit: None,
        }
    }
}

fn unit_weight<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
    let weight = f64::deserialize(deserializer)?;
    if (0.0..=1.0).contains(&weight) {
        Ok(weight)
    } else {
        Err(D::Error::custom(format!(
            "mention_weight must be from 0 to 1, not {weight}"
        )))
    }
}

/// The `[write]` table of `kbx.toml`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
pub struct WriteConfig {
    /// Write enrichment into the notes' frontmatter: accepted relations and
    /// their inverses, `kbx.proposed`, `kbx.reviewed` and the `qmd.metadata`
    /// mirror. Off by default, when all of it stays in `.kbx/`: see
    /// `docs/frontmatter-writer.md`.
    #[serde(default)]
    pub frontmatter: bool,
    /// Propose section-level pairs and write their anchors into relation
    /// targets. Off by default: an anchored link breaks some tools, see
    /// `docs/sections.md`.
    #[serde(default)]
    pub section_anchors: bool,
}

/// The `[judge]` table of `kbx.toml`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct JudgeConfig {
    /// Backends to try, best first.
    #[serde(default = "default_judge_order")]
    pub order: Vec<String>,
    /// Pairs per call, unless `--batch` says otherwise.
    #[serde(default = "default_judge_batch")]
    pub batch: usize,
    /// The `agy-cli` backend.
    #[serde(default)]
    pub agy: JudgeBackend,
    /// The `claude-cli` backend.
    #[serde(default)]
    pub claude: JudgeBackend,
    /// The `codex-cli` backend.
    #[serde(default)]
    pub codex: JudgeBackend,
    /// The `ollama` backend.
    #[serde(default)]
    pub ollama: JudgeBackend,
    /// The `llama-server` backend.
    #[serde(default)]
    pub llama_server: JudgeBackend,
    /// The optional local `classifier` backend. Absent from `kbx doctor` and
    /// inactive unless `model` is configured.
    #[serde(default)]
    pub classifier: ClassifierConfig,
    /// Folders pinned to one backend, by path from the vault root. Their notes
    /// are never shown to another.
    #[serde(default)]
    pub overrides: BTreeMap<String, String>,
}

impl Default for JudgeConfig {
    fn default() -> JudgeConfig {
        JudgeConfig {
            order: default_judge_order(),
            batch: default_judge_batch(),
            agy: JudgeBackend::default(),
            claude: JudgeBackend::default(),
            codex: JudgeBackend::default(),
            ollama: JudgeBackend::default(),
            llama_server: JudgeBackend::default(),
            classifier: ClassifierConfig::default(),
            overrides: BTreeMap::new(),
        }
    }
}

/// Settings for the optional local `classifier` judge backend under
/// `[judge.classifier]`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct ClassifierConfig {
    /// Path to a trained JSON classifier model (relative to vault root or
    /// absolute). When unset, `classifier` is disabled and omitted from
    /// `kbx doctor`.
    pub model: Option<String>,
    /// Minimum probability in `(0, 1]` required for `classifier` to decide a
    /// pair locally instead of falling through to the next ready backend in
    /// `[judge].order`. Defaults to the model's stored threshold (`0.85`).
    #[serde(default, deserialize_with = "opt_positive_unit")]
    pub min_confidence: Option<f64>,
}

fn opt_positive_unit<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<f64>, D::Error> {
    let value = Option::<f64>::deserialize(deserializer)?;
    match value {
        None => Ok(None),
        Some(v) if v.is_finite() && v > 0.0 && v <= 1.0 => Ok(Some(v)),
        Some(v) => Err(D::Error::custom(format!(
            "min_confidence must be in (0, 1], not {v}"
        ))),
    }
}

/// One backend's settings under `[judge]`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct JudgeBackend {
    /// The model to ask for. Unset means the backend's default.
    pub model: Option<String>,
    /// Where a local backend listens. Unset means its usual address.
    pub host: Option<String>,
    /// What the model costs. Unset means the backend's default.
    pub rates: Option<Rates>,
}

/// A model's prices, in USD per million tokens. Every field is required: one
/// left out would price those tokens at nothing.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rates {
    /// Input tokens the provider had to read.
    pub input: f64,
    /// Input tokens served from the provider's cache.
    pub cached_input: f64,
    /// Output tokens.
    pub output: f64,
}

impl Rates {
    /// The price of a call. `input` includes `cached`, as `input_tokens` does.
    pub fn price(&self, input: i64, cached: i64, output: i64) -> f64 {
        let fresh = (input - cached).max(0) as f64;
        let total = fresh * self.input + cached as f64 * self.cached_input;
        (total + output as f64 * self.output) / 1_000_000.0
    }
}

fn default_judge_batch() -> usize {
    20
}

fn default_judge_order() -> Vec<String> {
    [
        "agy-cli",
        "claude-cli",
        "codex-cli",
        "ollama",
        "llama-server",
    ]
    .map(String::from)
    .to_vec()
}

/// The `qmd` key of `kbx.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Qmd {
    /// The program to run.
    #[serde(default = "default_qmd_bin")]
    pub bin: String,
    /// The QMD index to use. Unset means one of the vault's own, which kbx
    /// keeps up to date; a named one is left to whoever named it.
    #[serde(default)]
    pub index: Option<String>,
    /// The QMD collections to search.
    #[serde(default)]
    pub collections: Vec<String>,
    /// Each collection's folder, relative to the vault root. A hit maps back
    /// to a note through this, so a collection without a root finds nothing.
    #[serde(default)]
    pub roots: BTreeMap<String, String>,
}

impl Qmd {
    /// The configured collections that have a root, with their roots.
    pub fn searched(&self) -> BTreeMap<String, String> {
        let rooted = self.collections.iter().filter_map(|name| {
            let root = self.roots.get(name)?;
            Some((name.clone(), root.clone()))
        });
        rooted.collect()
    }

    /// `self` with a collection for each of `scopes`, or for the whole vault
    /// if there are none. A list entry naming a scope without a root is what
    /// an older `kbx init` wrote, and gives way to the new collection.
    fn with_scopes(&self, scopes: &[String]) -> Qmd {
        let vault = [".".to_string()];
        let folders = if scopes.is_empty() {
            &vault[..]
        } else {
            scopes
        };
        let mut qmd = self.clone();
        let stale = |name: &String| scopes.contains(name) && !self.roots.contains_key(name);
        qmd.collections.retain(|name| !stale(name));
        for folder in folders {
            if !qmd.roots.values().any(|root| root == folder) {
                let name = unused_name(folder, &qmd);
                qmd.roots.insert(name, folder.clone());
            }
        }
        for name in qmd.roots.keys() {
            if !qmd.collections.contains(name) {
                qmd.collections.push(name.clone());
            }
        }
        qmd
    }
}

/// A collection name for `folder`: qmd puts it in a URL, so plain ASCII.
fn unused_name(folder: &str, qmd: &Qmd) -> String {
    let lower = folder.to_lowercase();
    let parts = lower.split(|c: char| !c.is_ascii_alphanumeric());
    let slug = parts
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    let slug = if slug.is_empty() {
        "vault".to_string()
    } else {
        slug
    };
    let taken = |name: &String| qmd.roots.contains_key(name) || qmd.collections.contains(name);
    let numbered = (2..).map(|n| format!("{slug}-{n}"));
    std::iter::once(slug.clone())
        .chain(numbered)
        .find(|name| !taken(name))
        .unwrap_or(slug)
}

impl Default for Qmd {
    fn default() -> Qmd {
        Qmd {
            bin: default_qmd_bin(),
            index: None,
            collections: Vec::new(),
            roots: BTreeMap::new(),
        }
    }
}

fn default_qmd_bin() -> String {
    "qmd".to_string()
}

/// A search backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Search {
    /// QMD, shelled out to.
    Qmd,
    /// BM25 and a local embedding model, inside kbx.
    Builtin,
}

/// A `kbx.toml` with its paths worked out.
#[derive(Debug, Clone, PartialEq)]
pub struct Project {
    /// The file as written.
    pub config: Config,
    /// Where it was read from.
    pub config_file: PathBuf,
    /// The vault root, from [`canonical_path`].
    pub vault: PathBuf,
    /// The ontology file.
    pub ontology: PathBuf,
    /// The graph database (`<state_dir>/graph.sqlite`).
    pub graph: PathBuf,
    /// Device-local cache/state directory holding `graph.sqlite`,
    /// `search-index.sqlite`, `search-cache.sqlite`, `judge-cache.json`, etc.
    pub state_dir: PathBuf,
    /// Active cluster name when loaded from a multi-cluster root.
    pub cluster: Option<String>,
    /// Mergeable shared team state directory (e.g. `<cluster>/.tm/kb`), when
    /// active via `--shared-dir`, `shared_dir`, or cluster mode.
    pub shared_dir: Option<PathBuf>,
}

/// What [`init`] created, as opposed to found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitReport {
    /// `kbx.toml` was written.
    pub config: bool,
    /// The example ontology was written.
    pub ontology: bool,
    /// The folders that a new `kbx.toml` didn't make scopes of, and why.
    pub skipped: Vec<(String, Excluded)>,
}

/// Why a project could not be set up or loaded.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// No `kbx.toml` here or above.
    #[error(
        "no {CONFIG_FILE} or {KBX_DIR}/{CONFIG_FILE} here or in any parent folder; run `kbx init`"
    )]
    NotInitialised,
    /// A multi-cluster root was invoked without `--cluster` from outside any cluster folder.
    #[error(
        "multiple clusters configured ({0}); pass `--cluster <name>` or run inside a cluster folder"
    )]
    AmbiguousCluster(String),
    /// `--cluster` named a cluster that doesn't exist under this root.
    #[error("unknown cluster `{0}` (available: {1})")]
    UnknownCluster(String, String),
    /// `--cluster` was passed on a single-vault config without `[clusters]`.
    #[error("cluster `{0}` requested, but this vault has no `[clusters]` configuration")]
    NoClusters(String),
    /// A cluster path escaped the multi-cluster root.
    #[error("cluster `{0}` path `{1}` escapes the root directory")]
    ClusterOutsideRoot(String, String),
    /// A folder has both config files, and neither can be said to win.
    #[error("two config files: {0} and {1}; keep one")]
    TwoConfigs(PathBuf, PathBuf),
    /// `--ontology` was passed but a `kbx.toml` already says which one to use.
    #[error("{CONFIG_FILE} already exists; edit its `ontology` key instead")]
    AlreadyInitialised,
    /// `kbx.toml` is not valid.
    #[error("{0}: {1}")]
    Toml(PathBuf, toml::de::Error),
    /// `kbx.toml` could not be parsed for editing.
    #[error("{0}: {1}")]
    TomlEdit(PathBuf, toml_edit::TomlError),
    /// The ontology given to `kbx init` is not valid.
    #[error("{0}: {1}")]
    Ontology(PathBuf, OntologyError),
    /// A file or folder could not be read or written.
    #[error("{0}: {1}")]
    Io(PathBuf, io::Error),
    /// The database could not be created.
    #[error("{0}: {1}")]
    Database(PathBuf, rusqlite::Error),
    /// `exclude` could not be read.
    #[error(transparent)]
    Exclude(#[from] ExcludeError),
}

impl Project {
    /// Finds the config file of `start` or the nearest parent folder that has
    /// one, honoring `KBX_CLUSTER`, `KBX_STATE_DIR`, `KBX_SHARED_DIR`, and
    /// `KBX_ROOT`.
    pub fn discover(start: &Path) -> Result<Project, ConfigError> {
        Project::discover_with(start, &ProjectOverrides::from_env())
    }

    /// As [`Project::discover`], applying explicit CLI/runtime `overrides`
    /// (with unset fields falling back to `KBX_*` environment variables).
    pub fn discover_with(
        start: &Path,
        overrides: &ProjectOverrides,
    ) -> Result<Project, ConfigError> {
        let overrides = overrides.clone().with_env();
        let search_start = overrides.root.as_deref().unwrap_or(start);

        // When an explicit `--root` is combined with `--state-dir` or
        // `--shared-dir` (e.g. sidecar daemon managing one isolated org folder
        // under a larger workspace), never climb into parent directories.
        let isolate_root = overrides.root.is_some()
            && (overrides.state_dir.is_some() || overrides.shared_dir.is_some())
            && overrides.cluster.is_none();

        if isolate_root {
            if let Some(config) = config_in(search_start)? {
                return Project::load_with(&config, search_start, &overrides);
            }
            return Project::load_standalone(search_start, &overrides);
        }

        let vaults = search_start.ancestors();
        for dir in vaults.filter(|dir| dir.file_name() != Some(OsStr::new(KBX_DIR))) {
            if let Some(config) = config_in(dir)? {
                return Project::load_with(&config, search_start, &overrides);
            }
        }
        if overrides.root.is_some()
            && (overrides.state_dir.is_some() || overrides.shared_dir.is_some())
        {
            return Project::load_standalone(search_start, &overrides);
        }
        Err(ConfigError::NotInitialised)
    }

    /// Lists all clusters configured under `start` (or returns a single-element
    /// list for a single-vault config).
    pub fn list_clusters(
        start: &Path,
        overrides: &ProjectOverrides,
    ) -> Result<Vec<ClusterInfo>, ConfigError> {
        let overrides = overrides.clone().with_env();
        let search_start = overrides.root.as_deref().unwrap_or(start);
        for dir in search_start
            .ancestors()
            .filter(|dir| dir.file_name() != Some(OsStr::new(KBX_DIR)))
        {
            if let Some(config_path) = config_in(dir)? {
                let text = fs::read_to_string(&config_path)
                    .map_err(|e| ConfigError::Io(config_path.clone(), e))?;
                let config: Config =
                    toml::from_str(&text).map_err(|e| ConfigError::Toml(config_path.clone(), e))?;
                let base = config_base(&config_path);
                let root = canonical_path(&base.join(expand_home(&config.vault)))
                    .map_err(|e| ConfigError::Io(base.to_path_buf(), e))?;
                if let Some(clusters) = config.clusters.as_ref().filter(|c| c.is_active()) {
                    let resolved = resolve_clusters(
                        &root,
                        base,
                        &config,
                        clusters,
                        overrides.state_dir.as_deref(),
                        overrides.shared_dir.as_deref(),
                    )?;
                    return Ok(resolved.into_iter().map(|c| c.info).collect());
                }
                let project = Project::load_with(&config_path, search_start, &overrides)?;
                return Ok(vec![ClusterInfo {
                    name: "default".to_string(),
                    relative_path: ".".to_string(),
                    vault: project.vault.clone(),
                    state_dir: project.state_dir.clone(),
                    shared_dir: project
                        .shared_dir
                        .clone()
                        .unwrap_or_else(|| project.vault.join(DEFAULT_SHARED_DIR)),
                    ontology: project.ontology.clone(),
                }]);
            }
        }
        Err(ConfigError::NotInitialised)
    }

    /// Loads an isolated standalone cluster directory without requiring a
    /// `.kbx/kbx.toml` inside the synced vault folder (for daemon / sidecar use).
    pub fn load_standalone(
        root: &Path,
        overrides: &ProjectOverrides,
    ) -> Result<Project, ConfigError> {
        let vault = canonical_path(root).map_err(|e| ConfigError::Io(root.to_path_buf(), e))?;
        let shared_dir = overrides
            .shared_dir
            .clone()
            .map(|p| if p.is_absolute() { p } else { vault.join(p) })
            .unwrap_or_else(|| vault.join(DEFAULT_SHARED_DIR));
        let state_dir = overrides
            .state_dir
            .clone()
            .map(|p| if p.is_absolute() { p } else { vault.join(p) })
            .unwrap_or_else(|| vault.join(KBX_DIR));

        let shared_config_file = shared_dir.join(CONFIG_FILE);
        let (config, config_file) = if shared_config_file.is_file() {
            let text = fs::read_to_string(&shared_config_file)
                .map_err(|e| ConfigError::Io(shared_config_file.clone(), e))?;
            let config: Config = toml::from_str(&text)
                .map_err(|e| ConfigError::Toml(shared_config_file.clone(), e))?;
            (config, shared_config_file)
        } else {
            (standalone_default_config(), shared_config_file)
        };

        let ontology = if config.ontology != DEFAULT_ONTOLOGY {
            vault.join(expand_home(&config.ontology))
        } else {
            let shared_ont = shared_dir.join("ontology.yaml");
            let legacy_ont = vault.join(DEFAULT_ONTOLOGY);
            if shared_ont.is_file() || !legacy_ont.is_file() {
                shared_ont
            } else {
                legacy_ont
            }
        };

        Ok(Project {
            graph: state_dir.join("graph.sqlite"),
            state_dir,
            ontology,
            vault,
            config,
            config_file,
            cluster: overrides.cluster.clone(),
            shared_dir: Some(shared_dir),
        })
    }

    /// Whether the config file is at the root rather than in `.kbx/`. It still
    /// works there, and `kbx doctor` says to move it.
    pub fn config_at_root(&self) -> bool {
        self.config_file.is_file()
            && self.config_file.parent().and_then(Path::file_name) != Some(OsStr::new(KBX_DIR))
            && self
                .shared_dir
                .as_ref()
                .is_none_or(|sd| self.config_file.parent() != Some(sd.as_path()))
    }

    /// Moves a config file from the root into `.kbx/`, where it means the same.
    /// Refuses to replace one that's there. Returns where it went.
    pub fn move_config(&mut self) -> Result<PathBuf, ConfigError> {
        let base = config_base(&self.config_file).to_path_buf();
        let target = config_inside(&base);
        if target.exists() {
            return Err(ConfigError::TwoConfigs(target, self.config_file.clone()));
        }
        let folder = base.join(KBX_DIR);
        fs::create_dir_all(&folder).map_err(|e| ConfigError::Io(folder, e))?;
        fs::rename(&self.config_file, &target).map_err(|e| ConfigError::Io(target.clone(), e))?;
        self.config_file = target.clone();
        Ok(target)
    }

    /// Reads a `kbx.toml` using environment overrides.
    pub fn load(path: &Path) -> Result<Project, ConfigError> {
        Project::load_with(path, config_base(path), &ProjectOverrides::from_env())
    }

    /// Reads a `kbx.toml` with explicit runtime overrides and working directory
    /// `start` (used to infer the active cluster in multi-cluster configs).
    pub fn load_with(
        path: &Path,
        start: &Path,
        overrides: &ProjectOverrides,
    ) -> Result<Project, ConfigError> {
        let overrides = overrides.clone().with_env();
        let text = fs::read_to_string(path).map_err(|e| ConfigError::Io(path.into(), e))?;
        let config: Config =
            toml::from_str(&text).map_err(|e| ConfigError::Toml(path.into(), e))?;
        let base = config_base(path);
        let vault = base.join(expand_home(&config.vault));
        let vault = canonical_path(&vault).map_err(|e| ConfigError::Io(vault, e))?;

        if let Some(clusters) = config.clusters.as_ref().filter(|c| c.is_active()) {
            let resolved = resolve_clusters(
                &vault,
                base,
                &config,
                clusters,
                overrides.state_dir.as_deref(),
                overrides.shared_dir.as_deref(),
            )?;
            let selected = select_cluster(&resolved, start, overrides.cluster.as_deref())?;
            return Ok(build_cluster_project(path, &config, selected));
        }

        if let Some(cluster) = &overrides.cluster {
            return Err(ConfigError::NoClusters(cluster.clone()));
        }

        let state_dir = overrides
            .state_dir
            .clone()
            .or_else(|| {
                config.state_dir.as_deref().map(|s| {
                    let expanded = expand_home(s);
                    if expanded.is_absolute() {
                        expanded
                    } else {
                        base.join(expanded)
                    }
                })
            })
            .unwrap_or_else(|| vault.join(KBX_DIR));

        let shared_dir = overrides.shared_dir.clone().or_else(|| {
            config.shared_dir.as_deref().map(|s| {
                let expanded = expand_home(s);
                if expanded.is_absolute() {
                    expanded
                } else {
                    vault.join(expanded)
                }
            })
        });

        let ontology = if config.ontology == DEFAULT_ONTOLOGY {
            let legacy = vault.join(DEFAULT_ONTOLOGY);
            if !legacy.is_file()
                && let Some(sd) = &shared_dir
                && sd.join("ontology.yaml").is_file()
            {
                sd.join("ontology.yaml")
            } else {
                legacy
            }
        } else {
            vault.join(expand_home(&config.ontology))
        };

        Ok(Project {
            graph: state_dir.join("graph.sqlite"),
            state_dir,
            ontology,
            vault,
            config,
            config_file: path.into(),
            cluster: None,
            shared_dir,
        })
    }

    /// Creates [`state_dir`](Project::state_dir) if it does not yet exist.
    pub fn ensure_state_dir(&self) -> Result<(), ConfigError> {
        fs::create_dir_all(&self.state_dir).map_err(|e| ConfigError::Io(self.state_dir.clone(), e))
    }

    /// Path to `search-index.sqlite` inside [`state_dir`](Project::state_dir).
    pub fn search_index(&self) -> PathBuf {
        self.state_dir.join("search-index.sqlite")
    }

    /// Path to `search-cache.sqlite` inside [`state_dir`](Project::state_dir).
    pub fn search_cache(&self) -> PathBuf {
        self.state_dir.join("search-cache.sqlite")
    }

    /// Path to `judge-cache.json` inside [`state_dir`](Project::state_dir).
    pub fn probe_cache(&self) -> PathBuf {
        self.state_dir.join("judge-cache.json")
    }

    /// Path to `bakeoff.sqlite` inside [`state_dir`](Project::state_dir).
    pub fn bakeoff_db(&self) -> PathBuf {
        self.state_dir.join("bakeoff.sqlite")
    }

    /// Default path to the trained classifier JSON inside [`state_dir`](Project::state_dir).
    pub fn default_classifier_path(&self) -> PathBuf {
        self.state_dir.join("classifier.json")
    }

    /// Reads the cluster/vault ontology YAML, falling back to [`EXAMPLE_ONTOLOGY`]
    /// in cluster or standalone mode when no `ontology.yaml` has been written yet.
    pub fn read_ontology_or_default(&self) -> Result<String, ConfigError> {
        match fs::read_to_string(&self.ontology) {
            Ok(yaml) => Ok(yaml),
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    && (self.cluster.is_some() || self.shared_dir.is_some()) =>
            {
                Ok(EXAMPLE_ONTOLOGY.to_string())
            }
            Err(error) => Err(ConfigError::Io(self.ontology.clone(), error)),
        }
    }

    /// Reloads this project keeping its cluster, state_dir, and shared_dir overrides.
    pub fn reload(&self) -> Result<Project, ConfigError> {
        let overrides = ProjectOverrides {
            cluster: self.cluster.clone(),
            state_dir: Some(self.state_dir.clone()),
            shared_dir: self.shared_dir.clone(),
            root: Some(self.vault.clone()),
        };
        if self.config_file.is_file() && self.cluster.is_some() {
            // In multi-cluster mode, self.state_dir is already the per-cluster leaf;
            // re-read the root config with the cluster name and parent state dir.
            let parent_overrides = ProjectOverrides {
                cluster: self.cluster.clone(),
                state_dir: self.state_dir.parent().map(Path::to_path_buf),
                shared_dir: self.shared_dir.clone(),
                root: None,
            };
            let mut reloaded =
                Project::load_with(&self.config_file, &self.vault, &parent_overrides)?;
            reloaded.state_dir = self.state_dir.clone();
            reloaded.graph = self.graph.clone();
            return Ok(reloaded);
        }
        if self.config_file.is_file() {
            return Project::load_with(&self.config_file, &self.vault, &overrides);
        }
        Project::load_standalone(&self.vault, &overrides)
    }

    /// The QMD index this vault uses. The vault's own is named after where it
    /// is, not in `kbx.toml`, so two clones of a vault never share one.
    pub fn qmd_index(&self) -> String {
        self.config.qmd.index.clone().unwrap_or_else(|| {
            let digest = Sha256::digest(self.vault.to_string_lossy().as_bytes());
            let hex: String = digest[..6].iter().map(|b| format!("{b:02x}")).collect();
            format!("kbx-{hex}")
        })
    }

    /// What this vault leaves alone, as of now.
    pub fn exclusions(&self) -> Result<Exclusions, ExcludeError> {
        Exclusions::with_include(&self.vault, &self.config.exclude(), &self.config.include)
    }

    /// The QMD settings once every scope has a collection, as has a folder
    /// `include` brings notes back from, and nothing excluded has one. Nor has
    /// a folder whose markdown is all excluded, which would sit empty: it gets
    /// one once `include` brings a note back. A folder with no markdown yet
    /// keeps its collection, ready for the notes written there. With no scopes
    /// there's one collection for the vault, which reaches them already.
    pub fn planned_qmd(&self) -> Result<Qmd, ConfigError> {
        let exclusions = self.exclusions()?;
        let roots = self.config.qmd.roots.values();
        let emptied: Vec<&String> = (self.config.scopes.iter().chain(roots))
            .filter(|folder| *folder != ".")
            .filter(|folder| emptied_folder(&self.vault, &exclusions, folder).is_some())
            .collect();
        let allowed =
            |folder: &String| exclusions.why(folder, true).is_none() && !emptied.contains(&folder);
        let mut scopes = self.config.scopes.clone();
        scopes.retain(allowed);
        let scoped = !self.config.scopes.is_empty();
        if scoped {
            let restored = exclusions.restored_folders().into_iter();
            let restored: Vec<String> = restored.filter(|f| !scopes.contains(f)).collect();
            scopes.extend(restored);
        }
        let mut qmd = self.config.qmd.clone();
        let roots = &self.config.qmd.roots;
        qmd.collections
            .retain(|name| roots.get(name).is_none_or(allowed));
        qmd.roots.retain(|_, root| allowed(root));
        // Scopes that are all ruled out leave a vault with scopes, not one
        // without: a collection for its root would read them twice once back.
        if scoped && scopes.is_empty() {
            qmd.roots.retain(|_, root| root != ".");
            let roots = &qmd.roots;
            qmd.collections.retain(|name| roots.contains_key(name));
            return Ok(qmd);
        }
        Ok(qmd.with_scopes(&scopes))
    }

    /// The collections `kbx suggest` searches: [`Qmd::searched`], without any
    /// that `exclusions` has since ruled out.
    pub fn searched(&self, exclusions: &Exclusions) -> BTreeMap<String, String> {
        let mut roots = self.config.qmd.searched();
        roots.retain(|_, root| exclusions.why(root, true).is_none());
        roots
    }

    /// Records [`planned_qmd`](Project::planned_qmd) in `kbx.toml`, keeping
    /// the rest of the file as it is. Returns whether anything changed.
    pub fn record_collections(&mut self) -> Result<bool, ConfigError> {
        let planned = self.planned_qmd()?;
        if planned == self.config.qmd {
            return Ok(false);
        }
        let path = &self.config_file;
        let text = fs::read_to_string(path).map_err(|e| ConfigError::Io(path.clone(), e))?;
        let mut document: DocumentMut = text
            .parse()
            .map_err(|e| ConfigError::TomlEdit(path.clone(), e))?;
        let entry = document.entry("qmd");
        let qmd = entry.or_insert_with(|| value(InlineTable::new()));
        if let Some(table) = qmd.as_table_like_mut() {
            table.insert("collections", value(name_list(&planned.collections)));
            table.insert("roots", value(root_table(&planned.roots)));
        }
        fs::write(path, document.to_string()).map_err(|e| ConfigError::Io(path.clone(), e))?;
        self.config.qmd = planned;
        Ok(true)
    }
}

/// The config file of `dir`: `.kbx/kbx.toml`, or else `kbx.toml`.
fn config_in(dir: &Path) -> Result<Option<PathBuf>, ConfigError> {
    let inside = config_inside(dir);
    let root = dir.join(CONFIG_FILE);
    match (inside.is_file(), root.is_file()) {
        (true, true) => Err(ConfigError::TwoConfigs(inside, root)),
        (true, false) => Ok(Some(inside)),
        (false, true) => Ok(Some(root)),
        (false, false) => Ok(None),
    }
}

/// Where the config file of `dir` belongs.
fn config_inside(dir: &Path) -> PathBuf {
    dir.join(KBX_DIR).join(CONFIG_FILE)
}

/// The folder a config file's relative paths start at. The file means the same
/// in `.kbx/` as at the root, so moving it there takes no edit.
fn config_base(path: &Path) -> &Path {
    let folder = path.parent().unwrap_or(Path::new("."));
    match folder.file_name() == Some(OsStr::new(KBX_DIR)) {
        true => folder.parent().unwrap_or(folder),
        false => folder,
    }
}

fn name_list(names: &[String]) -> Array {
    names.iter().map(String::as_str).collect()
}

fn root_table(roots: &BTreeMap<String, String>) -> InlineTable {
    let mut table = InlineTable::new();
    for (name, root) in roots {
        table.insert(name, root.as_str().into());
    }
    table
}

/// Sets up `dir` as a vault: `.kbx/` with `kbx.toml`, the ontology and the
/// database in it, and nothing else. Never overwrites a file, so running it
/// again changes nothing, and a `kbx.toml` at the root stays in use. `ontology`
/// is used where it is, relative to `dir`, rather than copied, and `search` is
/// what a new `kbx.toml` says.
pub fn init(
    dir: &Path,
    ontology: Option<&Path>,
    search: Search,
) -> Result<InitReport, ConfigError> {
    let found = config_in(dir)?;
    let exists = found.is_some();
    let config_path = found.unwrap_or_else(|| config_inside(dir));
    if exists && ontology.is_some() {
        return Err(ConfigError::AlreadyInitialised);
    }
    if let Some(path) = ontology {
        let full = dir.join(path);
        let yaml = fs::read_to_string(&full).map_err(|e| ConfigError::Io(full.clone(), e))?;
        Ontology::parse(&yaml).map_err(|e| ConfigError::Ontology(full, e))?;
    }

    let kbx_dir = dir.join(KBX_DIR);
    fs::create_dir_all(&kbx_dir).map_err(|e| ConfigError::Io(kbx_dir, e))?;
    let mut report = InitReport {
        config: false,
        ontology: false,
        skipped: Vec::new(),
    };
    if !exists {
        let name = ontology.map_or(DEFAULT_ONTOLOGY.into(), |path| path.to_string_lossy());
        let exclude = default_exclude();
        let exclusions = Exclusions::new(dir, &exclude)?;
        let mut scopes = Vec::new();
        for folder in top_level_folders(dir)? {
            match exclusions.why(&folder, true) {
                Some(why) => report.skipped.push((folder, why)),
                None => scopes.push(folder),
            }
        }
        let text = config_text(&name, &scopes, &exclude, search);
        fs::write(&config_path, text).map_err(|e| ConfigError::Io(config_path.clone(), e))?;
        report.config = true;

        let example = dir.join(DEFAULT_ONTOLOGY);
        if ontology.is_none() && !example.exists() {
            fs::write(&example, EXAMPLE_ONTOLOGY).map_err(|e| ConfigError::Io(example, e))?;
            report.ontology = true;
        }
    }

    let project = Project::load(&config_path)?;
    Graph::open(&project.graph).map_err(|e| ConfigError::Database(project.graph, e))?;
    Ok(report)
}

/// The §10 layout. Written by hand to keep its order and spacing, which
/// `toml` serialization would lose.
fn config_text(ontology: &str, scopes: &[String], exclude: &[String], search: Search) -> String {
    let qmd = Qmd::default().with_scopes(scopes);
    let scope_table = scope_text(scopes);
    let default_type = Value::from(DEFAULT_CLASS);
    let collections = name_list(&qmd.collections);
    let roots = root_table(&qmd.roots);
    let scopes = Value::from(scopes.to_vec());
    let exclude = Value::from(exclude.to_vec());
    let ontology = Value::from(ontology);
    let (search, other) = match search {
        Search::Qmd => ("qmd", "builtin"),
        Search::Builtin => ("builtin", "qmd"),
    };
    format!(
        r#"vault = "."
scopes = {scopes}  # top-level folders = ACL scopes
# Never read, indexed or shown to a judge, like .gitignore and hidden folders.
# .gitignore patterns from the vault root; see docs/excluding.md.
exclude = {exclude}
ontology = {ontology}
search = "{search}"  # or "{other}"
qmd = {{ bin = "qmd", collections = {collections}, roots = {roots} }}
default_type = {default_type}  # the class of a note with no `type` key
{scope_table}
[judge]
order = ["agy-cli", "claude-cli", "codex-cli", "ollama", "llama-server"]
batch = 20
# Budgets price AGY's or Codex's tokens at `rates`, in USD per million tokens. To set them:
# codex = {{ model = "gpt-6-luna", rates = {{ input = 0.10, cached_input = 0.01, output = 0.50 }} }}
agy    = {{ model = "gemini-helium-medium" }}
claude = {{ model = "haiku" }}
codex  = {{ model = "gpt-6-luna" }}
ollama = {{ model = "qwen3:14b", host = "http://127.0.0.1:11434" }}
llama_server = {{ host = "http://127.0.0.1:8080" }}

[judge.overrides]

# kbx keeps accepted relations in .kbx and leaves your notes alone. To write them
# into frontmatter instead, see docs/frontmatter-writer.md:
# [write]
# frontmatter = true
"#
    )
}

/// A `[scope]` table giving each scope the global class, for editing later.
fn scope_text(scopes: &[String]) -> String {
    if scopes.is_empty() {
        return String::new();
    }
    let class = Value::from(DEFAULT_CLASS);
    let mut text = "\n[scope]  # per-scope `default_type`\n".to_string();
    for scope in scopes {
        let key = Key::new(scope.as_str());
        text.push_str(&format!("{key} = {{ default_type = {class} }}\n"));
    }
    text
}

/// The folders directly in `dir`, but for the one kbx made.
fn top_level_folders(dir: &Path) -> Result<Vec<String>, ConfigError> {
    let entries = fs::read_dir(dir).map_err(|e| ConfigError::Io(dir.into(), e))?;
    let mut folders = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| ConfigError::Io(dir.into(), e))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.path().is_dir() && name != ".kbx" {
            folders.push(name);
        }
    }
    folders.sort();
    Ok(folders)
}

fn expand_home(path: &str) -> PathBuf {
    let home = env::var_os("HOME").or_else(|| env::var_os("USERPROFILE"));
    match (path.strip_prefix('~'), home) {
        (Some(rest), Some(home)) if rest.is_empty() || rest.starts_with(['/', '\\']) => {
            PathBuf::from(home).join(rest.trim_start_matches(['/', '\\']))
        }
        _ => PathBuf::from(path),
    }
}

fn non_empty_env(name: &str) -> Option<String> {
    env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn standalone_default_config() -> Config {
    Config {
        vault: ".".to_string(),
        scopes: Vec::new(),
        exclude: Some(DEFAULT_CLUSTER_EXCLUDE.map(String::from).to_vec()),
        include: Vec::new(),
        default_type: default_type(),
        scope: BTreeMap::new(),
        ontology: DEFAULT_ONTOLOGY.to_string(),
        state_dir: None,
        shared_dir: Some(DEFAULT_SHARED_DIR.to_string()),
        clusters: None,
        search: Some(Search::Builtin),
        qmd: Qmd::default(),
        judge: JudgeConfig::default(),
        write: WriteConfig::default(),
        generators: GeneratorsConfig::default(),
    }
}

struct ResolvedCluster {
    info: ClusterInfo,
    exclude: Vec<String>,
    default_type: Option<String>,
}

fn sanitize_cluster_slug(name: &str) -> String {
    // Plain lowercase ASCII [a-z0-9-] (standard org slugs, with no underscore,
    // punctuation, or case ambiguity) maps bijectively to itself.
    let simple = !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if simple {
        return name.to_string();
    }
    // Any other cluster name gets a readable lowercase prefix plus a 12-hex-char
    // SHA-256 suffix of the exact raw name. Because `_` never appears in the
    // simple branch, the two spaces are disjoint and names like `org.a`, `org_a`,
    // and `OrgA` never collide even on case-insensitive filesystems.
    let mut prefix = String::with_capacity(name.len());
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' {
            prefix.push(ch.to_ascii_lowercase());
        } else {
            prefix.push('_');
        }
    }
    let trimmed = prefix.trim_matches('_');
    let base = if trimmed.is_empty() {
        "cluster"
    } else {
        trimmed
    };
    let digest = Sha256::digest(name.as_bytes());
    let hex: String = digest[..6].iter().map(|b| format!("{b:02x}")).collect();
    format!("{base}_{hex}")
}

fn resolve_clusters(
    root: &Path,
    config_base_dir: &Path,
    config: &Config,
    clusters: &ClustersConfig,
    override_state_dir: Option<&Path>,
    override_shared_dir: Option<&Path>,
) -> Result<Vec<ResolvedCluster>, ConfigError> {
    let base_state_dir = override_state_dir
        .map(Path::to_path_buf)
        .or_else(|| {
            config.state_dir.as_deref().map(|s| {
                let expanded = expand_home(s);
                if expanded.is_absolute() {
                    expanded
                } else {
                    config_base_dir.join(expanded)
                }
            })
        })
        .unwrap_or_else(|| root.join(KBX_DIR).join("clusters"));

    let default_shared = clusters
        .shared_dir
        .as_deref()
        .or(config.shared_dir.as_deref())
        .unwrap_or(DEFAULT_SHARED_DIR);

    // 1. Collect explicit entries first (by relative slash path).
    let mut by_rel: BTreeMap<String, (Option<String>, Option<&ClusterEntry>, PathBuf)> =
        BTreeMap::new();
    for (name, entry) in &clusters.entries {
        let rel_raw = entry.path.as_deref().unwrap_or(name.as_str());
        let raw_dir = root.join(rel_raw);
        let canon = canonical_path(&raw_dir).map_err(|e| ConfigError::Io(raw_dir.clone(), e))?;
        if !canon.starts_with(root) {
            return Err(ConfigError::ClusterOutsideRoot(
                name.clone(),
                rel_raw.to_string(),
            ));
        }
        let rel = slash_path(canon.strip_prefix(root).unwrap_or(Path::new(rel_raw)));
        by_rel.insert(rel, (Some(name.clone()), Some(entry), canon));
    }

    // 2. Discover folders from glob patterns (e.g. `personal`, `organizations/*`).
    for pattern in &clusters.discover {
        let trimmed = pattern.trim().trim_matches('/');
        if trimmed.is_empty() {
            continue;
        }
        if let Some(prefix) = trimmed.strip_suffix("/*") {
            let parent = root.join(prefix);
            if !parent.is_dir() {
                continue;
            }
            let entries = fs::read_dir(&parent).map_err(|e| ConfigError::Io(parent.clone(), e))?;
            let mut dirs = Vec::new();
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') {
                    continue;
                }
                let path = entry.path();
                if path.is_dir() {
                    dirs.push(path);
                }
            }
            dirs.sort();
            for dir in dirs {
                let Ok(canon) = canonical_path(&dir) else {
                    continue;
                };
                if !canon.starts_with(root) {
                    continue;
                }
                let rel = slash_path(canon.strip_prefix(root).unwrap_or(&dir));
                by_rel.entry(rel).or_insert((None, None, canon));
            }
        } else if trimmed == "*" {
            let entries = fs::read_dir(root).map_err(|e| ConfigError::Io(root.to_path_buf(), e))?;
            let mut dirs = Vec::new();
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') {
                    continue;
                }
                let path = entry.path();
                if path.is_dir() {
                    dirs.push(path);
                }
            }
            dirs.sort();
            for dir in dirs {
                let Ok(canon) = canonical_path(&dir) else {
                    continue;
                };
                if !canon.starts_with(root) {
                    continue;
                }
                let rel = slash_path(canon.strip_prefix(root).unwrap_or(&dir));
                by_rel.entry(rel).or_insert((None, None, canon));
            }
        } else {
            let dir = root.join(trimmed);
            if !dir.is_dir() {
                continue;
            }
            let canon = canonical_path(&dir).map_err(|e| ConfigError::Io(dir.clone(), e))?;
            if !canon.starts_with(root) {
                return Err(ConfigError::ClusterOutsideRoot(
                    trimmed.to_string(),
                    trimmed.to_string(),
                ));
            }
            let rel = slash_path(canon.strip_prefix(root).unwrap_or(&dir));
            by_rel.entry(rel).or_insert((None, None, canon));
        }
    }

    // 3. Assign unambiguous canonical names: explicit entry names first, then
    //    short basename if unique across all clusters, else full relative path.
    let mut basename_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut explicit_names: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (rel, (explicit, _, _)) in &by_rel {
        if let Some(name) = explicit {
            explicit_names.insert(name.clone());
        } else {
            let base = rel.rsplit('/').next().unwrap_or(rel).to_string();
            *basename_counts.entry(base).or_default() += 1;
        }
    }

    let mut base_exclude = config.exclude();
    for pat in clusters.extra_exclude() {
        if !base_exclude.iter().any(|existing| existing == &pat) {
            base_exclude.push(pat);
        }
    }

    let mut out = Vec::new();
    for (rel, (explicit, entry, vault)) in by_rel {
        let name = if let Some(explicit) = explicit {
            explicit
        } else {
            let base = rel.rsplit('/').next().unwrap_or(&rel).to_string();
            if basename_counts.get(&base).copied().unwrap_or(0) == 1
                && !explicit_names.contains(&base)
            {
                base
            } else {
                rel.clone()
            }
        };

        let slug = sanitize_cluster_slug(&name);
        let state_dir = base_state_dir.join(&slug);
        let shared_dir = if let Some(sd) = override_shared_dir {
            if sd.is_absolute() {
                sd.to_path_buf()
            } else {
                vault.join(sd)
            }
        } else if let Some(sd) = entry.and_then(|e| e.shared_dir.as_deref()) {
            let expanded = expand_home(sd);
            if expanded.is_absolute() {
                expanded
            } else {
                vault.join(expanded)
            }
        } else {
            let expanded = expand_home(default_shared);
            if expanded.is_absolute() {
                expanded.join(&slug)
            } else {
                vault.join(expanded)
            }
        };

        let ontology = if let Some(ont) = entry.and_then(|e| e.ontology.as_deref()) {
            vault.join(expand_home(ont))
        } else {
            let shared_ont = shared_dir.join("ontology.yaml");
            let legacy_ont = vault.join(DEFAULT_ONTOLOGY);
            if shared_ont.is_file() || !legacy_ont.is_file() {
                shared_ont
            } else {
                legacy_ont
            }
        };

        let mut exclude = base_exclude.clone();
        if let Some(entry) = entry {
            for pat in &entry.exclude {
                if !exclude.iter().any(|existing| existing == pat) {
                    exclude.push(pat.clone());
                }
            }
        }

        out.push(ResolvedCluster {
            info: ClusterInfo {
                name,
                relative_path: rel,
                vault,
                state_dir,
                shared_dir,
                ontology,
            },
            exclude,
            default_type: entry.and_then(|e| e.default_type.clone()),
        });
    }
    out.sort_by(|a, b| a.info.name.cmp(&b.info.name));
    Ok(out)
}

fn select_cluster<'a>(
    clusters: &'a [ResolvedCluster],
    start: &Path,
    requested: Option<&str>,
) -> Result<&'a ResolvedCluster, ConfigError> {
    let available = clusters
        .iter()
        .map(|c| c.info.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    if let Some(req) = requested {
        let req_norm = req.trim().trim_matches('/');
        return clusters
            .iter()
            .find(|c| c.info.name == req_norm || c.info.relative_path == req_norm)
            .ok_or_else(|| {
                ConfigError::UnknownCluster(
                    req.to_string(),
                    if available.is_empty() {
                        "none".to_string()
                    } else {
                        available
                    },
                )
            });
    }
    let start_canon = canonical_path(start).unwrap_or_else(|_| start.to_path_buf());
    // Pick the deepest cluster folder containing `start_canon`.
    let inferred = clusters
        .iter()
        .filter(|c| start_canon.starts_with(&c.info.vault))
        .max_by_key(|c| c.info.vault.components().count());
    match inferred {
        Some(cluster) => Ok(cluster),
        None => Err(ConfigError::AmbiguousCluster(if available.is_empty() {
            "none found".to_string()
        } else {
            available
        })),
    }
}

fn build_cluster_project(
    config_file: &Path,
    root_config: &Config,
    cluster: &ResolvedCluster,
) -> Project {
    let mut cfg = root_config.clone();
    cfg.vault = ".".to_string();
    cfg.scopes = Vec::new();
    cfg.exclude = Some(cluster.exclude.clone());
    if let Some(dt) = &cluster.default_type {
        cfg.default_type = dt.clone();
    }
    // Load optional per-cluster kbx.toml overrides if present in shared_dir.
    let cluster_cfg_path = cluster.info.shared_dir.join(CONFIG_FILE);
    if cluster_cfg_path.is_file()
        && let Ok(text) = fs::read_to_string(&cluster_cfg_path)
        && let Ok(local_cfg) = toml::from_str::<Config>(&text)
    {
        if local_cfg.exclude.is_some() {
            let mut merged = cluster.exclude.clone();
            for pat in local_cfg.exclude() {
                if !merged.iter().any(|existing| existing == &pat) {
                    merged.push(pat);
                }
            }
            cfg.exclude = Some(merged);
        }
        if !local_cfg.include.is_empty() {
            cfg.include = local_cfg.include;
        }
        if local_cfg.default_type != DEFAULT_CLASS {
            cfg.default_type = local_cfg.default_type;
        }
        if !local_cfg.scope.is_empty() {
            cfg.scope = local_cfg.scope;
        }
        if !local_cfg.judge.overrides.is_empty() {
            cfg.judge.overrides = local_cfg.judge.overrides;
        }
    }

    Project {
        config: cfg,
        config_file: config_file.to_path_buf(),
        vault: cluster.info.vault.clone(),
        ontology: cluster.info.ontology.clone(),
        graph: cluster.info.state_dir.join("graph.sqlite"),
        state_dir: cluster.info.state_dir.clone(),
        cluster: Some(cluster.info.name.clone()),
        shared_dir: Some(cluster.info.shared_dir.clone()),
    }
}

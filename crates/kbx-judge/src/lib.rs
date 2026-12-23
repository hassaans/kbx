//! LLM judge backends for kbx.
//!
//! A [`Judge`] answers a batch of [`CandidateView`]s with [`Verdict`]s.
//! [`AgyCli`], [`ClaudeCli`] and [`CodexCli`] shell out to the logged-in cloud
//! CLIs, and [`Ollama`] and [`LlamaServer`] talk to a local model over HTTP,
//! all with the system prompt and schema from [`JudgeContext`]. [`views`] builds
//! the batch items, [`first_ready`] picks a backend, [`route`] shares the pairs
//! out between it and the backends `[judge.overrides]` pins folders to, and
//! [`judge_all`] runs the batches and stores what comes back in the `verdicts`
//! table. It works through the trait alone, so any backend gets the verdict
//! cache, the retry and the budget. This crate never prints.
//!
//! What's in a note goes to a backend, on stdin or in a request body, and
//! nowhere else: not to a file, not to a log, not into an error, and not
//! through a proxy.

mod agy;
mod batch;
mod cache;
mod classifier;
mod classify;
mod claude;
mod codex;
mod http;
mod ledger;
mod llama_server;
mod ollama;
mod process;
mod prompt;
mod propose;
mod route;
mod run;
mod verdict;

use std::fmt;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

pub use agy::AgyCli;
pub use batch::{CandidateView, NoteView, Views, view_tokens, views, why_proposed};
pub use cache::{CACHE_FILE, CACHE_FILENAME, ProbeCache};
pub use classifier::{
    ClassifierJudge, ClassifierModel, DEFAULT_L2, DEFAULT_MIN_CONFIDENCE, TrainingExample,
    TrainingMetrics, cosine_between, extract_features, load_note_vectors, load_note_vectors_from,
    train_classifier,
};
pub use classify::{TypeConfirmReport, confirm_type_proposals, confirm_type_proposals_budgeted};
pub use claude::ClaudeCli;
pub use codex::CodexCli;
pub use llama_server::LlamaServer;
pub use ollama::Ollama;
pub use prompt::{JudgeContext, SCHEMA, SYSTEM_PROMPT, pair_prompt_hash, prompt_hash};
pub use propose::propose_ontology;
pub use route::{Assignment, Routes, route};
pub use run::{
    Plan, Selection, Tally, backend, backend_in_state, backend_with_model,
    backend_with_model_in_state, backends, backends_in_state, first_ready, judge_all,
    judge_cascading, pending, pinned_backends, pinned_backends_in_state,
};
pub use verdict::{Decision, Verdict};

/// A judge of link candidates.
#[async_trait]
pub trait Judge: Send + Sync {
    /// Which backend this is.
    fn id(&self) -> JudgeId;
    /// The model as configured, which is what `verdicts.model` holds. It is
    /// known before a call, so a verdict can be looked up without making one.
    fn model(&self) -> &str;
    /// Whether [`Judge::judge`] can be expected to work right now.
    async fn available(&self) -> Availability;
    /// Judges every pair in `batch`, or fails as a whole. A failure that still
    /// cost money says how much, see [`JudgeError::billed`].
    async fn judge(
        &self,
        batch: &[CandidateView],
        ctx: &JudgeContext,
    ) -> Result<Vec<Verdict>, JudgeError>;
    /// Runs one schema-constrained JSON completion (used by `kbx ontology infer
    /// --propose` over compact schema stats, never note bodies).
    async fn complete_json(
        &self,
        _system: &str,
        _user: &str,
        _schema: &str,
    ) -> Result<serde_json::Value, JudgeError> {
        Err(JudgeError::Failed(
            self.id(),
            "structured JSON synthesis is not supported by this backend".to_string(),
        ))
    }
    /// As [`Judge::complete_json`], also returning the actual reported cost in
    /// USD when the backend prices calls.
    async fn complete_json_billed(
        &self,
        system: &str,
        user: &str,
        schema: &str,
    ) -> Result<(serde_json::Value, Option<f64>), JudgeError> {
        self.complete_json(system, user, schema)
            .await
            .map(|value| (value, None))
    }
    /// What a call on `batch` should cost, in USD, for a budget to go by until
    /// a call has been priced. A local backend costs nothing.
    fn quote(&self, _batch: &[CandidateView], _ctx: &JudgeContext) -> f64 {
        0.0
    }
    /// What a [`Judge::complete_json`] call with the given `system`, `user`,
    /// `schema`, and expected `output_tokens` should cost, in USD.
    fn quote_json(&self, _system: &str, _user: &str, _schema: &str, _output_tokens: i64) -> f64 {
        0.0
    }
    /// What the next [`Judge::available`] should cost, in USD: nothing unless
    /// it would call a paid model.
    fn probe_quote(&self) -> f64 {
        0.0
    }
    /// Minimum probability threshold for a confidence-gated pre-filter backend
    /// (such as [`ClassifierJudge`]). Pairs below this threshold fall through to
    /// the next ready backend in `[judge].order`. LLM backends return `None`.
    fn min_confidence(&self) -> Option<f64> {
        None
    }
    /// What [`Judge::available`] has spent so far, in USD.
    fn probe_spend(&self) -> f64 {
        0.0
    }
}

/// A judge backend's name, as used in `--judge`, `kbx.toml` and `verdicts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JudgeId {
    /// The Antigravity CLI (`agy`).
    AgyCli,
    /// The Claude Code CLI.
    ClaudeCli,
    /// The Codex CLI.
    CodexCli,
    /// A local Ollama server.
    Ollama,
    /// A local llama.cpp server.
    LlamaServer,
    /// Optional local trained classifier (active only when configured under
    /// `[judge.classifier]`).
    Classifier,
}

impl JudgeId {
    /// Every standard LLM backend, in the default order.
    pub const ALL: [JudgeId; 5] = [
        JudgeId::AgyCli,
        JudgeId::ClaudeCli,
        JudgeId::CodexCli,
        JudgeId::Ollama,
        JudgeId::LlamaServer,
    ];

    /// The name.
    pub fn as_str(self) -> &'static str {
        match self {
            JudgeId::AgyCli => "agy-cli",
            JudgeId::ClaudeCli => "claude-cli",
            JudgeId::CodexCli => "codex-cli",
            JudgeId::Ollama => "ollama",
            JudgeId::LlamaServer => "llama-server",
            JudgeId::Classifier => "classifier",
        }
    }

    /// The backend called `name`, if this build has it.
    pub fn parse(name: &str) -> Option<JudgeId> {
        if name == "agy" {
            return Some(JudgeId::AgyCli);
        }
        if name == JudgeId::Classifier.as_str() {
            return Some(JudgeId::Classifier);
        }
        JudgeId::ALL.into_iter().find(|id| id.as_str() == name)
    }
}

impl fmt::Display for JudgeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad(self.as_str())
    }
}

/// Whether a backend can be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Availability {
    /// It answered.
    Ready,
    /// It's installed, but has no working login.
    NotLoggedIn,
    /// It isn't on `PATH`, or the model it was asked for isn't pulled.
    NotInstalled,
    /// It didn't answer in time.
    Unreachable,
}

impl fmt::Display for Availability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad(match self {
            Availability::Ready => "Ready",
            Availability::NotLoggedIn => "NotLoggedIn",
            Availability::NotInstalled => "NotInstalled",
            Availability::Unreachable => "Unreachable",
        })
    }
}

/// Why a batch has no verdicts.
#[derive(Debug, thiserror::Error)]
pub enum JudgeError {
    /// The login stopped working, so other batches would fail too.
    #[error("{0} is not logged in")]
    NotLoggedIn(JudgeId),
    /// The backend reported a failure, or couldn't be run.
    #[error("{0} failed: {1}")]
    Failed(JudgeId, String),
    /// The backend didn't finish in time.
    #[error("{0} timed out")]
    TimedOut(JudgeId),
    /// The backend answered, but not with what was asked for. The reason never
    /// quotes the response.
    #[error("{0} returned a malformed response: {1}")]
    Malformed(JudgeId, String),
    /// The database failed.
    #[error("database: {0}")]
    Database(#[from] rusqlite::Error),
    /// A failure the backend still charged for, in USD: it read the batch, then
    /// answered with something unusable.
    #[error("{1}")]
    Billed(f64, Box<JudgeError>),
}

impl JudgeError {
    /// This failure, having cost `cost_usd`.
    pub fn billed(self, cost_usd: Option<f64>) -> JudgeError {
        match cost_usd {
            Some(cost) if cost > 0.0 => JudgeError::Billed(cost, Box::new(self)),
            _ => self,
        }
    }

    /// The failure itself, and what it cost if that's known.
    fn unbilled(self) -> (JudgeError, Option<f64>) {
        match self {
            JudgeError::Billed(cost, error) => (*error, Some(cost)),
            error => (error, None),
        }
    }
}

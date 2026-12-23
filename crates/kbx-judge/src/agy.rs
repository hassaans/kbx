use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use kbx_core::{Rates, find_on_path};
use serde_json::{Value, json};
use tracing::warn;

use crate::ledger::{quote, quote_text};
use crate::process::{
    BATCH_TIMEOUT, Finished, PROBE_TIMEOUT, RunError, STDERR_ONLY, Workspace, brief,
    means_logged_out, run,
};
use crate::verdict::{Spend, read_answer};
use crate::{
    Availability, CandidateView, Judge, JudgeContext, JudgeError, JudgeId, ProbeCache, Verdict,
};

const PROGRAM: &str = "agy";
const ID: JudgeId = JudgeId::AgyCli;

/// The model when neither `KBX_AGY_MODEL` nor `kbx.toml` names one.
pub(crate) const DEFAULT_MODEL: &str = "gemini-helium-medium";

/// About what a probe reads: `agy` loads its CLI agent context even in an
/// empty working directory.
const PROBE_INPUT_TOKENS: i64 = 14_000;
const PROBE_OUTPUT_TOKENS: i64 = 120;

const PROBE_PROMPT: &str = "reply with ok";
const PROBE_SCHEMA: &str = r#"{"type":"object","properties":{"ok":{"type":"boolean"}},"required":["ok"],"additionalProperties":false}"#;

/// Strict zero-tool session settings passed via `--settings <file>`: denies
/// every shell, filesystem, URL, browser, and MCP action so `agy` acts strictly
/// as a stateless structured-output LLM API with no tool permissions.
const DENY_ALL_SETTINGS: &str = r#"{
  "agentMode": "",
  "toolPermission": "strict",
  "allowNonWorkspaceAccess": false,
  "disableSlashCommands": true,
  "permissions": {
    "allow": [],
    "ask": [],
    "deny": [
      "command(*)",
      "read_file(*)",
      "write_file(*)",
      "read_url(*)",
      "execute_url(*)",
      "download_url(*)",
      "mcp(*)"
    ]
  }
}"#;

/// The Antigravity CLI, `agy --input-format stream-json --output-format stream-json`.
#[derive(Debug, Clone)]
pub struct AgyCli {
    model: String,
    rates: Option<Rates>,
    cache: ProbeCache,
    probes_usd: Arc<Mutex<f64>>,
}

/// What a `--output-format stream-json` event stream came to.
#[derive(Debug, Default, PartialEq)]
struct Turn {
    /// Parsed `structured_output` from the terminal `result` event, if present.
    structured_output: Option<Value>,
    /// Raw `response` text from the terminal `result` event.
    response: Option<String>,
    /// Terminal `status` (`"SUCCESS"`, `"ERROR"`, ...).
    status: Option<String>,
    /// `error` message from the terminal `result` event, if present.
    failure: Option<String>,
    /// `usage.input_tokens` from the terminal `result` event.
    input_tokens: Option<i64>,
    /// `usage.cache_read_tokens` from the terminal `result` event.
    cached_tokens: Option<i64>,
    /// `usage.output_tokens` from the terminal `result` event.
    output_tokens: Option<i64>,
    /// Whether a terminal `result` event arrived.
    completed: bool,
    /// True if any tool-call step/event was emitted in the stream.
    tool_used: bool,
}

impl AgyCli {
    /// A backend that asks for `model`, optionally priced at `rates`, with its
    /// probes kept in `cache`.
    pub fn new(model: String, rates: Option<Rates>, cache: ProbeCache) -> AgyCli {
        AgyCli {
            model,
            rates,
            cache,
            probes_usd: Arc::default(),
        }
    }

    /// Headless zero-tool streaming invocation: runs in an empty temp folder
    /// outside the vault with `--no-server`, `--disable-slash-commands`, and
    /// strict deny-all `--settings` so no workspace hooks, skills, AGENTS.md,
    /// shared server, or tools can be invoked. Prompts go strictly over stdin
    /// as NDJSON.
    fn args(&self, workspace: &Workspace) -> Result<Vec<String>, JudgeError> {
        let schema = workspace.schema_file().display().to_string();
        let settings = workspace
            .write_file("agy-settings.json", DENY_ALL_SETTINGS)
            .map_err(|error| JudgeError::Failed(ID, error.to_string()))?
            .display()
            .to_string();
        Ok([
            "--no-server",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--disable-slash-commands",
            "--settings",
            &settings,
            "--json-schema",
            &schema,
            "--model",
            &self.model,
        ]
        .map(String::from)
        .to_vec())
    }

    /// Only ever rules a login out. `agy login --status` exits 0 when signed
    /// in and 1 otherwise; an older CLI that doesn't know `--status` falls
    /// through to the probe.
    async fn logged_out(&self, program: &Path, workspace: &Workspace) -> bool {
        let cwd = workspace.cwd();
        let status = run(program, ["login", "--status"], &cwd, b"", PROBE_TIMEOUT);
        status.await.is_ok_and(|finished| {
            if finished.success {
                return false;
            }
            let said = format!("{}{}", finished.stdout, finished.stderr).to_lowercase();
            means_logged_out(&said)
                || (!said.contains("unknown flag") && !said.contains("flag provided"))
        })
    }

    /// Adds a probe's cost to what's been spent, and reads its result.
    fn charge_probe(&self, finished: &Finished) -> Result<Value, JudgeError> {
        let turn = events(&finished.stdout);
        let cost = priced(&turn, self.rates).unwrap_or(0.0);
        *self.probes_usd.lock().expect("never poisoned") += cost;
        validate_turn(finished, turn).and_then(answer_of)
    }

    async fn probe(&self, program: &Path, workspace: &Workspace) -> Availability {
        let Ok(args) = self.args(workspace) else {
            return Availability::Unreachable;
        };
        let cwd = workspace.cwd();
        let input = stream_input(PROBE_PROMPT);
        match run(program, args, &cwd, &input, PROBE_TIMEOUT).await {
            Ok(finished) => match self.charge_probe(&finished) {
                Ok(_) => Availability::Ready,
                Err(error) => {
                    warn!("the agy-cli probe failed: {error}");
                    if matches!(&error, JudgeError::Failed(_, msg) if msg.to_lowercase().contains("not recognized as a known model"))
                    {
                        Availability::NotInstalled
                    } else {
                        Availability::NotLoggedIn
                    }
                }
            },
            Err(RunError::TimedOut) => Availability::Unreachable,
            Err(RunError::Spawn(_)) => Availability::NotInstalled,
        }
    }
}

#[async_trait]
impl Judge for AgyCli {
    fn id(&self) -> JudgeId {
        ID
    }

    fn model(&self) -> &str {
        &self.model
    }

    async fn available(&self) -> Availability {
        let Some(program) = find_on_path(PROGRAM) else {
            return Availability::NotInstalled;
        };
        let Ok(workspace) = Workspace::new("", PROBE_SCHEMA) else {
            return Availability::Unreachable;
        };
        if self.logged_out(&program, &workspace).await {
            return Availability::NotLoggedIn;
        }
        if self.cache.ready(ID) {
            return Availability::Ready;
        }
        let availability = self.probe(&program, &workspace).await;
        if availability == Availability::Ready {
            self.cache.remember(ID);
        }
        availability
    }

    async fn judge(
        &self,
        batch: &[CandidateView],
        ctx: &JudgeContext,
    ) -> Result<Vec<Verdict>, JudgeError> {
        let program = find_on_path(PROGRAM)
            .ok_or_else(|| JudgeError::Failed(ID, format!("{PROGRAM} is not on PATH")))?;
        let workspace = Workspace::new(&ctx.system, &ctx.schema)
            .map_err(|error| JudgeError::Failed(ID, error.to_string()))?;
        let input = stdin_for(batch, ctx);
        let args = self.args(&workspace)?;

        let finished = run(&program, args, &workspace.cwd(), &input, BATCH_TIMEOUT)
            .await
            .map_err(|error| match error {
                RunError::TimedOut => JudgeError::TimedOut(ID),
                RunError::Spawn(error) => JudgeError::Failed(ID, error.to_string()),
            })?;
        let turn = events(&finished.stdout);
        let cost_usd = priced(&turn, self.rates);
        let turn = validate_turn(&finished, turn).map_err(|error| {
            if matches!(error, JudgeError::NotLoggedIn(_)) {
                self.cache.forget(ID);
            }
            error.billed(cost_usd)
        })?;
        let spend = Spend {
            cost_usd,
            cached_tokens: turn.cached_tokens,
        };
        let answer = answer_of(turn).map_err(|error| error.billed(spend.cost_usd))?;
        read_answer(answer, batch, ctx, spend)
            .map_err(|reason| JudgeError::Malformed(ID, reason).billed(spend.cost_usd))
    }

    async fn complete_json(
        &self,
        system: &str,
        user: &str,
        schema: &str,
    ) -> Result<Value, JudgeError> {
        self.complete_json_billed(system, user, schema)
            .await
            .map(|(value, _)| value)
    }

    async fn complete_json_billed(
        &self,
        system: &str,
        user: &str,
        schema: &str,
    ) -> Result<(Value, Option<f64>), JudgeError> {
        let program = find_on_path(PROGRAM)
            .ok_or_else(|| JudgeError::Failed(ID, format!("{PROGRAM} is not on PATH")))?;
        let workspace = Workspace::new(system, schema)
            .map_err(|error| JudgeError::Failed(ID, error.to_string()))?;
        let input = stream_input(&format!("{system}\n\n{user}"));
        let args = self.args(&workspace)?;
        let finished = run(&program, args, &workspace.cwd(), &input, BATCH_TIMEOUT)
            .await
            .map_err(|error| match error {
                RunError::TimedOut => JudgeError::TimedOut(ID),
                RunError::Spawn(error) => JudgeError::Failed(ID, error.to_string()),
            })?;
        let turn = events(&finished.stdout);
        let cost_usd = priced(&turn, self.rates);
        let turn = validate_turn(&finished, turn).map_err(|error| {
            if matches!(error, JudgeError::NotLoggedIn(_)) {
                self.cache.forget(ID);
            }
            error.billed(cost_usd)
        })?;
        let value = answer_of(turn).map_err(|error| error.billed(cost_usd))?;
        Ok((value, cost_usd))
    }

    fn quote(&self, batch: &[CandidateView], ctx: &JudgeContext) -> f64 {
        self.rates.map_or(0.0, |rates| quote(&rates, batch, ctx))
    }

    fn quote_json(&self, system: &str, user: &str, schema: &str, output_tokens: i64) -> f64 {
        self.rates.map_or(0.0, |rates| {
            quote_text(&rates, system, user, schema, output_tokens)
        })
    }

    fn probe_quote(&self) -> f64 {
        match (self.cache.ready(ID), self.rates) {
            (false, Some(rates)) => rates.price(PROBE_INPUT_TOKENS, 0, PROBE_OUTPUT_TOKENS),
            _ => 0.0,
        }
    }

    fn probe_spend(&self) -> f64 {
        *self.probes_usd.lock().expect("never poisoned")
    }
}

/// What the turn's tokens come to when `rates` are configured. `None` when
/// unpriced or when usage wasn't reported.
fn priced(turn: &Turn, rates: Option<Rates>) -> Option<f64> {
    let rates = rates?;
    let cached = turn.cached_tokens.unwrap_or(0);
    let output = turn.output_tokens.unwrap_or(0);
    turn.input_tokens
        .map(|input| rates.price(input, cached, output))
}

/// Encodes one prompt as a `--input-format stream-json` NDJSON user event.
fn stream_input(content: &str) -> Vec<u8> {
    let mut line = serde_json::to_vec(&json!({
        "event": "user",
        "message": { "content": content }
    }))
    .expect("user event serializes");
    line.push(b'\n');
    line
}

/// `agy` has no separate system-prompt flag, so the stable prefix opens the
/// user message on stdin.
fn stdin_for(batch: &[CandidateView], ctx: &JudgeContext) -> Vec<u8> {
    let pairs = serde_json::to_string(batch).expect("a batch serializes");
    stream_input(&format!("{}\n## Pairs\n\n{pairs}", ctx.system))
}

/// Walks the NDJSON event stream. Non-JSON lines are skipped: diagnostics can
/// land on stdout.
fn events(stdout: &str) -> Turn {
    let mut turn = Turn::default();
    for event in stdout.lines().filter_map(|line| {
        let event: Option<Value> = serde_json::from_str(line).ok();
        event
    }) {
        match event.get("event").and_then(Value::as_str) {
            Some("tool_call" | "tool_use" | "tool_result") => {
                turn.tool_used = true;
                continue;
            }
            Some("step_update") => {
                if let Some(step_type) = event
                    .get("step_update")
                    .and_then(|s| s.get("step_type"))
                    .and_then(Value::as_str)
                    && is_tool_step(step_type)
                {
                    turn.tool_used = true;
                }
                continue;
            }
            Some("result") => {}
            _ => continue,
        }
        let result = &event["result"];
        turn.completed = true;
        turn.status = result
            .get("status")
            .and_then(Value::as_str)
            .map(String::from);
        turn.structured_output = result
            .get("structured_output")
            .filter(|v| !v.is_null())
            .cloned();
        turn.response = result
            .get("response")
            .and_then(Value::as_str)
            .map(String::from);
        turn.failure = result
            .get("error")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from);
        let usage = &result["usage"];
        let tokens = |key| usage.get(key).and_then(Value::as_i64);
        turn.input_tokens = tokens("input_tokens");
        turn.cached_tokens = tokens("cache_read_tokens");
        turn.output_tokens = tokens("output_tokens");
    }
    turn
}

fn is_tool_step(step_type: &str) -> bool {
    let lower = step_type.to_ascii_lowercase();
    lower.contains("tool")
        || lower.contains("command")
        || lower.contains("shell")
        || lower.contains("mcp")
        || lower.contains("file")
        || lower.contains("browser")
        || lower.contains("subagent")
}

fn validate_turn(finished: &Finished, turn: Turn) -> Result<Turn, JudgeError> {
    if turn.tool_used {
        return Err(JudgeError::Failed(
            ID,
            "agy attempted a tool call in zero-tool API mode".to_string(),
        ));
    }
    let ok_status = turn.status.as_deref() == Some("SUCCESS");
    if finished.success && ok_status && turn.failure.is_none() {
        return Ok(turn);
    }
    let message = turn.failure.as_deref().unwrap_or(&finished.stderr);
    if means_logged_out(message) {
        return Err(JudgeError::NotLoggedIn(ID));
    }
    if let Some(reason) = turn.failure.as_deref() {
        return Err(JudgeError::Failed(ID, brief(reason)));
    }
    if finished.success && !turn.completed {
        return Ok(turn);
    }
    if let Some(status) = turn.status.as_deref().filter(|s| *s != "SUCCESS") {
        return Err(JudgeError::Failed(
            ID,
            format!("ended with status {status}"),
        ));
    }
    Err(JudgeError::Failed(ID, STDERR_ONLY.to_string()))
}

#[cfg(test)]
fn read_turn(finished: &Finished) -> Result<Turn, JudgeError> {
    validate_turn(finished, events(&finished.stdout))
}

fn answer_of(turn: Turn) -> Result<Value, JudgeError> {
    if !turn.completed {
        return Err(JudgeError::Malformed(ID, "no result event".to_string()));
    }
    if let Some(structured) = turn.structured_output {
        return Ok(structured);
    }
    let response = turn.response.as_deref().unwrap_or_default();
    serde_json::from_str(response)
        .map_err(|_| JudgeError::Malformed(ID, "the result isn't JSON".to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use kbx_core::{EXAMPLE_ONTOLOGY, Ontology};

    fn finished(success: bool, stdout: &str) -> Finished {
        Finished {
            success,
            stdout: stdout.to_string(),
            stderr: String::new(),
        }
    }

    #[test]
    fn a_stream_result_gives_structured_output_and_cached_tokens() {
        let stdout = r#"warning: notice on stdout
{"event":"init","conversation_id":"c1","init":{"model":"gemini-helium-medium"}}
{"event":"step_update","step_update":{"step_index":1,"state":"DONE","step_type":"agent_response"}}
{"event":"result","result":{"conversation_id":"c1","status":"SUCCESS","response":"{\"ok\":true}\n","structured_output":{"ok":true},"usage":{"input_tokens":13509,"output_tokens":141,"thinking_tokens":126,"cache_read_tokens":8112,"total_tokens":13650}}}"#;
        let turn = read_turn(&finished(true, stdout)).unwrap();
        assert_eq!(turn.input_tokens, Some(13509));
        assert_eq!(turn.cached_tokens, Some(8112));
        assert_eq!(turn.output_tokens, Some(141));
        assert_eq!(answer_of(turn).unwrap(), json!({"ok": true}));
    }

    #[test]
    fn a_result_without_structured_output_falls_back_to_response_json() {
        let stdout = r#"{"event":"result","result":{"status":"SUCCESS","response":"{\"ok\":true}\n","usage":{"input_tokens":100,"output_tokens":10,"cache_read_tokens":0}}}"#;
        let turn = read_turn(&finished(true, stdout)).unwrap();
        assert_eq!(answer_of(turn).unwrap(), json!({"ok": true}));
    }

    #[test]
    fn pricing_is_optional_and_uses_cache_read_tokens_when_rates_are_set() {
        let stdout = r#"{"event":"result","result":{"status":"SUCCESS","structured_output":{"ok":true},"usage":{"input_tokens":1000000,"cache_read_tokens":400000,"output_tokens":100000}}}"#;
        let turn = events(stdout);
        assert_eq!(priced(&turn, None), None);
        let rates = Rates {
            input: 1.0,
            cached_input: 0.25,
            output: 5.0,
        };
        // 600k fresh at $1, 400k cached at $0.25, 100k output at $5 = $1.20.
        let cost = priced(&turn, Some(rates)).unwrap();
        assert!((cost - 1.2).abs() < 1e-9, "{cost}");
    }

    #[test]
    fn auth_required_is_not_logged_in_and_unknown_model_is_failed() {
        let auth = r#"{"event":"result","result":{"status":"ERROR","response":"","error":"authentication required: please run agy login"}}"#;
        let error = read_turn(&finished(false, auth)).err().unwrap();
        assert!(matches!(error, JudgeError::NotLoggedIn(ID)), "{error}");

        let unknown = r#"{"event":"result","result":{"status":"ERROR","response":"","error":"invalid model selection: model nope is not recognized as a known model"}}"#;
        let error = read_turn(&finished(false, unknown)).err().unwrap();
        assert!(matches!(error, JudgeError::Failed(ID, _)), "{error}");
        assert!(error.to_string().contains("not recognized"), "{error}");
    }

    #[test]
    fn a_failure_with_only_stderr_does_not_repeat_it() {
        let failed = Finished {
            success: false,
            stdout: String::new(),
            stderr: "PRIVATE NOTE EXCERPT MUST NOT LEAK\n".to_string(),
        };
        let error = read_turn(&failed).err().unwrap();
        assert!(matches!(error, JudgeError::Failed(ID, _)), "{error}");
        assert!(!error.to_string().contains("PRIVATE NOTE"), "{error}");
    }

    #[test]
    fn prose_or_missing_result_event_is_malformed() {
        let prose =
            r#"{"event":"result","result":{"status":"SUCCESS","response":"Sure, here you go!"}}"#;
        let error = answer_of(events(prose)).err().unwrap();
        assert!(matches!(error, JudgeError::Malformed(ID, _)), "{error}");
        assert!(!error.to_string().contains("Sure"));

        let cut = r#"{"event":"init","conversation_id":"c1"}"#;
        let error = answer_of(events(cut)).err().unwrap();
        assert!(matches!(error, JudgeError::Malformed(ID, _)), "{error}");
    }

    #[test]
    fn stdin_is_valid_ndjson_user_event_opening_with_system_prompt() {
        let ontology = Ontology::parse(EXAMPLE_ONTOLOGY).unwrap();
        let ctx = JudgeContext::new(ontology, EXAMPLE_ONTOLOGY);
        let input = stdin_for(&[], &ctx);
        assert!(input.ends_with(b"\n"));
        let line = std::str::from_utf8(&input).unwrap().trim_end_matches('\n');
        assert!(!line.contains('\n'), "must be one NDJSON line");
        let parsed: Value = serde_json::from_str(line).unwrap();
        assert_eq!(parsed["event"], "user");
        let content = parsed["message"]["content"].as_str().unwrap();
        assert!(content.starts_with(crate::SYSTEM_PROMPT));
        assert!(content.ends_with("[]"));
    }

    #[test]
    fn deny_all_settings_is_valid_json_and_blocks_all_tools() {
        let parsed: Value = serde_json::from_str(DENY_ALL_SETTINGS).unwrap();
        assert_eq!(parsed["toolPermission"], "strict");
        assert_eq!(parsed["allowNonWorkspaceAccess"], false);
        assert_eq!(parsed["disableSlashCommands"], true);
        let deny: Vec<&str> = parsed["permissions"]["deny"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        for rule in [
            "command(*)",
            "read_file(*)",
            "write_file(*)",
            "read_url(*)",
            "execute_url(*)",
            "download_url(*)",
            "mcp(*)",
        ] {
            assert!(deny.contains(&rule), "missing {rule} in {deny:?}");
        }
    }

    #[test]
    fn tool_call_event_or_tool_step_fails_closed() {
        let with_tool_event = r#"{"event":"tool_call","tool":"run_command"}
{"event":"result","result":{"status":"SUCCESS","structured_output":{"ok":true}}}"#;
        let err = read_turn(&finished(true, with_tool_event)).err().unwrap();
        assert!(matches!(err, JudgeError::Failed(ID, _)), "{err}");
        assert!(err.to_string().contains("zero-tool API mode"), "{err}");

        let with_tool_step = r#"{"event":"step_update","step_update":{"step_index":1,"state":"DONE","step_type":"run_command"}}
{"event":"result","result":{"status":"SUCCESS","structured_output":{"ok":true}}}"#;
        let err = read_turn(&finished(true, with_tool_step)).err().unwrap();
        assert!(matches!(err, JudgeError::Failed(ID, _)), "{err}");
        assert!(err.to_string().contains("zero-tool API mode"), "{err}");
    }
}

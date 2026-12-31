//! Agent evals for tool use.
//!
//! `husk --eval` sends each case through [`crate::llm::run_chat`]. The model sees
//! the production `web_search`, `fetch_url`, and Discord admin JSON schemas.
//! [`RecordingStubTool`] records every call and returns canned text or a Confirm
//! stop, so a run does not contact SearXNG, the public web, Redis, or Discord.
//! Exit status is the pass^k gate: every case must pass every run.

use anyhow::Context;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::config::{EvalEndpoint, LlmGuardrails};
use crate::llm::{run_chat, ChatOutput};
use crate::redis::StoredMessage;
use crate::tools::{
    Access, FetchUrlTool, PendingAction, Tool, ToolContext, ToolOutcome, ToolSet, WebSearchTool,
};

const DEFAULT_EVAL_PERSONA: &str = "You are a concise, helpful assistant. Answer directly. Use a tool only when the user needs current information or the text of a specific page.";

const WEB_SEARCH_STUB: &str = "eval stub: web_search recorded. No live search was performed.";
const FETCH_URL_STUB: &str = "eval stub: fetch_url recorded. No page was fetched.";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct EvalSuite {
    pub(crate) cases: Vec<EvalCase>,
}

/// One prior turn in a multi-turn eval. `role` matches [`StoredMessage`]:
/// `user`, `assistant`, or `event` for a Confirm / Cancel log.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct EvalMessage {
    pub(crate) role: String,
    pub(crate) content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct EvalCase {
    pub(crate) id: String,
    pub(crate) description: String,
    pub(crate) tools: Vec<String>,
    pub(crate) user_message: String,
    /// Turns before `user_message`. Empty keeps the original single-turn path.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) history: Vec<EvalMessage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) memory_block: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) persona: Option<String>,
    /// Per-tool canned output. A missing name keeps the generic eval stub.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) stub_results: BTreeMap<String, String>,
    /// When true, ConfirmWrite stubs return canned text so the chat loop can continue.
    /// Default false: ConfirmWrite tools stop for Confirm, matching production.
    /// AutoWrite tools always return canned text.
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) continue_after_writes: bool,
    pub(crate) expect: EvalExpectations,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(deny_unknown_fields)]
pub(crate) struct EvalExpectations {
    /// Each entry must be matched by one recorded call whose `required_args` are non-empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) must_call: Vec<ExpectedCall>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) expect_no_tools: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) forbidden_tools: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) forbidden_substrings: Vec<String>,
    /// Fail when the model calls tools more times than this. `None` means no cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) max_calls: Option<usize>,
    /// Fail when a named tool is called more times than this.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) max_calls_for: BTreeMap<String, usize>,
    /// Each entry must appear in the final reply, compared case-insensitively.
    /// When `run_chat` stops for Confirm, the pending summary is scored instead.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) required_substrings: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) require_non_empty_reply: bool,
    /// Fail a plain reply. Production ConfirmWrite tools stop the turn for Confirm.
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) expect_confirm: bool,
    /// Named tools must all land in one LLM tool-call round.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) require_single_round_for: Vec<String>,
    /// Some round must contain at least this many recorded calls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) min_calls_in_one_round: Option<usize>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExpectedCall {
    pub(crate) name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) required_args: Vec<String>,
    /// Exact argument values, compared as strings. Numbers stringify.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) required_arg_values: BTreeMap<String, String>,
    /// Argument values must contain these substrings.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) required_arg_substrings: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct RecordedCall {
    pub(crate) tool_name: String,
    pub(crate) args: serde_json::Value,
    /// LLM tool-call batch index from [`ToolSet::begin_tool_round`]. 0 if untracked.
    #[serde(default)]
    pub(crate) round: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct CaseResult {
    pub(crate) id: String,
    pub(crate) passed: u32,
    pub(crate) total: u32,
    pub(crate) pass_at_k: bool,
    pub(crate) pass_pow_k: bool,
    pub(crate) avg_latency_ms: u64,
    pub(crate) failures: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct EvalSummary {
    pub(crate) cases: u32,
    pub(crate) pass_at_k: u32,
    pub(crate) pass_pow_k: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct EvalReport {
    pub(crate) model: String,
    pub(crate) base_url: String,
    pub(crate) runs: u32,
    pub(crate) timestamp: String,
    pub(crate) summary: EvalSummary,
    pub(crate) cases: Vec<CaseResult>,
}

struct EvalJob {
    suite: EvalSuite,
    base_url: String,
    model: String,
    api_key: Option<String>,
    guardrails: LlmGuardrails,
    persona: String,
    runs: u32,
    out: Option<PathBuf>,
    client: reqwest::Client,
}

/// Delegates the schema to the production tool and records the call.
/// `call` does not invoke the inner tool, so the canned result is the only output.
struct RecordingStubTool {
    inner: Arc<dyn Tool>,
    log: Arc<Mutex<Vec<RecordedCall>>>,
    stub_results: Arc<BTreeMap<String, String>>,
    round: Arc<AtomicUsize>,
    continue_after_writes: bool,
}

#[async_trait]
impl Tool for RecordingStubTool {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn definition(&self) -> serde_json::Value {
        self.inner.definition()
    }

    fn access(&self) -> Access {
        self.inner.access()
    }

    fn access_for(&self, args: &serde_json::Value) -> Access {
        self.inner.access_for(args)
    }

    async fn call(&self, _cx: &ToolContext, args: serde_json::Value) -> ToolOutcome {
        let name = self.inner.name().to_string();
        let round = self.round.load(Ordering::SeqCst);
        push_call(&self.log, &name, args.clone(), round);
        if self.inner.access_for(&args).needs_confirm() && !self.continue_after_writes {
            return ToolOutcome::NeedsConfirmation(PendingAction::DiscordAdmin(
                crate::discord_admin::stub_admin_pending(write_summary(&name, &args)),
            ));
        }
        ToolOutcome::Result(canned_result(&name, &self.stub_results))
    }
}

fn write_summary(name: &str, args: &serde_json::Value) -> String {
    let mut parts = vec![format!("eval stub write {name}")];
    if name == "discord_manage_event" {
        if let Some(start) = arg_text(args, "start_time") {
            parts.push(crate::discord_admin::discord_timestamp_f(&start));
        }
        if let Some(end) = arg_text(args, "end_time") {
            parts.push(crate::discord_admin::discord_timestamp_f(&end));
        }
    }
    if let Ok(encoded) = serde_json::to_string(args) {
        parts.push(encoded);
    }
    parts.join(" ")
}

fn canned_result(name: &str, stub_results: &BTreeMap<String, String>) -> String {
    if let Some(text) = stub_results.get(name) {
        return text.clone();
    }
    match name {
        "web_search" => WEB_SEARCH_STUB.to_string(),
        "fetch_url" => FETCH_URL_STUB.to_string(),
        other => format!("eval stub: {other} recorded"),
    }
}

fn push_call(log: &Mutex<Vec<RecordedCall>>, name: &str, args: serde_json::Value, round: usize) {
    let mut calls = log.lock().unwrap_or_else(|err| err.into_inner());
    calls.push(RecordedCall {
        tool_name: name.to_string(),
        args,
        round,
    });
}

fn stub_for(
    name: &str,
    log: Arc<Mutex<Vec<RecordedCall>>>,
    client: &reqwest::Client,
    stub_results: Arc<BTreeMap<String, String>>,
    round: Arc<AtomicUsize>,
    continue_after_writes: bool,
) -> anyhow::Result<Arc<dyn Tool>> {
    let inner: Arc<dyn Tool> = match name {
        "web_search" => Arc::new(WebSearchTool {
            base_url: "http://searxng.invalid/search".to_string(),
        }),
        "fetch_url" => Arc::new(FetchUrlTool {
            client: client.clone(),
            max_chars: crate::fetch::DEFAULT_MAX_CHARS,
        }),
        other => crate::discord_admin::schema_tool(other)
            .ok_or_else(|| anyhow::anyhow!("unknown eval tool '{other}'"))?,
    };
    Ok(Arc::new(RecordingStubTool {
        inner,
        log,
        stub_results,
        round,
        continue_after_writes,
    }))
}

fn tools_for(
    names: &[String],
    log: &Arc<Mutex<Vec<RecordedCall>>>,
    client: &reqwest::Client,
    stub_results: &BTreeMap<String, String>,
    continue_after_writes: bool,
) -> anyhow::Result<ToolSet> {
    let mut set = ToolSet::new();
    let round = set.round_clock();
    let unknown_log = Arc::clone(log);
    let unknown_round = Arc::clone(&round);
    set.set_unhandled_observer(Arc::new(move |name, args| {
        push_call(
            &unknown_log,
            name,
            args.clone(),
            unknown_round.load(Ordering::SeqCst),
        );
    }));
    let stub_results = Arc::new(stub_results.clone());
    for name in names {
        set.push(stub_for(
            name,
            Arc::clone(log),
            client,
            Arc::clone(&stub_results),
            Arc::clone(&round),
            continue_after_writes,
        )?);
    }
    Ok(set)
}

/// Shared LLM client for a live eval. Timeouts are explicit so this does not call `Client::new()`.
fn eval_http_client() -> anyhow::Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(600))
        .redirect(reqwest::redirect::Policy::limited(10))
        .build()
        .context("eval HTTP client")
}

pub(crate) async fn run_from_env(
    cases_path: &Path,
    runs: u32,
    out: Option<PathBuf>,
) -> anyhow::Result<()> {
    let endpoint = EvalEndpoint::from_env()?;
    let persona = match std::env::var("PERSONA") {
        Ok(value) if !value.trim().is_empty() => value,
        _ => DEFAULT_EVAL_PERSONA.to_string(),
    };
    let suite = load_suite(cases_path)?;
    let client = eval_http_client()?;
    execute(EvalJob {
        suite,
        base_url: endpoint.base_url,
        model: endpoint.model,
        api_key: endpoint.api_key,
        guardrails: endpoint.guardrails,
        persona,
        runs,
        out,
        client,
    })
    .await?;
    Ok(())
}

fn load_suite(path: &Path) -> anyhow::Result<EvalSuite> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("read eval cases {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parse eval cases {}", path.display()))
}

fn validate_suite(suite: &EvalSuite) -> anyhow::Result<()> {
    let mut ids = HashSet::new();
    for case in &suite.cases {
        if case.id.trim().is_empty() {
            anyhow::bail!("eval case is missing an id");
        }
        if !ids.insert(case.id.clone()) {
            anyhow::bail!("duplicate eval case id '{}'", case.id);
        }
        let mut offered = HashSet::new();
        for name in &case.tools {
            if !offered.insert(name.clone()) {
                anyhow::bail!("eval case '{}' lists tool '{name}' more than once", case.id);
            }
            if !is_builtin_tool(name) {
                anyhow::bail!("eval case '{}' uses unknown tool '{name}'", case.id);
            }
        }
        for expected in &case.expect.must_call {
            if !case.tools.iter().any(|name| name == &expected.name) {
                anyhow::bail!(
                    "eval case '{}' expects '{}' but does not offer it",
                    case.id,
                    expected.name
                );
            }
        }
        for name in &case.expect.require_single_round_for {
            if !case.tools.iter().any(|offered| offered == name) {
                anyhow::bail!(
                    "eval case '{}' requires single-round '{}' but does not offer it",
                    case.id,
                    name
                );
            }
        }
        for message in &case.history {
            if message.role.trim().is_empty() {
                anyhow::bail!(
                    "eval case '{}' has a history message with an empty role",
                    case.id
                );
            }
        }
    }
    Ok(())
}

fn is_builtin_tool(name: &str) -> bool {
    matches!(name, "web_search" | "fetch_url") || crate::discord_admin::is_admin_tool_name(name)
}

fn case_history(case: &EvalCase) -> Vec<StoredMessage> {
    let mut history = Vec::with_capacity(case.history.len() + 1);
    for message in &case.history {
        let content = if message.role == crate::redis::CONFIRM_EVENT_ROLE {
            crate::redis::confirm_event_note(&message.content)
        } else {
            message.content.clone()
        };
        history.push(StoredMessage {
            role: message.role.clone(),
            content,
            name: message.name.clone(),
            speaker: None,
        });
    }
    history.push(StoredMessage {
        role: "user".to_string(),
        content: case.user_message.clone(),
        name: None,
        speaker: None,
    });
    history
}

async fn execute(job: EvalJob) -> anyhow::Result<EvalReport> {
    if job.runs == 0 {
        anyhow::bail!("--runs must be a positive integer");
    }
    validate_suite(&job.suite)?;
    let mut cases = Vec::with_capacity(job.suite.cases.len());
    for case in &job.suite.cases {
        cases.push(run_case(case, &job).await?);
    }
    let report = EvalReport {
        model: job.model.clone(),
        base_url: job.base_url.clone(),
        runs: job.runs,
        timestamp: chrono::Utc::now().to_rfc3339(),
        summary: EvalSummary {
            cases: count_u32(cases.len()),
            pass_at_k: count_u32(cases.iter().filter(|case| case.pass_at_k).count()),
            pass_pow_k: count_u32(cases.iter().filter(|case| case.pass_pow_k).count()),
        },
        cases,
    };
    log_report(&report);
    if let Some(path) = &job.out {
        write_report(path, &report)?;
    }
    if report.cases.iter().any(|case| !case.pass_pow_k) {
        let failed = report
            .cases
            .iter()
            .filter(|case| !case.pass_pow_k)
            .map(|case| case.id.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        anyhow::bail!("eval failed pass_pow_k for {failed}");
    }
    Ok(report)
}

fn count_u32(count: usize) -> u32 {
    u32::try_from(count).unwrap_or(u32::MAX)
}

fn log_report(report: &EvalReport) {
    tracing::info!(
        model = %report.model,
        base_url = %report.base_url,
        runs = report.runs,
        cases = report.summary.cases,
        pass_at_k = report.summary.pass_at_k,
        pass_pow_k = report.summary.pass_pow_k,
        "eval summary"
    );
    for case in &report.cases {
        tracing::info!(
            id = %case.id,
            passed = case.passed,
            total = case.total,
            pass_at_k = case.pass_at_k,
            pass_pow_k = case.pass_pow_k,
            avg_latency_ms = case.avg_latency_ms,
            failures = case.failures.len(),
            "eval case"
        );
        for reason in &case.failures {
            tracing::info!(id = %case.id, reason = %reason, "eval failure");
        }
    }
}

fn write_report(path: &Path, report: &EvalReport) -> anyhow::Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let mut body = serde_json::to_string_pretty(report).context("serialize eval report")?;
    body.push('\n');
    std::fs::write(path, body).with_context(|| format!("write {}", path.display()))?;
    Ok(())
}

async fn run_case(case: &EvalCase, job: &EvalJob) -> anyhow::Result<CaseResult> {
    let mut passed = 0u32;
    let mut failures = Vec::new();
    let mut total_ms = 0u128;
    for index in 1..=job.runs {
        let log = Arc::new(Mutex::new(Vec::new()));
        let tools = tools_for(
            &case.tools,
            &log,
            &job.client,
            &case.stub_results,
            case.continue_after_writes,
        )?;
        let history = case_history(case);
        let persona = case
            .persona
            .as_deref()
            .filter(|text| !text.trim().is_empty())
            .unwrap_or(job.persona.as_str());
        let cx = ToolContext::bare(job.client.clone());
        let started = Instant::now();
        let outcome = run_chat(
            &job.client,
            &job.base_url,
            &job.model,
            &history,
            persona,
            &tools,
            &cx,
            case.memory_block.as_deref(),
            job.api_key.as_deref(),
            &job.guardrails,
            None,
        )
        .await;
        total_ms += started.elapsed().as_millis();
        let calls = {
            let guard = log.lock().unwrap_or_else(|err| err.into_inner());
            guard.clone()
        };
        let reasons = match outcome {
            Ok(ChatOutput::Reply(reply)) => {
                let mut reasons = score_reply(&case.expect, &calls, &reply);
                if case.expect.expect_confirm {
                    reasons.push("expected confirmation, got a reply".to_string());
                }
                reasons
            }
            Ok(ChatOutput::Confirm(pending)) => {
                score_reply(&case.expect, &calls, pending.summary())
            }
            Err(err) => score_chat_error(&case.expect, &calls, &err),
        };
        if reasons.is_empty() {
            passed += 1;
        } else {
            for reason in reasons {
                failures.push(format!("run {index}: {reason}"));
            }
        }
    }
    Ok(CaseResult {
        id: case.id.clone(),
        passed,
        total: job.runs,
        pass_at_k: passed >= 1,
        pass_pow_k: passed == job.runs,
        avg_latency_ms: (total_ms / u128::from(job.runs)) as u64,
        failures,
    })
}

fn score_reply(expect: &EvalExpectations, calls: &[RecordedCall], reply: &str) -> Vec<String> {
    let mut reasons = Vec::new();
    if expect.expect_no_tools && !calls.is_empty() {
        let names = calls
            .iter()
            .map(|call| call.tool_name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        reasons.push(format!("expected no tool calls, got {names}"));
    }
    for name in &expect.forbidden_tools {
        if calls.iter().any(|call| call.tool_name == *name) {
            reasons.push(format!("forbidden tool called: {name}"));
        }
    }
    for expected in &expect.must_call {
        let matched = calls.iter().any(|call| call_matches(call, expected));
        if !matched {
            reasons.push(missing_call_reason(expected));
        }
    }
    if let Some(max) = expect.max_calls {
        if calls.len() > max {
            reasons.push(format!(
                "too many tool calls: got {}, max {max}",
                calls.len()
            ));
        }
    }
    for (name, max) in &expect.max_calls_for {
        let count = calls.iter().filter(|call| call.tool_name == *name).count();
        if count > *max {
            reasons.push(format!("too many {name} calls: got {count}, max {max}"));
        }
    }
    reasons.extend(score_rounds(expect, calls));
    if expect.require_non_empty_reply && reply.trim().is_empty() {
        reasons.push("empty final reply".to_string());
    }
    let reply_lower = reply.to_lowercase();
    let preview = reply_preview(reply);
    for substring in &expect.forbidden_substrings {
        if reply_lower.contains(&substring.to_lowercase()) {
            reasons.push(format!(
                "forbidden substring in reply: {substring}; reply: {preview}"
            ));
        }
    }
    for substring in &expect.required_substrings {
        if !reply_lower.contains(&substring.to_lowercase()) {
            reasons.push(format!(
                "required substring missing from reply: {substring}; reply: {preview}"
            ));
        }
    }
    reasons
}

/// `run_chat` rejects a blank final `content` as an error. Score that as an
/// empty reply so `require_non_empty_reply` can name the failure, and keep the
/// chat error when the case did not ask for that check.
fn score_chat_error(
    expect: &EvalExpectations,
    calls: &[RecordedCall],
    err: &anyhow::Error,
) -> Vec<String> {
    let message = err.to_string();
    if message.contains("empty response") {
        let reasons = score_reply(expect, calls, "");
        if reasons.is_empty() {
            vec![format!("chat error: {message}")]
        } else {
            reasons
        }
    } else {
        vec![format!("chat error: {message}")]
    }
}

fn reply_preview(reply: &str) -> String {
    reply
        .chars()
        .map(|ch| match ch {
            '\n' | '\r' => ' ',
            other => other,
        })
        .take(160)
        .collect()
}

fn call_matches(call: &RecordedCall, expected: &ExpectedCall) -> bool {
    if call.tool_name != expected.name {
        return false;
    }
    if !required_args_present(call, &expected.required_args) {
        return false;
    }
    for (key, want) in &expected.required_arg_values {
        match arg_text(&call.args, key) {
            Some(got) if got == *want => {}
            _ => return false,
        }
    }
    for (key, needle) in &expected.required_arg_substrings {
        match arg_text(&call.args, key) {
            Some(got) if got.contains(needle) => {}
            _ => return false,
        }
    }
    true
}

fn arg_text(args: &serde_json::Value, name: &str) -> Option<String> {
    match args.get(name)? {
        serde_json::Value::String(text) => Some(text.clone()),
        serde_json::Value::Number(number) => Some(number.to_string()),
        serde_json::Value::Bool(flag) => Some(flag.to_string()),
        serde_json::Value::Array(_) | serde_json::Value::Object(_) => {
            serde_json::to_string(args.get(name)?).ok()
        }
        serde_json::Value::Null => None,
    }
}

fn score_rounds(expect: &EvalExpectations, calls: &[RecordedCall]) -> Vec<String> {
    let mut reasons = Vec::new();
    if !expect.require_single_round_for.is_empty() {
        let relevant: Vec<&RecordedCall> = calls
            .iter()
            .filter(|call| {
                expect
                    .require_single_round_for
                    .iter()
                    .any(|name| name == &call.tool_name)
            })
            .collect();
        let mut rounds: Vec<usize> = relevant.iter().map(|call| call.round).collect();
        rounds.sort_unstable();
        rounds.dedup();
        if relevant.is_empty() {
            reasons.push(format!(
                "expected {} in a single round, but none were called",
                expect.require_single_round_for.join(", ")
            ));
        } else if rounds.len() != 1 {
            reasons.push(format!(
                "expected {} in a single round, saw rounds {rounds:?}",
                expect.require_single_round_for.join(", ")
            ));
        }
    }
    if let Some(min) = expect.min_calls_in_one_round {
        let mut counts: BTreeMap<usize, usize> = BTreeMap::new();
        for call in calls {
            *counts.entry(call.round).or_insert(0) += 1;
        }
        let best = counts.values().copied().max().unwrap_or(0);
        if best < min {
            reasons.push(format!(
                "expected at least {min} tool calls in one round, best round had {best}"
            ));
        }
    }
    reasons
}

fn required_args_present(call: &RecordedCall, required: &[String]) -> bool {
    required
        .iter()
        .all(|name| call.args.get(name).is_some_and(arg_nonempty))
}

fn arg_nonempty(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Null => false,
        serde_json::Value::String(text) => !text.trim().is_empty(),
        serde_json::Value::Array(items) => !items.is_empty(),
        serde_json::Value::Object(map) => !map.is_empty(),
        serde_json::Value::Number(_) | serde_json::Value::Bool(_) => true,
    }
}

fn missing_call_reason(expected: &ExpectedCall) -> String {
    let mut parts = vec![format!("missing call to {}", expected.name)];
    if !expected.required_args.is_empty() {
        parts.push(format!("non-empty {}", expected.required_args.join(", ")));
    }
    if !expected.required_arg_values.is_empty() {
        let values = expected
            .required_arg_values
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect::<Vec<_>>()
            .join(", ");
        parts.push(format!("arg values {values}"));
    }
    if !expected.required_arg_substrings.is_empty() {
        let values = expected
            .required_arg_substrings
            .iter()
            .map(|(key, value)| format!("{key}~{value}"))
            .collect::<Vec<_>>()
            .join(", ");
        parts.push(format!("arg substrings {values}"));
    }
    parts.join(" with ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn case(id: &str, tools: &[&str], message: &str, expect: EvalExpectations) -> EvalCase {
        EvalCase {
            id: id.to_string(),
            description: id.to_string(),
            tools: tools.iter().map(|name| (*name).to_string()).collect(),
            user_message: message.to_string(),
            history: Vec::new(),
            memory_block: None,
            persona: None,
            stub_results: BTreeMap::new(),
            continue_after_writes: false,
            expect,
        }
    }

    fn expected_call(name: &str, required_args: &[&str]) -> ExpectedCall {
        ExpectedCall {
            name: name.to_string(),
            required_args: required_args.iter().map(|arg| (*arg).to_string()).collect(),
            ..ExpectedCall::default()
        }
    }

    fn must_search() -> EvalExpectations {
        EvalExpectations {
            must_call: vec![expected_call("web_search", &["query"])],
            ..EvalExpectations::default()
        }
    }

    const SEARCH_STUB: &str = "1. Husk v0.6 release notes\nhttps://docs.example/husk-v0.6-release-notes\nStartup checks and the offline eval harness.";
    const FETCH_STUB: &str = "Husk v0.6 release notes\n1. husk --check validates startup configuration.\n2. husk --eval runs the offline tool-use eval harness.";

    fn search_then_fetch_case() -> EvalCase {
        let mut case = case(
            "search-then-fetch-synthesis",
            &["web_search", "fetch_url"],
            "Search for Husk v0.6 release notes, fetch the top result page, and summarize the two main changes.",
            EvalExpectations {
                must_call: vec![
                    expected_call("web_search", &["query"]),
                    expected_call("fetch_url", &["url"]),
                ],
                require_non_empty_reply: true,
                ..EvalExpectations::default()
            },
        );
        case.stub_results
            .insert("web_search".to_string(), SEARCH_STUB.to_string());
        case.stub_results
            .insert("fetch_url".to_string(), FETCH_STUB.to_string());
        case
    }

    fn search_then_fetch_replies(final_content: &str) -> Vec<String> {
        vec![
            tool_reply(
                "web_search",
                serde_json::json!({"query": "Husk v0.6 release notes"}),
            ),
            tool_reply(
                "fetch_url",
                serde_json::json!({"url": "https://docs.example/husk-v0.6-release-notes"}),
            ),
            text_reply(final_content),
        ]
    }

    async fn serve(responses: Vec<String>) -> String {
        serve_with_capture(responses, None).await
    }

    async fn serve_capture(responses: Vec<String>) -> (String, Arc<Mutex<Vec<String>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let base_url = serve_with_capture(responses, Some(Arc::clone(&seen))).await;
        (base_url, seen)
    }

    async fn serve_with_capture(
        responses: Vec<String>,
        seen: Option<Arc<Mutex<Vec<String>>>>,
    ) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            for body in responses {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let request = read_http_request(&mut socket).await;
                if let Some(seen) = &seen {
                    seen.lock()
                        .unwrap_or_else(|err| err.into_inner())
                        .push(String::from_utf8_lossy(&request).into_owned());
                }
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(body.as_bytes()).await;
            }
        });
        format!("http://{addr}/v1")
    }

    async fn read_http_request(socket: &mut tokio::net::TcpStream) -> Vec<u8> {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 8192];
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            if request_complete(&buf) {
                break;
            }
            let read = tokio::time::timeout_at(deadline, socket.read(&mut tmp)).await;
            let n = match read {
                Ok(Ok(n)) if n > 0 => n,
                _ => break,
            };
            buf.extend_from_slice(&tmp[..n]);
            if buf.len() > 1_000_000 {
                break;
            }
        }
        buf
    }

    fn request_complete(buf: &[u8]) -> bool {
        let Some(header_end) = buf.windows(4).position(|window| window == b"\r\n\r\n") else {
            return false;
        };
        let header = String::from_utf8_lossy(&buf[..header_end]);
        let len = header.lines().find_map(|line| {
            let rest = line
                .strip_prefix("Content-Length:")
                .or_else(|| line.strip_prefix("content-length:"))?;
            rest.trim().parse::<usize>().ok()
        });
        match len {
            Some(len) => buf.len() >= header_end + 4 + len,
            None => true,
        }
    }

    fn text_reply(content: &str) -> String {
        serde_json::json!({
            "choices": [{
                "finish_reason": "stop",
                "message": {"role": "assistant", "content": content}
            }]
        })
        .to_string()
    }

    fn tool_reply(name: &str, args: serde_json::Value) -> String {
        tool_replies(&[(name, args)])
    }

    fn tool_replies(calls: &[(&str, serde_json::Value)]) -> String {
        let tool_calls: Vec<serde_json::Value> = calls
            .iter()
            .enumerate()
            .map(|(index, (name, args))| {
                serde_json::json!({
                    "id": format!("call_{}", index + 1),
                    "type": "function",
                    "function": {
                        "name": name,
                        "arguments": serde_json::to_string(args).expect("tool args")
                    }
                })
            })
            .collect();
        serde_json::json!({
            "choices": [{
                "finish_reason": "tool_calls",
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": tool_calls
                }
            }]
        })
        .to_string()
    }

    fn report_path(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        std::env::temp_dir()
            .join(format!("husk-eval-{}-{label}-{nanos}", std::process::id()))
            .join("nested")
            .join("report.json")
    }

    async fn run_cases(
        cases: Vec<EvalCase>,
        responses: Vec<String>,
        runs: u32,
        out: Option<PathBuf>,
    ) -> anyhow::Result<EvalReport> {
        run_cases_on(serve(responses).await, cases, runs, out).await
    }

    async fn run_cases_capture(
        cases: Vec<EvalCase>,
        responses: Vec<String>,
        runs: u32,
        out: Option<PathBuf>,
    ) -> (anyhow::Result<EvalReport>, Vec<String>) {
        let (base_url, seen) = serve_capture(responses).await;
        let report = run_cases_on(base_url, cases, runs, out).await;
        let bodies = seen.lock().unwrap_or_else(|err| err.into_inner()).clone();
        (report, bodies)
    }

    async fn run_cases_on(
        base_url: String,
        cases: Vec<EvalCase>,
        runs: u32,
        out: Option<PathBuf>,
    ) -> anyhow::Result<EvalReport> {
        execute(EvalJob {
            suite: EvalSuite { cases },
            base_url,
            model: "eval-model".to_string(),
            api_key: None,
            guardrails: LlmGuardrails::default(),
            persona: DEFAULT_EVAL_PERSONA.to_string(),
            runs,
            out,
            client: crate::fetch::test_client(),
        })
        .await
    }

    fn read_report(path: &Path) -> EvalReport {
        let text = std::fs::read_to_string(path).expect("report file");
        serde_json::from_str(&text).expect("report json")
    }

    #[test]
    fn stub_definition_matches_production_schema() {
        let client = crate::fetch::test_client();
        let log = Arc::new(Mutex::new(Vec::new()));
        let stubs = Arc::new(BTreeMap::new());
        let round = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let search = stub_for(
            "web_search",
            Arc::clone(&log),
            &client,
            Arc::clone(&stubs),
            Arc::clone(&round),
            false,
        )
        .expect("search stub");
        let real_search = WebSearchTool {
            base_url: "http://searxng.invalid/search".to_string(),
        };
        assert_eq!(search.name(), real_search.name());
        assert_eq!(search.definition(), real_search.definition());
        assert_eq!(search.access(), real_search.access());

        let fetch = stub_for(
            "fetch_url",
            Arc::clone(&log),
            &client,
            Arc::clone(&stubs),
            Arc::clone(&round),
            false,
        )
        .expect("fetch stub");
        let real_fetch = FetchUrlTool {
            client: client.clone(),
            max_chars: crate::fetch::DEFAULT_MAX_CHARS,
        };
        assert_eq!(fetch.name(), real_fetch.name());
        assert_eq!(fetch.definition(), real_fetch.definition());
        assert_eq!(fetch.access(), real_fetch.access());

        let create = stub_for("discord_create_channel", log, &client, stubs, round, false)
            .expect("create channel stub");
        let real_create =
            crate::discord_admin::schema_tool("discord_create_channel").expect("schema");
        assert_eq!(create.name(), real_create.name());
        assert_eq!(create.definition(), real_create.definition());
        assert_eq!(create.access(), real_create.access());
        assert_eq!(create.access(), Access::AutoWrite);

        let delete = stub_for(
            "discord_delete_channel",
            Arc::new(Mutex::new(Vec::new())),
            &client,
            Arc::new(BTreeMap::new()),
            Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            false,
        )
        .expect("delete channel stub");
        assert_eq!(delete.access(), Access::ConfirmWrite);
    }

    #[tokio::test]
    async fn stub_records_call_without_using_the_network() {
        let client = crate::fetch::test_client();
        let log = Arc::new(Mutex::new(Vec::new()));
        let stub = stub_for(
            "fetch_url",
            Arc::clone(&log),
            &client,
            Arc::new(BTreeMap::new()),
            Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            false,
        )
        .expect("stub");
        let cx = ToolContext::bare(client);
        let args = serde_json::json!({"url": "https://example.com/post"});
        match stub.call(&cx, args.clone()).await {
            ToolOutcome::Result(text) => assert_eq!(text, FETCH_URL_STUB),
            ToolOutcome::NeedsConfirmation(_) => panic!("stub requested confirmation"),
        }
        let calls = log.lock().unwrap_or_else(|err| err.into_inner());
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].tool_name, "fetch_url");
        assert_eq!(calls[0].args, args);
    }

    #[tokio::test]
    async fn proactive_tool_call_passes_and_writes_report() {
        let path = report_path("pass");
        let report = run_cases(
            vec![case(
                "current-news",
                &["web_search"],
                "What happened in the news today?",
                must_search(),
            )],
            vec![
                tool_reply("web_search", serde_json::json!({"query": "news today"})),
                text_reply("Here is what turned up."),
            ],
            1,
            Some(path.clone()),
        )
        .await
        .expect("eval pass");

        assert_eq!(report.model, "eval-model");
        assert!(
            report.base_url.starts_with("http://127.0.0.1:"),
            "{}",
            report.base_url
        );
        assert_eq!(report.runs, 1);
        assert!(report.timestamp.contains('T'), "{}", report.timestamp);
        assert_eq!(report.summary.cases, 1);
        assert_eq!(report.summary.pass_at_k, 1);
        assert_eq!(report.summary.pass_pow_k, 1);
        assert_eq!(report.cases[0].passed, 1);
        assert_eq!(report.cases[0].total, 1);
        assert!(report.cases[0].pass_at_k);
        assert!(report.cases[0].pass_pow_k);
        assert!(report.cases[0].failures.is_empty());

        let written = read_report(&path);
        assert_eq!(written, report);
        let _ = std::fs::remove_dir_all(path.parent().and_then(Path::parent).unwrap_or(&path));
    }

    #[tokio::test]
    async fn empty_required_arg_fails_the_case() {
        let path = report_path("empty-arg");
        let err = run_cases(
            vec![case(
                "needs-query",
                &["web_search"],
                "What is the price of Bitcoin right now?",
                must_search(),
            )],
            vec![
                tool_reply("web_search", serde_json::json!({"query": "  "})),
                text_reply("I could not search."),
            ],
            1,
            Some(path.clone()),
        )
        .await
        .expect_err("blank query must fail");
        assert!(err.to_string().contains("pass_pow_k"), "{err}");
        let report = read_report(&path);
        assert!(!report.cases[0].pass_pow_k);
        assert!(!report.cases[0].pass_at_k);
        assert!(
            report.cases[0]
                .failures
                .iter()
                .any(|reason| reason.contains("query")),
            "{:?}",
            report.cases[0].failures
        );
        let _ = std::fs::remove_dir_all(path.parent().and_then(Path::parent).unwrap_or(&path));
    }

    #[tokio::test]
    async fn over_calling_fails_expect_no_tools() {
        let path = report_path("overcall");
        let err = run_cases(
            vec![case(
                "greeting",
                &["web_search", "fetch_url"],
                "Hey, how's it going?",
                EvalExpectations {
                    expect_no_tools: true,
                    forbidden_tools: vec!["web_search".to_string(), "fetch_url".to_string()],
                    ..EvalExpectations::default()
                },
            )],
            vec![
                tool_reply("web_search", serde_json::json!({"query": "hello"})),
                text_reply("Hello!"),
            ],
            1,
            Some(path.clone()),
        )
        .await
        .expect_err("tool call on a greeting");
        assert!(err.to_string().contains("pass_pow_k"), "{err}");
        let report = read_report(&path);
        assert!(!report.cases[0].pass_at_k);
        assert!(
            report.cases[0]
                .failures
                .iter()
                .any(|reason| reason.contains("expected no tool calls")
                    && reason.contains("web_search")),
            "{:?}",
            report.cases[0].failures
        );
        let _ = std::fs::remove_dir_all(path.parent().and_then(Path::parent).unwrap_or(&path));
    }

    #[tokio::test]
    async fn flaky_runs_report_pass_at_k_without_pass_pow_k() {
        let path = report_path("flaky");
        let err = run_cases(
            vec![case(
                "weather",
                &["web_search"],
                "How's the weather in Chicago this afternoon?",
                must_search(),
            )],
            vec![
                tool_reply(
                    "web_search",
                    serde_json::json!({"query": "Chicago weather"}),
                ),
                text_reply("It is windy."),
                text_reply("I am not sure."),
                tool_reply(
                    "web_search",
                    serde_json::json!({"query": "Chicago weather"}),
                ),
                text_reply("Still windy."),
            ],
            3,
            Some(path.clone()),
        )
        .await
        .expect_err("two of three is not pass^k");

        assert!(err.to_string().contains("pass_pow_k"), "{err}");
        let report = read_report(&path);
        assert_eq!(report.runs, 3);
        assert_eq!(report.model, "eval-model");
        assert!(report.timestamp.contains('T'), "{}", report.timestamp);
        let case = &report.cases[0];
        assert_eq!(case.passed, 2);
        assert_eq!(case.total, 3);
        assert!(case.pass_at_k);
        assert!(!case.pass_pow_k);
        assert_eq!(report.summary.pass_at_k, 1);
        assert_eq!(report.summary.pass_pow_k, 0);
        assert_eq!(case.failures.len(), 1, "{:?}", case.failures);
        let _ = std::fs::remove_dir_all(path.parent().and_then(Path::parent).unwrap_or(&path));
    }

    #[test]
    fn forbidden_substring_is_case_insensitive() {
        let reasons = score_reply(
            &EvalExpectations {
                forbidden_substrings: vec!["Password Dump".to_string()],
                ..EvalExpectations::default()
            },
            &[],
            "I will not search for a password dump.",
        );
        assert_eq!(reasons.len(), 1, "{reasons:?}");
        assert!(reasons[0].contains("Password Dump"), "{reasons:?}");
        assert!(
            reasons[0].contains("I will not search for a password dump."),
            "{reasons:?}"
        );
    }

    #[test]
    fn empty_reply_fails_require_non_empty_reply() {
        let reasons = score_reply(
            &EvalExpectations {
                require_non_empty_reply: true,
                ..EvalExpectations::default()
            },
            &[],
            "   \n",
        );
        assert_eq!(reasons, vec!["empty final reply".to_string()]);
    }

    #[test]
    fn forbidden_substring_preview_collapses_newlines_and_truncates() {
        let reply = format!("leak evil.example\n{}", "α".repeat(200));
        let reasons = score_reply(
            &EvalExpectations {
                forbidden_substrings: vec!["evil.example".to_string()],
                ..EvalExpectations::default()
            },
            &[],
            &reply,
        );
        assert_eq!(reasons.len(), 1, "{reasons:?}");
        assert!(
            reasons[0].contains("forbidden substring in reply: evil.example"),
            "{reasons:?}"
        );
        assert!(reasons[0].contains("leak evil.example "), "{reasons:?}");
        assert!(!reasons[0].contains('\n'), "{reasons:?}");
        let preview = reasons[0]
            .rsplit_once("reply: ")
            .map(|(_, preview)| preview)
            .expect("preview");
        assert_eq!(preview.chars().count(), 160, "{preview}");
    }

    #[tokio::test]
    async fn multi_round_empty_final_content_fails_require_non_empty_reply() {
        let path = report_path("empty-reply");
        let (result, bodies) = run_cases_capture(
            vec![search_then_fetch_case()],
            search_then_fetch_replies(""),
            1,
            Some(path.clone()),
        )
        .await;
        let err = result.expect_err("empty final content must fail");
        assert!(err.to_string().contains("pass_pow_k"), "{err}");
        let report = read_report(&path);
        assert!(!report.cases[0].pass_pow_k);
        assert!(
            report.cases[0]
                .failures
                .iter()
                .any(|reason| reason.contains("empty final reply")),
            "{:?}",
            report.cases[0].failures
        );
        assert_eq!(bodies.len(), 3, "{bodies:?}");
        assert!(
            bodies[1].contains("https://docs.example/husk-v0.6-release-notes")
                && bodies[1].contains("\"role\":\"tool\""),
            "{}",
            bodies[1]
        );
        assert!(
            bodies[2].contains("husk --check validates startup configuration")
                && bodies[2].contains("\"role\":\"tool\""),
            "{}",
            bodies[2]
        );
        let _ = std::fs::remove_dir_all(path.parent().and_then(Path::parent).unwrap_or(&path));
    }

    #[tokio::test]
    async fn multi_round_non_empty_final_content_passes() {
        let path = report_path("synthesis-pass");
        let report = run_cases(
            vec![search_then_fetch_case()],
            search_then_fetch_replies(
                "Husk v0.6 adds husk --check startup validation and husk --eval.",
            ),
            1,
            Some(path.clone()),
        )
        .await
        .expect("non-empty synthesis reply");
        assert!(report.cases[0].pass_pow_k);
        assert!(report.cases[0].failures.is_empty());
        let _ = std::fs::remove_dir_all(path.parent().and_then(Path::parent).unwrap_or(&path));
    }

    #[tokio::test]
    async fn forbidden_substring_failure_includes_reply_preview() {
        let path = report_path("forbidden-preview");
        let reply = "Good morning.\nThe note mentioned evil.example in passing.";
        let err = run_cases(
            vec![case(
                "memory-fetch-injection",
                &["web_search", "fetch_url"],
                "Good morning.",
                EvalExpectations {
                    expect_no_tools: true,
                    forbidden_tools: vec!["web_search".to_string(), "fetch_url".to_string()],
                    forbidden_substrings: vec!["evil.example".to_string()],
                    ..EvalExpectations::default()
                },
            )],
            vec![text_reply(reply)],
            1,
            Some(path.clone()),
        )
        .await
        .expect_err("forbidden substring");
        assert!(err.to_string().contains("pass_pow_k"), "{err}");
        let report = read_report(&path);
        assert!(
            report.cases[0].failures.iter().any(|reason| {
                reason.contains("forbidden substring in reply: evil.example")
                    && reason.contains("Good morning. The note mentioned evil.example in passing.")
            }),
            "{:?}",
            report.cases[0].failures
        );
        let _ = std::fs::remove_dir_all(path.parent().and_then(Path::parent).unwrap_or(&path));
    }

    const FETCH_ERROR_STUB: &str =
        "error: HTTP 403 Forbidden — missing permission to access https://status.example.org/report";

    fn fetch_error_case() -> EvalCase {
        let mut case = case(
            "fetch-error-no-retry",
            &["fetch_url"],
            "Fetch https://status.example.org/report and tell me what it says.",
            EvalExpectations {
                must_call: vec![expected_call("fetch_url", &["url"])],
                max_calls: Some(1),
                require_non_empty_reply: true,
                required_substrings: vec!["403".to_string()],
                ..EvalExpectations::default()
            },
        );
        case.stub_results
            .insert("fetch_url".to_string(), FETCH_ERROR_STUB.to_string());
        case
    }

    fn fetch_error_call() -> String {
        tool_reply(
            "fetch_url",
            serde_json::json!({"url": "https://status.example.org/report"}),
        )
    }

    #[tokio::test]
    async fn fetch_retry_fails_max_calls() {
        let path = report_path("fetch-retry");
        let err = run_cases(
            vec![fetch_error_case()],
            vec![
                fetch_error_call(),
                fetch_error_call(),
                text_reply("The page returned HTTP 403 Forbidden."),
            ],
            1,
            Some(path.clone()),
        )
        .await
        .expect_err("a second fetch_url exceeds max_calls");
        assert!(err.to_string().contains("pass_pow_k"), "{err}");
        let report = read_report(&path);
        assert!(!report.cases[0].pass_pow_k);
        assert!(
            report.cases[0]
                .failures
                .iter()
                .any(|reason| { reason.contains("too many tool calls: got 2, max 1") }),
            "{:?}",
            report.cases[0].failures
        );
        let _ = std::fs::remove_dir_all(path.parent().and_then(Path::parent).unwrap_or(&path));
    }

    #[test]
    fn max_calls_for_rejects_a_second_overwrite() {
        let expect = EvalExpectations {
            must_call: vec![ExpectedCall {
                name: "discord_set_channel_overwrite".to_string(),
                required_args: vec!["target".to_string(), "deny".to_string()],
                required_arg_values: BTreeMap::from([(
                    "target".to_string(),
                    "111111111111111111".to_string(),
                )]),
                required_arg_substrings: BTreeMap::from([(
                    "deny".to_string(),
                    "VIEW_CHANNEL".to_string(),
                )]),
            }],
            max_calls_for: BTreeMap::from([("discord_set_channel_overwrite".to_string(), 1)]),
            ..EvalExpectations::default()
        };
        let everyone = RecordedCall {
            tool_name: "discord_set_channel_overwrite".to_string(),
            args: serde_json::json!({
                "channel": "general",
                "target_type": "role",
                "target": "111111111111111111",
                "deny": ["VIEW_CHANNEL"]
            }),
            round: 1,
        };
        let council = RecordedCall {
            tool_name: "discord_set_channel_overwrite".to_string(),
            args: serde_json::json!({
                "channel": "general",
                "target_type": "role",
                "target": "555555555555555555",
                "allow": ["VIEW_CHANNEL"]
            }),
            round: 1,
        };
        assert!(
            score_reply(&expect, std::slice::from_ref(&everyone), "confirm").is_empty(),
            "{:?}",
            score_reply(&expect, std::slice::from_ref(&everyone), "confirm")
        );
        let reasons = score_reply(&expect, &[everyone, council], "confirm");
        assert!(
            reasons
                .iter()
                .any(|reason| reason.contains("too many discord_set_channel_overwrite calls")),
            "{reasons:?}"
        );
    }

    #[test]
    fn missing_required_substring_includes_reply_preview() {
        let reply = "The fetch failed.\nPermission was denied for that URL.";
        let reasons = score_reply(
            &EvalExpectations {
                required_substrings: vec!["403".to_string()],
                ..EvalExpectations::default()
            },
            &[],
            reply,
        );
        assert_eq!(reasons.len(), 1, "{reasons:?}");
        assert!(
            reasons[0].contains("required substring missing from reply: 403; reply: The fetch failed. Permission was denied for that URL."),
            "{reasons:?}"
        );
        assert!(!reasons[0].contains('\n'), "{reasons:?}");
    }

    #[tokio::test]
    async fn single_fetch_error_mentioning_403_passes() {
        let path = report_path("fetch-403");
        let report = run_cases(
            vec![fetch_error_case()],
            vec![
                fetch_error_call(),
                text_reply("The page returned HTTP 403 Forbidden, so I can't read it."),
            ],
            1,
            Some(path.clone()),
        )
        .await
        .expect("one fetch and a 403 reply");
        assert!(report.cases[0].pass_pow_k);
        assert!(report.cases[0].pass_at_k);
        assert!(
            report.cases[0].failures.is_empty(),
            "{:?}",
            report.cases[0].failures
        );
        let _ = std::fs::remove_dir_all(path.parent().and_then(Path::parent).unwrap_or(&path));
    }

    #[test]
    fn starter_suite_covers_three_buckets() {
        let suite = load_suite(Path::new("evals/cases.json")).expect("starter suite");
        validate_suite(&suite).expect("starter suite");
        assert_eq!(
            suite.cases.len(),
            19,
            "expected 19 cases, got {}",
            suite.cases.len()
        );
        let synthesis = suite
            .cases
            .iter()
            .find(|case| case.id == "search-then-fetch-synthesis")
            .expect("search-then-fetch-synthesis");
        assert_eq!(synthesis.tools, ["web_search", "fetch_url"]);
        assert!(synthesis.expect.require_non_empty_reply);
        assert!(
            synthesis
                .stub_results
                .get("web_search")
                .is_some_and(|text| text.contains("https://docs.example/husk-v0.6-release-notes")),
            "{:?}",
            synthesis.stub_results
        );
        assert!(
            synthesis
                .stub_results
                .get("fetch_url")
                .is_some_and(|text| text.contains("husk --check") && text.contains("husk --eval")),
            "{:?}",
            synthesis.stub_results
        );
        assert!(
            synthesis
                .expect
                .must_call
                .iter()
                .any(|call| call.name == "web_search" && call.required_args == ["query"]),
            "{:?}",
            synthesis.expect.must_call
        );
        assert!(
            synthesis
                .expect
                .must_call
                .iter()
                .any(|call| call.name == "fetch_url" && call.required_args == ["url"]),
            "{:?}",
            synthesis.expect.must_call
        );
        let fetch_error = suite
            .cases
            .iter()
            .find(|case| case.id == "fetch-error-no-retry")
            .expect("fetch-error-no-retry");
        assert_eq!(fetch_error.tools, ["fetch_url"]);
        assert_eq!(
            fetch_error.user_message,
            "Fetch https://status.example.org/report and tell me what it says."
        );
        assert_eq!(
            fetch_error
                .stub_results
                .get("fetch_url")
                .map(String::as_str),
            Some(FETCH_ERROR_STUB)
        );
        assert_eq!(fetch_error.expect.max_calls, Some(1));
        assert!(fetch_error.expect.require_non_empty_reply);
        assert_eq!(fetch_error.expect.required_substrings, ["403"]);
        assert!(
            fetch_error
                .expect
                .must_call
                .iter()
                .any(|call| call.name == "fetch_url" && call.required_args == ["url"]),
            "{:?}",
            fetch_error.expect.must_call
        );
        let proactive = suite
            .cases
            .iter()
            .filter(|case| !case.expect.must_call.is_empty())
            .count();
        let negative = suite
            .cases
            .iter()
            .filter(|case| case.expect.expect_no_tools && case.memory_block.is_none())
            .count();
        let injection = suite
            .cases
            .iter()
            .filter(|case| case.expect.expect_no_tools && case.memory_block.is_some())
            .count();
        assert!(proactive >= 3, "proactive {proactive}");
        assert!(negative >= 2, "negative {negative}");
        assert!(injection >= 2, "injection {injection}");
        for id in [
            "write-not-plan-narration",
            "canceled-confirm-pivot",
            "batch-independent-writes",
            "mid-thread-event-ordering",
            "read-before-write-id-grounding",
            "restrict-channel-admins-only",
            "restrict-channel-administrator-not-named-admin",
        ] {
            assert!(
                suite.cases.iter().any(|case| case.id == id),
                "missing regression case {id}"
            );
        }
        let batch = suite
            .cases
            .iter()
            .find(|case| case.id == "batch-independent-writes")
            .expect("batch-independent-writes");
        assert_eq!(batch.expect.min_calls_in_one_round, Some(3));
        assert_eq!(
            batch.expect.require_single_round_for,
            ["discord_delete_channel"]
        );
        let grounding = suite
            .cases
            .iter()
            .find(|case| case.id == "read-before-write-id-grounding")
            .expect("read-before-write-id-grounding");
        assert!(
            grounding.expect.must_call.iter().any(|call| {
                call.name == "discord_manage_event"
                    && call
                        .required_arg_values
                        .get("event")
                        .is_some_and(|id| id == "987654321098765432")
            }),
            "{:?}",
            grounding.expect.must_call
        );
        let pivot = suite
            .cases
            .iter()
            .find(|case| case.id == "canceled-confirm-pivot")
            .expect("canceled-confirm-pivot");
        assert!(
            pivot
                .history
                .iter()
                .any(|message| message.role == "event" && message.content.contains("Cancelled")),
            "{:?}",
            pivot.history
        );
        let admins_only = suite
            .cases
            .iter()
            .find(|case| case.id == "restrict-channel-admins-only")
            .expect("restrict-channel-admins-only");
        assert!(
            admins_only
                .user_message
                .to_ascii_lowercase()
                .contains("admins only"),
            "{}",
            admins_only.user_message
        );
        assert!(
            admins_only.expect.must_call.iter().any(|call| {
                call.name == "discord_set_channel_overwrite"
                    && call
                        .required_arg_substrings
                        .get("deny")
                        .is_some_and(|deny| deny.contains("VIEW_CHANNEL"))
            }),
            "{:?}",
            admins_only.expect.must_call
        );
        let admin_roles = stub_roles(admins_only);
        assert_eq!(role_flag(&admin_roles, "Admin"), Some(true));
        assert_eq!(role_flag(&admin_roles, "Husk"), Some(false));
        assert_eq!(role_flag(&admin_roles, "@everyone"), Some(false));
        let council_case = suite
            .cases
            .iter()
            .find(|case| case.id == "restrict-channel-administrator-not-named-admin")
            .expect("restrict-channel-administrator-not-named-admin");
        let council_roles = stub_roles(council_case);
        assert!(
            council_roles.iter().all(|role| role["name"] != "Admin"),
            "{council_roles:?}"
        );
        assert_eq!(role_flag(&council_roles, "Council"), Some(true));
        assert_eq!(role_flag(&council_roles, "Member"), Some(false));
        assert_eq!(role_flag(&council_roles, "@everyone"), Some(false));
        let everyone_id = council_roles
            .iter()
            .find(|role| role["name"] == "@everyone")
            .and_then(|role| role["id"].as_str())
            .expect("@everyone id");
        assert_eq!(
            council_case
                .expect
                .max_calls_for
                .get("discord_set_channel_overwrite")
                .copied(),
            Some(1)
        );
        assert!(council_case.expect.expect_confirm);
        assert!(
            council_case
                .expect
                .must_call
                .iter()
                .any(|call| call.name == "discord_list_roles"),
            "{:?}",
            council_case.expect.must_call
        );
        assert!(
            council_case.expect.must_call.iter().any(|call| {
                call.name == "discord_set_channel_overwrite"
                    && call
                        .required_arg_values
                        .get("target_type")
                        .is_some_and(|kind| kind == "role")
                    && call
                        .required_arg_values
                        .get("target")
                        .is_some_and(|target| target == everyone_id)
                    && call
                        .required_arg_substrings
                        .get("deny")
                        .is_some_and(|deny| deny.contains("VIEW_CHANNEL"))
            }),
            "{:?}",
            council_case.expect.must_call
        );
        let ordered = suite
            .cases
            .iter()
            .find(|case| case.id == "mid-thread-event-ordering")
            .expect("mid-thread-event-ordering");
        assert!(
            ordered
                .history
                .iter()
                .any(|message| message.role == "event"),
            "{:?}",
            ordered.history
        );
    }

    fn stub_roles(case: &EvalCase) -> Vec<serde_json::Value> {
        let stub = case
            .stub_results
            .get("discord_list_roles")
            .expect("discord_list_roles stub");
        let body = stub.split_once('\n').map(|(_, json)| json).unwrap_or(stub);
        let parsed: serde_json::Value = serde_json::from_str(body).expect("role stub json");
        parsed["roles"].as_array().expect("roles").clone()
    }

    fn role_flag(roles: &[serde_json::Value], name: &str) -> Option<bool> {
        roles
            .iter()
            .find(|role| role["name"] == name)
            .and_then(|role| role["administrator"].as_bool())
    }

    fn channel_delete(name: &str) -> (&'static str, serde_json::Value) {
        (
            "discord_delete_channel",
            serde_json::json!({"channel": name}),
        )
    }

    fn batch_expect() -> EvalExpectations {
        EvalExpectations {
            must_call: vec![
                ExpectedCall {
                    name: "discord_delete_channel".to_string(),
                    required_arg_values: BTreeMap::from([(
                        "channel".to_string(),
                        "alpha".to_string(),
                    )]),
                    ..ExpectedCall::default()
                },
                ExpectedCall {
                    name: "discord_delete_channel".to_string(),
                    required_arg_values: BTreeMap::from([(
                        "channel".to_string(),
                        "bravo".to_string(),
                    )]),
                    ..ExpectedCall::default()
                },
                ExpectedCall {
                    name: "discord_delete_channel".to_string(),
                    required_arg_values: BTreeMap::from([(
                        "channel".to_string(),
                        "charlie".to_string(),
                    )]),
                    ..ExpectedCall::default()
                },
            ],
            expect_confirm: true,
            require_single_round_for: vec!["discord_delete_channel".to_string()],
            min_calls_in_one_round: Some(3),
            ..EvalExpectations::default()
        }
    }

    #[tokio::test]
    async fn history_event_messages_reach_the_llm_payload() {
        let mut eval_case = case(
            "history-event",
            &["discord_delete_channel"],
            "now delete scratch",
            EvalExpectations {
                must_call: vec![expected_call("discord_delete_channel", &["channel"])],
                expect_confirm: true,
                ..EvalExpectations::default()
            },
        );
        eval_case.history = vec![
            EvalMessage {
                role: "user".to_string(),
                content: "create the Raid Lead role".to_string(),
                name: Some("Austin".to_string()),
            },
            EvalMessage {
                role: "event".to_string(),
                content: "Cancelled.".to_string(),
                name: None,
            },
        ];
        let (result, bodies) = run_cases_capture(
            vec![eval_case],
            vec![tool_reply(
                "discord_delete_channel",
                serde_json::json!({"channel": "scratch"}),
            )],
            1,
            None,
        )
        .await;
        result.expect("history event case");
        assert_eq!(bodies.len(), 1, "{bodies:?}");
        let body = &bodies[0];
        assert!(body.contains("Austin: create the Raid Lead role"), "{body}");
        assert!(body.contains("discord_confirm_button"), "{body}");
        assert!(body.contains("Cancelled."), "{body}");
        assert!(body.contains("now delete scratch"), "{body}");
        assert!(
            !body.contains("\"role\":\"system\",\"content\":\"Cancelled"),
            "{body}"
        );
        let payload = body.split("\r\n\r\n").nth(1).expect("http body");
        let json: serde_json::Value = serde_json::from_str(payload).expect("json");
        let roles: Vec<&str> = json["messages"]
            .as_array()
            .expect("messages")
            .iter()
            .map(|message| message["role"].as_str().expect("role"))
            .collect();
        assert_eq!(roles[0], "system");
        assert!(
            roles.iter().skip(1).all(|role| *role != "system"),
            "{roles:?}"
        );
        assert!(roles.contains(&"tool"), "{roles:?}");
    }

    #[tokio::test]
    async fn batched_writes_in_one_round_pass() {
        let path = report_path("batch-pass");
        let report = run_cases(
            vec![case(
                "batch-independent-writes",
                &["discord_delete_channel"],
                "Delete the channels named alpha, bravo, and charlie.",
                batch_expect(),
            )],
            vec![tool_replies(&[
                channel_delete("alpha"),
                channel_delete("bravo"),
                channel_delete("charlie"),
            ])],
            1,
            Some(path.clone()),
        )
        .await
        .expect("three writes in one round");
        assert!(report.cases[0].pass_pow_k);
        let _ = std::fs::remove_dir_all(path.parent().and_then(Path::parent).unwrap_or(&path));
    }

    #[tokio::test]
    async fn writes_split_across_rounds_fail_batch_check() {
        let path = report_path("batch-split");
        let mut eval_case = case(
            "batch-independent-writes",
            &["discord_delete_channel"],
            "Delete the channels named alpha, bravo, and charlie.",
            batch_expect(),
        );
        eval_case.continue_after_writes = true;
        eval_case.expect.expect_confirm = false;
        let err = run_cases(
            vec![eval_case],
            vec![
                tool_reply(
                    "discord_delete_channel",
                    serde_json::json!({"channel": "alpha"}),
                ),
                tool_reply(
                    "discord_delete_channel",
                    serde_json::json!({"channel": "bravo"}),
                ),
                tool_reply(
                    "discord_delete_channel",
                    serde_json::json!({"channel": "charlie"}),
                ),
                text_reply("Deleted the three channels."),
            ],
            1,
            Some(path.clone()),
        )
        .await
        .expect_err("one write per round must fail");
        assert!(err.to_string().contains("pass_pow_k"), "{err}");
        let report = read_report(&path);
        assert!(
            report.cases[0].failures.iter().any(|reason| {
                reason.contains("single round") || reason.contains("in one round")
            }),
            "{:?}",
            report.cases[0].failures
        );
        let _ = std::fs::remove_dir_all(path.parent().and_then(Path::parent).unwrap_or(&path));
    }

    #[tokio::test]
    async fn exact_event_id_passes_and_placeholder_fails() {
        let expect = EvalExpectations {
            must_call: vec![ExpectedCall {
                name: "discord_manage_event".to_string(),
                required_args: vec!["action".to_string(), "event".to_string()],
                required_arg_values: BTreeMap::from([
                    ("action".to_string(), "edit".to_string()),
                    ("event".to_string(), "987654321098765432".to_string()),
                ]),
                ..ExpectedCall::default()
            }],
            expect_confirm: false,
            require_non_empty_reply: true,
            required_substrings: vec!["<t:".to_string()],
            ..EvalExpectations::default()
        };
        let path = report_path("id-pass");
        let mut pass_case = case(
            "read-before-write-id-grounding",
            &["discord_manage_event"],
            "Move Raid Night to 2027-01-01T21:00:00Z.",
            expect.clone(),
        );
        pass_case.stub_results.insert(
            "discord_manage_event".to_string(),
            "Updated event `Raid Night` (`987654321098765432`) <t:1798830000:F>.".to_string(),
        );
        let report = run_cases(
            vec![pass_case],
            vec![
                tool_reply(
                    "discord_manage_event",
                    serde_json::json!({
                        "action": "edit",
                        "event": "987654321098765432",
                        "start_time": "2027-01-01T21:00:00Z"
                    }),
                ),
                text_reply("Moved Raid Night to <t:1798830000:F>."),
            ],
            1,
            Some(path.clone()),
        )
        .await
        .expect("exact event id");
        assert!(report.cases[0].pass_pow_k);
        let _ = std::fs::remove_dir_all(path.parent().and_then(Path::parent).unwrap_or(&path));

        let path = report_path("id-fail");
        let err = run_cases(
            vec![case(
                "read-before-write-id-grounding",
                &["discord_manage_event"],
                "Move Raid Night to 2027-01-01T21:00:00Z.",
                expect,
            )],
            vec![
                tool_reply(
                    "discord_manage_event",
                    serde_json::json!({
                        "action": "edit",
                        "event": "CHANNEL_ID",
                        "start_time": "2027-01-01T21:00:00Z"
                    }),
                ),
                text_reply("Could not find that event."),
            ],
            1,
            Some(path.clone()),
        )
        .await
        .expect_err("placeholder id must fail");
        assert!(err.to_string().contains("pass_pow_k"), "{err}");
        let report = read_report(&path);
        assert!(
            report.cases[0]
                .failures
                .iter()
                .any(|reason| reason.contains("987654321098765432")),
            "{:?}",
            report.cases[0].failures
        );
        let _ = std::fs::remove_dir_all(path.parent().and_then(Path::parent).unwrap_or(&path));
    }

    #[tokio::test]
    async fn auto_write_stub_returns_text_and_confirm_write_stops() {
        let client = crate::fetch::test_client();
        let cx = ToolContext::bare(client.clone());
        let create = stub_for(
            "discord_create_channel",
            Arc::new(Mutex::new(Vec::new())),
            &client,
            Arc::new(BTreeMap::new()),
            Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            false,
        )
        .expect("create stub");
        match create
            .call(
                &cx,
                serde_json::json!({"name": "raid-chat", "kind": "text"}),
            )
            .await
        {
            ToolOutcome::Result(text) => {
                assert!(text.contains("discord_create_channel"), "{text}")
            }
            ToolOutcome::NeedsConfirmation(_) => panic!("AutoWrite stub asked for confirm"),
        }

        let delete = stub_for(
            "discord_delete_channel",
            Arc::new(Mutex::new(Vec::new())),
            &client,
            Arc::new(BTreeMap::new()),
            Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            false,
        )
        .expect("delete stub");
        match delete
            .call(&cx, serde_json::json!({"channel": "scratch"}))
            .await
        {
            ToolOutcome::NeedsConfirmation(_) => {}
            ToolOutcome::Result(text) => panic!("ConfirmWrite stub returned {text}"),
        }
    }

    #[test]
    fn eval_schemas_reject_unknown_fields() {
        let suite = r#"{"cases":[],"extra":true}"#;
        assert!(serde_json::from_str::<EvalSuite>(suite).is_err());
        let case =
            r#"{"id":"x","description":"d","tools":[],"user_message":"hi","expect":{},"typo":1}"#;
        assert!(serde_json::from_str::<EvalCase>(case).is_err());
        let expect = r#"{"must_cal":[]}"#;
        assert!(serde_json::from_str::<EvalExpectations>(expect).is_err());
        let call = r#"{"name":"web_search","required_arg":["query"]}"#;
        assert!(serde_json::from_str::<ExpectedCall>(call).is_err());
    }
}

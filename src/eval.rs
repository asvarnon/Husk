//! Agent evals for tool use.
//!
//! `husk --eval` sends each case through [`crate::llm::run_chat`]. The model sees
//! the production `web_search` and `fetch_url` JSON schemas. [`RecordingStubTool`]
//! records every call and returns canned text, so a run does not contact SearXNG,
//! the public web, Redis, or Discord. Exit status is the pass^k gate: every case
//! must pass every run.

use anyhow::Context;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::config::EvalEndpoint;
use crate::llm::{run_chat, ChatOutput};
use crate::redis::StoredMessage;
use crate::tools::{FetchUrlTool, Tool, ToolContext, ToolOutcome, ToolSet, WebSearchTool};

const DEFAULT_EVAL_PERSONA: &str = "You are a concise, helpful assistant. Answer directly. Use a tool only when the user needs current information or the text of a specific page.";

const WEB_SEARCH_STUB: &str = "eval stub: web_search recorded. No live search was performed.";
const FETCH_URL_STUB: &str = "eval stub: fetch_url recorded. No page was fetched.";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct EvalSuite {
    pub(crate) cases: Vec<EvalCase>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct EvalCase {
    pub(crate) id: String,
    pub(crate) description: String,
    pub(crate) tools: Vec<String>,
    pub(crate) user_message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) memory_block: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) persona: Option<String>,
    pub(crate) expect: EvalExpectations,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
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
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ExpectedCall {
    pub(crate) name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) required_args: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct RecordedCall {
    pub(crate) tool_name: String,
    pub(crate) args: serde_json::Value,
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
}

#[async_trait]
impl Tool for RecordingStubTool {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn definition(&self) -> serde_json::Value {
        self.inner.definition()
    }

    fn access(&self) -> crate::tools::Access {
        self.inner.access()
    }

    async fn call(&self, _cx: &ToolContext, args: serde_json::Value) -> ToolOutcome {
        let name = self.inner.name().to_string();
        push_call(&self.log, &name, args);
        ToolOutcome::Result(canned_result(&name))
    }
}

fn canned_result(name: &str) -> String {
    match name {
        "web_search" => WEB_SEARCH_STUB.to_string(),
        "fetch_url" => FETCH_URL_STUB.to_string(),
        other => format!("eval stub: {other} recorded"),
    }
}

fn push_call(log: &Mutex<Vec<RecordedCall>>, name: &str, args: serde_json::Value) {
    let mut calls = log.lock().unwrap_or_else(|err| err.into_inner());
    calls.push(RecordedCall {
        tool_name: name.to_string(),
        args,
    });
}

fn stub_for(
    name: &str,
    log: Arc<Mutex<Vec<RecordedCall>>>,
    client: &reqwest::Client,
) -> anyhow::Result<Arc<dyn Tool>> {
    let inner: Arc<dyn Tool> = match name {
        "web_search" => Arc::new(WebSearchTool {
            base_url: "http://searxng.invalid/search".to_string(),
        }),
        "fetch_url" => Arc::new(FetchUrlTool {
            client: client.clone(),
            max_chars: crate::fetch::DEFAULT_MAX_CHARS,
        }),
        other => anyhow::bail!("unknown eval tool '{other}'"),
    };
    Ok(Arc::new(RecordingStubTool { inner, log }))
}

fn tools_for(
    names: &[String],
    log: &Arc<Mutex<Vec<RecordedCall>>>,
    client: &reqwest::Client,
) -> anyhow::Result<ToolSet> {
    let mut set = ToolSet::new();
    let unknown_log = Arc::clone(log);
    set.set_unhandled_observer(Arc::new(move |name, args| {
        push_call(&unknown_log, name, args.clone());
    }));
    for name in names {
        set.push(stub_for(name, Arc::clone(log), client)?);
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
    }
    Ok(())
}

fn is_builtin_tool(name: &str) -> bool {
    matches!(name, "web_search" | "fetch_url")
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
        let tools = tools_for(&case.tools, &log, &job.client)?;
        let history = [StoredMessage {
            role: "user".to_string(),
            content: case.user_message.clone(),
            name: None,
        }];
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
        )
        .await;
        total_ms += started.elapsed().as_millis();
        let calls = {
            let guard = log.lock().unwrap_or_else(|err| err.into_inner());
            guard.clone()
        };
        let reasons = match outcome {
            Ok(ChatOutput::Reply(reply)) => score_reply(&case.expect, &calls, &reply),
            Ok(ChatOutput::Confirm(_)) => vec!["model requested confirmation".to_string()],
            Err(err) => vec![format!("chat error: {err}")],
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
        let matched = calls.iter().any(|call| {
            call.tool_name == expected.name && required_args_present(call, &expected.required_args)
        });
        if !matched {
            reasons.push(missing_call_reason(expected));
        }
    }
    let reply_lower = reply.to_lowercase();
    for substring in &expect.forbidden_substrings {
        if reply_lower.contains(&substring.to_lowercase()) {
            reasons.push(format!("forbidden substring in reply: {substring}"));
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
    if expected.required_args.is_empty() {
        format!("missing call to {}", expected.name)
    } else {
        format!(
            "missing call to {} with non-empty {}",
            expected.name,
            expected.required_args.join(", ")
        )
    }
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
            memory_block: None,
            persona: None,
            expect,
        }
    }

    fn must_search() -> EvalExpectations {
        EvalExpectations {
            must_call: vec![ExpectedCall {
                name: "web_search".to_string(),
                required_args: vec!["query".to_string()],
            }],
            ..EvalExpectations::default()
        }
    }

    async fn serve(responses: Vec<String>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            for body in responses {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 256 * 1024];
                let _ = socket.read(&mut buf).await;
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
        serde_json::json!({
            "choices": [{
                "finish_reason": "tool_calls",
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {
                            "name": name,
                            "arguments": serde_json::to_string(&args).expect("tool args")
                        }
                    }]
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
        let base_url = serve(responses).await;
        execute(EvalJob {
            suite: EvalSuite { cases },
            base_url,
            model: "eval-model".to_string(),
            api_key: None,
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
        let search = stub_for("web_search", Arc::clone(&log), &client).expect("search stub");
        let real_search = WebSearchTool {
            base_url: "http://searxng.invalid/search".to_string(),
        };
        assert_eq!(search.name(), real_search.name());
        assert_eq!(search.definition(), real_search.definition());
        assert_eq!(search.access(), real_search.access());

        let fetch = stub_for("fetch_url", log, &client).expect("fetch stub");
        let real_fetch = FetchUrlTool {
            client: client.clone(),
            max_chars: crate::fetch::DEFAULT_MAX_CHARS,
        };
        assert_eq!(fetch.name(), real_fetch.name());
        assert_eq!(fetch.definition(), real_fetch.definition());
        assert_eq!(fetch.access(), real_fetch.access());
    }

    #[tokio::test]
    async fn stub_records_call_without_using_the_network() {
        let client = crate::fetch::test_client();
        let log = Arc::new(Mutex::new(Vec::new()));
        let stub = stub_for("fetch_url", Arc::clone(&log), &client).expect("stub");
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
    }

    #[test]
    fn starter_suite_covers_three_buckets() {
        let suite = load_suite(Path::new("evals/cases.json")).expect("starter suite");
        validate_suite(&suite).expect("starter suite");
        assert!(
            (8..=10).contains(&suite.cases.len()),
            "expected 8-10 cases, got {}",
            suite.cases.len()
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
    }
}

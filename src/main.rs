mod config;
mod discord_admin;
mod eval;
mod fetch;
mod handler;
mod integrations;
mod llm;
mod perms;
mod redis;
mod search;
mod speaker;
mod tools;

use anyhow::Context;
use config::StartupConfig;
use context_forge::distill::openai_compat::OpenAiCompatDistiller;
use context_forge::{
    bootstrap_prompt, ChunkingDistiller, Config, ConfigLexiconScorer, ContextForge,
};
use handler::{distill_thread, BotData, Handler, HotSwapScorer};
use redis::{now_unix, RedisState};
use serenity::all::GatewayIntents;
use serenity::Client;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::Mutex;
use tracing_subscriber::EnvFilter;

// Distill a thread ~30 min after it goes quiet, while Redis is still warm.
const IDLE_SECS: i64 = 1_800;
// Check for idle threads every 5 minutes.
const SWEEP_EVERY_SECS: u64 = 300;

// Chunk budget for distillation (chars). The distiller is wrapped in a `ChunkingDistiller`
// that splits a transcript into pieces of at most this size and distills each independently,
// so a long thread no longer arrives at llama-server as one giant prompt. Peak prefill — and
// the host-RAM prompt-cache buffers sized to it — is what was tripping the OOM killer on the
// shared gamehost; bounding the per-call prompt bounds that. ~8K chars ≈ 2K tokens.
const DISTILL_CHUNK_CHARS: usize = 8_000;
// Per-request distiller timeout. With bounded chunks each call is small, but the gamehost's
// game-server process contends for CPU, so a chunk can still be slow — give it generous
// headroom rather than failing and retrying next sweep (Husk issue #4).
const DISTILL_TIMEOUT_SECS: u64 = 600;

const USAGE: &str = "usage: husk [--check | --check-manifests [path] | --eval <cases.json> [--runs N] [--out <report.json>]]";

#[derive(Debug)]
enum Mode {
    Run,
    Check,
    CheckManifests {
        path: Option<PathBuf>,
    },
    Eval {
        cases: PathBuf,
        runs: u32,
        out: Option<PathBuf>,
    },
}

fn mode_from_args() -> anyhow::Result<Mode> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    parse_mode(&args)
}

fn parse_mode(args: &[String]) -> anyhow::Result<Mode> {
    if args.is_empty() {
        return Ok(Mode::Run);
    }
    if args.len() == 1 && args[0] == "--check" {
        return Ok(Mode::Check);
    }
    if args[0] == "--check-manifests" {
        return parse_check_manifests(&args[1..]);
    }
    if args[0] == "--eval" {
        return parse_eval(&args[1..]);
    }
    anyhow::bail!("{USAGE}")
}

fn parse_check_manifests(args: &[String]) -> anyhow::Result<Mode> {
    match args {
        [] => Ok(Mode::CheckManifests { path: None }),
        [path] if !path.starts_with('-') => Ok(Mode::CheckManifests {
            path: Some(PathBuf::from(path)),
        }),
        _ => anyhow::bail!("{USAGE}"),
    }
}

fn parse_eval(args: &[String]) -> anyhow::Result<Mode> {
    let mut rest = args.iter();
    let Some(cases) = rest.next() else {
        anyhow::bail!("{USAGE}");
    };
    if cases.starts_with('-') {
        anyhow::bail!("{USAGE}");
    }
    let mut runs = 1u32;
    let mut out = None;
    let mut saw_runs = false;
    let mut saw_out = false;
    while let Some(flag) = rest.next() {
        match flag.as_str() {
            "--runs" => {
                if saw_runs {
                    anyhow::bail!("--runs was given more than once");
                }
                saw_runs = true;
                let Some(raw) = rest.next() else {
                    anyhow::bail!("{USAGE}");
                };
                let parsed = raw.parse::<u32>().ok().filter(|value| *value > 0);
                let Some(parsed) = parsed else {
                    anyhow::bail!("--runs must be a positive integer");
                };
                runs = parsed;
            }
            "--out" => {
                if saw_out {
                    anyhow::bail!("--out was given more than once");
                }
                saw_out = true;
                let Some(path) = rest.next() else {
                    anyhow::bail!("{USAGE}");
                };
                if path.starts_with('-') {
                    anyhow::bail!("{USAGE}");
                }
                out = Some(PathBuf::from(path.as_str()));
            }
            _ => anyhow::bail!("{USAGE}"),
        }
    }
    Ok(Mode::Eval {
        cases: PathBuf::from(cases.as_str()),
        runs,
        out,
    })
}

fn preflight() -> anyhow::Result<()> {
    let config = StartupConfig::from_env()?;
    let onboarded_dir = integrations::onboarded_dir_for_state(&config.state_path);
    let catalog = integrations::load_runtime(
        config.manifests_dir.as_deref(),
        Some(onboarded_dir.as_path()),
        &config.onboard_allow_hosts,
    )
    .map_err(|err| anyhow::anyhow!(err))?;
    integrations::Executor::new()?;
    for failed in &catalog.failed {
        for diagnostic in &failed.diagnostics {
            tracing::warn!("{diagnostic}");
        }
    }
    tracing::info!(
        manifests = catalog.loaded.len(),
        skipped = catalog.failed.len(),
        "startup check passed"
    );
    Ok(())
}

fn check_manifests_cli(path: Option<PathBuf>) -> anyhow::Result<()> {
    let env_dir = std::env::var("HUSK_MANIFESTS_DIR")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let allow = integrations::Allowlist::from_env();
    let onboarded_dir = default_onboarded_dir();
    let report = integrations::check_manifests_with(
        path.as_deref(),
        env_dir.as_deref(),
        Some(onboarded_dir.as_path()),
        &allow,
    );
    write_stdout(&report.text)?;
    if report.ok {
        Ok(())
    } else {
        std::process::exit(1);
    }
}

fn default_onboarded_dir() -> PathBuf {
    let state_path = match std::env::var("HUSK_STATE_PATH")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
    {
        Some(path) => PathBuf::from(path),
        None => {
            let db = std::env::var("CONTEXT_FORGE_DB")
                .ok()
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| {
                    let home = std::env::var("HOME")
                        .or_else(|_| std::env::var("USERPROFILE"))
                        .unwrap_or_else(|_| ".".to_string());
                    format!("{home}/.context-forge/discord.db")
                });
            PathBuf::from(db)
                .parent()
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."))
                .join("husk-integrations.json")
        }
    };
    integrations::onboarded_dir_for_state(&state_path)
}

fn write_stdout(text: &str) -> anyhow::Result<()> {
    use std::io::Write;
    let mut out = std::io::stdout();
    out.write_all(text.as_bytes())?;
    out.flush()?;
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .init();

    match mode_from_args()? {
        Mode::Check => preflight(),
        Mode::CheckManifests { path } => check_manifests_cli(path),
        Mode::Run => run(StartupConfig::from_env()?).await,
        Mode::Eval { cases, runs, out } => eval::run_from_env(&cases, runs, out).await,
    }
}

async fn run(config: StartupConfig) -> anyhow::Result<()> {
    let StartupConfig {
        token,
        llm_base_url,
        llm_model,
        llm_api_key,
        redis_url,
        searxng_url,
        system_prompt,
        owner_id,
        lexicon_path,
        cf_english_lexicon,
        cf_persona_lexicon,
        fetch_max_chars,
        db_path,
        secrets_key,
        state_path,
        webhook_addr,
        manifests_dir,
        onboard_allow_hosts,
        guardrails,
    } = config;

    // Client::new() sets no request timeout. Bound the shared LLM and SearXNG
    // client so a stalled socket cannot hang a turn. Ten redirects matches
    // reqwest's default policy, written out so it cannot drift silently.
    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(600))
        .redirect(reqwest::redirect::Policy::limited(10))
        .build()
        .context("shared HTTP client")?;
    // Separate from `http`: that client may reach SearXNG on the LAN. Page
    // fetches use a resolver that only returns public addresses.
    let fetch_client = fetch::public_client()?;

    // Long-term memory store (context-forge). Durable path on the host running the bot.
    let db_path_buf = PathBuf::from(&db_path);
    if let Some(parent) = db_path_buf.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let model_cache = db_path_buf
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."))
        .join("models");
    // Config is #[non_exhaustive] — must build via Default then mutate (no struct literal).
    #[allow(clippy::field_reassign_with_default)]
    let cf_config = {
        let mut c = Config::default();
        c.db_path = db_path_buf;
        c.recency_half_life_secs = 2_592_000.0; // 30d — historian recall, not recency-biased
        c.max_entries = 50_000;
        c
    };
    let persona_scorer: Option<ConfigLexiconScorer> = if let Some(ref path) = lexicon_path {
        if path.exists() {
            match ConfigLexiconScorer::from_file(path) {
                Ok(s) => Some(s),
                Err(e) => {
                    tracing::warn!("failed to load lexicon from {path:?}: {e}");
                    None
                }
            }
        } else {
            let prompt = bootstrap_prompt(&system_prompt);
            let result: anyhow::Result<ConfigLexiconScorer> = async {
                let body = serde_json::json!({
                    "model": &llm_model,
                    "messages": [{"role": "user", "content": prompt}],
                    "stream": false
                });
                let mut req = http
                    .post(format!("{llm_base_url}/chat/completions"))
                    .json(&body);
                if let Some(ref key) = llm_api_key {
                    req = req.bearer_auth(key);
                }
                let val: serde_json::Value = req.send().await?.json().await?;
                let content = val["choices"][0]["message"]["content"]
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("no content in bootstrap response"))?;
                let toml_str = {
                    let mut in_block = false;
                    let mut lines: Vec<&str> = Vec::new();
                    for line in content.lines() {
                        if !in_block && line.trim_start().starts_with("```toml") {
                            in_block = true;
                            continue;
                        }
                        if in_block {
                            if line.trim() == "```" {
                                break;
                            }
                            lines.push(line);
                        }
                    }
                    if lines.is_empty() {
                        return Err(anyhow::anyhow!("no TOML block in bootstrap response"));
                    }
                    lines.join("\n")
                };
                let scorer = toml_str
                    .parse::<ConfigLexiconScorer>()
                    .map_err(|e| anyhow::anyhow!("lexicon parse error: {e}"))?;
                std::fs::write(path, &toml_str)?;
                tracing::info!("lexicon bootstrapped and saved to {path:?}");
                Ok(scorer)
            }
            .await;
            match result {
                Ok(s) => Some(s),
                Err(e) => {
                    tracing::warn!(
                        "lexicon bootstrap failed, continuing without persona scorer: {e}"
                    );
                    None
                }
            }
        }
    } else {
        None
    };

    let live_scorer = Arc::new(RwLock::new(persona_scorer));
    // Accumulate optional scorer layers. Each builder method consumes the current builder and
    // returns it with that scorer added, so enabling both flags keeps both layers.
    let mut cf_builder = ContextForge::builder(cf_config).with_embedding_model(&model_cache);
    if cf_english_lexicon {
        cf_builder = cf_builder.with_default_english_scorer();
    }
    if cf_persona_lexicon {
        cf_builder = cf_builder.with_persona_scorer(HotSwapScorer(live_scorer.clone()));
    }
    tracing::info!(
        english_lexicon = cf_english_lexicon,
        persona_lexicon = cf_persona_lexicon,
        "context-forge lexicon scorer configuration"
    );
    let cf = Arc::new(cf_builder.build().await?);
    let embedded = cf
        .backfill_embeddings(32, |done, total| {
            tracing::info!(done, total, "embedding backfill");
        })
        .await?;
    if embedded > 0 {
        tracing::info!(embedded, "backfill complete");
    }

    // Distiller points at the SAME backend the bot chats with (the same OpenAI-compat endpoint),
    // so distillation adds no infra and the model stays warm. Wrapped in a `ChunkingDistiller`:
    // the chunk budget is the caller's policy (deployment-specific — it's our host's RAM, not the
    // library's concern), so Husk supplies it here. The default `Structural` reduce keeps the
    // merge deterministic and model-free — no extra prompt, no extra OOM risk.
    // `llm_base_url` is the full OpenAI base (version path included); the distiller appends only
    // `/chat/completions`, so we pass it verbatim — no `/v1` assumption here. Since context-forge
    // 0.8.2 the distiller supports TLS (rustls) and bearer auth, so `LLM_API_KEY` applies to
    // distillation too — a hosted https:// gateway works.
    let mut inner = OpenAiCompatDistiller::new(llm_base_url.clone(), llm_model.clone())?
        .with_timeout_secs(DISTILL_TIMEOUT_SECS);
    if let Some(ref key) = llm_api_key {
        inner = inner.with_api_key(key.as_str());
    }
    let distiller = Arc::new(ChunkingDistiller::new(inner, DISTILL_CHUNK_CHARS));

    let redis_state = Arc::new(Mutex::new(RedisState::connect(&redis_url).await?));

    let onboarded_dir = integrations::onboarded_dir_for_state(&state_path);
    let registry = integrations::LiveRegistry::load(
        manifests_dir.as_deref(),
        onboarded_dir,
        onboard_allow_hosts,
    )
    .map_err(|e| anyhow::anyhow!(e))?;
    let catalog = registry.snapshot();
    for failed in &catalog.failed {
        for diagnostic in &failed.diagnostics {
            tracing::warn!("{diagnostic}");
        }
    }
    let store = integrations::IntegrationStore::open(state_path, secrets_key).await?;
    let executor = Arc::new(integrations::Executor::new()?);
    executor.bind_registry(registry.clone());

    let data = Arc::new(BotData {
        redis: redis_state.clone(),
        llm_base_url,
        llm_model,
        llm_api_key,
        llm_guardrails: guardrails,
        searxng_url,
        system_prompt,
        http,
        fetch_client,
        fetch_max_chars,
        cf,
        distiller,
        lexicon_path,
        live_scorer,
        owner_id,
        registry,
        executor,
        store,
    });

    // Idle sweep: the PRIMARY distill trigger. Distills threads that went quiet ~30 min ago while
    // Redis still holds their history, so neither the 24h TTL nor the archive event is load-bearing.
    {
        let data = data.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(SWEEP_EVERY_SECS));
            loop {
                tick.tick().await;
                let cutoff = now_unix() - IDLE_SECS;
                let due = {
                    let mut redis = data.redis.lock().await;
                    redis.idle_threads(cutoff).await.unwrap_or_default()
                };
                for (guild_id, thread_id) in due {
                    match distill_thread(&data, guild_id, thread_id).await {
                        Ok(Some(n)) => {
                            tracing::info!("idle-distilled thread {thread_id}: {n} entries")
                        }
                        Ok(None) => {}
                        Err(e) => tracing::warn!("idle distill failed for {thread_id}: {e:?}"),
                    }
                }
            }
        });
    }

    let intents =
        GatewayIntents::GUILD_MESSAGES | GatewayIntents::MESSAGE_CONTENT | GatewayIntents::GUILDS;

    let mut client = Client::builder(&token, intents)
        .event_handler(Handler { data: data.clone() })
        .await?;

    if let Some(addr) = webhook_addr {
        let listener = tokio::net::TcpListener::bind(&addr).await?;
        tracing::info!(%addr, "webhook listener");
        let hook_state = Arc::new(integrations::webhook::HookState {
            registry: data.registry.clone(),
            store: data.store.clone(),
            dedupe: Arc::new(integrations::webhook::RedisDedupe { redis: redis_state }),
            per_token: Arc::new(integrations::webhook::WindowLimiter::new(
                30,
                Duration::from_secs(60),
            )),
            per_ip: Arc::new(integrations::webhook::WindowLimiter::new(
                60,
                Duration::from_secs(60),
            )),
            poster: Arc::new(integrations::webhook::DiscordPoster {
                http: client.http.clone(),
            }),
        });
        tokio::spawn(async move {
            if let Err(err) = integrations::webhook::serve(listener, hook_state, 65_536).await {
                tracing::error!("webhook listener stopped: {err}");
            }
        });
    }

    tracing::info!("Cawl Inferior awakens");
    client.start().await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(raw: &[&str]) -> Vec<String> {
        raw.iter().copied().map(str::to_string).collect()
    }

    #[test]
    fn no_args_runs() {
        assert!(matches!(parse_mode(&[]).expect("mode"), Mode::Run));
    }

    #[test]
    fn check_mode() {
        assert!(matches!(
            parse_mode(&args(&["--check"])).expect("mode"),
            Mode::Check
        ));
    }

    #[test]
    fn check_manifests_mode() {
        assert!(matches!(
            parse_mode(&args(&["--check-manifests"])).expect("mode"),
            Mode::CheckManifests { path: None }
        ));
        match parse_mode(&args(&["--check-manifests", "manifests"])).expect("mode") {
            Mode::CheckManifests { path } => {
                assert_eq!(path, Some(PathBuf::from("manifests")));
            }
            _ => panic!("expected check-manifests"),
        }
    }

    #[test]
    fn eval_flags_in_either_order() {
        let forward = parse_mode(&args(&[
            "--eval",
            "evals/cases.json",
            "--runs",
            "3",
            "--out",
            "evals/results/run.json",
        ]))
        .expect("eval");
        let swapped = parse_mode(&args(&[
            "--eval",
            "evals/cases.json",
            "--out",
            "evals/results/run.json",
            "--runs",
            "3",
        ]))
        .expect("eval");
        for mode in [forward, swapped] {
            match mode {
                Mode::Eval { cases, runs, out } => {
                    assert_eq!(cases, PathBuf::from("evals/cases.json"));
                    assert_eq!(runs, 3);
                    assert_eq!(out, Some(PathBuf::from("evals/results/run.json")));
                }
                Mode::Run | Mode::Check | Mode::CheckManifests { .. } => {
                    panic!("expected eval mode")
                }
            }
        }
    }

    #[test]
    fn unknown_flag_includes_usage() {
        let err = parse_mode(&args(&["--bogus"])).expect_err("usage");
        assert!(err.to_string().contains(USAGE), "{err}");
    }

    #[test]
    fn runs_must_be_positive() {
        let err = parse_mode(&args(&["--eval", "cases.json", "--runs", "0"])).expect_err("runs");
        assert!(err.to_string().contains("--runs"), "{err}");
    }
}

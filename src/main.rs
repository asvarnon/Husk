mod discord_admin;
mod fetch;
mod handler;
mod integrations;
mod llm;
mod perms;
mod redis;
mod search;
mod tools;

use anyhow::Context;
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

/// First of `primary` then `alias` that is set and non-blank (trimmed). Lets the runner-neutral
/// `LLM_*` names take precedence while keeping the legacy `OLLAMA_*` names working.
fn env_alias(primary: &str, alias: &str) -> Option<String> {
    [primary, alias]
        .into_iter()
        .filter_map(|k| std::env::var(k).ok())
        .map(|v| v.trim().to_string())
        .find(|v| !v.is_empty())
}

/// Trim whitespace and trailing slashes from a configured base URL so that
/// `{base}/chat/completions` composes cleanly. The base URL is the full OpenAI
/// base *including* the version path — `.../v1` for OpenAI/Ollama/llama-server,
/// `.../api/paas/v4` for Z.ai (GLM) — exactly as an OpenAI SDK's `baseURL`
/// expects. Husk appends only `/chat/completions`; it does not assume `/v1`.
fn normalize_base_url(raw: &str) -> String {
    raw.trim().trim_end_matches('/').to_string()
}

/// Integer env var, clamped to `min..=max`. Blank, missing, unparsable, and
/// out-of-range values use `default` and log a warning when the value was set.
fn env_usize(name: &str, default: usize, min: usize, max: usize) -> usize {
    match std::env::var(name) {
        Ok(value) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                return default;
            }
            match trimmed.parse::<usize>() {
                Ok(n) if (min..=max).contains(&n) => n,
                Ok(n) => {
                    tracing::warn!(
                        name,
                        value = n,
                        default,
                        min,
                        max,
                        "env var out of range; using default"
                    );
                    default
                }
                Err(_) => {
                    tracing::warn!(
                        name,
                        value = trimmed,
                        default,
                        "invalid integer env var; using default"
                    );
                    default
                }
            }
        }
        Err(_) => default,
    }
}

fn env_bool(name: &str, default: bool) -> bool {
    match std::env::var(name) {
        Ok(value) => match value.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            "" => default,
            other => {
                tracing::warn!(
                    name,
                    value = other,
                    default,
                    "invalid boolean env var; using default"
                );
                default
            }
        },
        Err(_) => default,
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .init();

    let token = std::env::var("DISCORD_TOKEN").context("DISCORD_TOKEN not set")?;
    // Runner-neutral config: any OpenAI-compatible backend (Ollama, llama.cpp, LM Studio, …).
    // The legacy `OLLAMA_*` names still work as aliases so existing deployments don't break.
    let llm_base_url = env_alias("LLM_BASE_URL", "OLLAMA_HOST")
        .map(|s| normalize_base_url(&s))
        .context("Set LLM_BASE_URL (or legacy OLLAMA_HOST)")?;
    let llm_model =
        env_alias("LLM_MODEL", "OLLAMA_MODEL").context("Set LLM_MODEL (or legacy OLLAMA_MODEL)")?;
    // Optional bearer token for the chat endpoint (LM Studio / hosted gateways). Local runners
    // ignore it. The same key is passed to the distiller below.
    let llm_api_key = std::env::var("LLM_API_KEY")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let redis_url = std::env::var("REDIS_URL").context("REDIS_URL not set")?;
    // Optional: without SEARXNG_URL the bot runs fine, it just doesn't offer web search.
    // Treat a blank value (e.g. `SEARXNG_URL=` in .env) the same as absent.
    let searxng_url = std::env::var("SEARXNG_URL")
        .ok()
        .filter(|s| !s.trim().is_empty());
    if searxng_url.is_none() {
        tracing::info!("SEARXNG_URL not set — web search disabled");
    }
    let system_prompt: String = std::env::var("PERSONA").context("No Persona set.")?;
    // The persona lexicon is one global file. Discord default permissions can be overridden
    // per server, so `/lexicon` also requires this user id. Unset disables the command.
    let owner_id = match std::env::var("HUSK_OWNER_ID") {
        Ok(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(
                    trimmed
                        .parse::<u64>()
                        .context("HUSK_OWNER_ID must be a Discord user id")?,
                )
            }
        }
        Err(_) => None,
    };
    if owner_id.is_none() {
        tracing::warn!("HUSK_OWNER_ID is unset — /lexicon is disabled");
    }

    let lexicon_path: Option<PathBuf> = std::env::var("LEXICON_CONFIG")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);
    let cf_english_lexicon = env_bool("CONTEXT_FORGE_ENGLISH_LEXICON", false);
    let cf_persona_lexicon = env_bool("CONTEXT_FORGE_PERSONA_LEXICON", true);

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
    let fetch_max_chars = env_usize(
        "HUSK_FETCH_MAX_CHARS",
        fetch::DEFAULT_MAX_CHARS,
        1_000,
        100_000,
    );

    // Long-term memory store (context-forge). Durable path on the host running the bot.
    let db_path = std::env::var("CONTEXT_FORGE_DB").unwrap_or_else(|_| {
        let home = std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .unwrap_or_else(|_| ".".to_string());
        format!("{home}/.context-forge/discord.db")
    });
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

    let manifests = integrations::load_builtin()
        .map_err(|e| anyhow::anyhow!(e))?
        .into_iter()
        .map(Arc::new)
        .collect::<Vec<_>>();
    let secrets_key = match std::env::var("HUSK_SECRETS_KEY") {
        Ok(raw) if !raw.trim().is_empty() => Some(
            integrations::parse_secrets_key(&raw)
                .map_err(|err| anyhow::anyhow!("HUSK_SECRETS_KEY: {err}"))?,
        ),
        _ => {
            tracing::warn!("HUSK_SECRETS_KEY is unset — integration secrets cannot be saved");
            None
        }
    };
    let state_path = std::env::var("HUSK_STATE_PATH")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let parent = PathBuf::from(&db_path)
                .parent()
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| PathBuf::from("."));
            parent.join("husk-integrations.json")
        });
    let store = integrations::IntegrationStore::open(state_path, secrets_key).await?;
    let executor = Arc::new(integrations::Executor::new()?);
    let webhook_addr = std::env::var("HUSK_WEBHOOK_ADDR")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let data = Arc::new(BotData {
        redis: redis_state.clone(),
        llm_base_url,
        llm_model,
        llm_api_key,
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
        manifests,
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
            manifests: Arc::new(
                data.manifests
                    .iter()
                    .map(|m| (**m).clone())
                    .collect::<Vec<_>>(),
            ),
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

    #[test]
    fn normalize_bare_url_unchanged() {
        assert_eq!(
            normalize_base_url("http://localhost:8080"),
            "http://localhost:8080"
        );
    }

    #[test]
    fn normalize_strips_trailing_slash() {
        assert_eq!(
            normalize_base_url("http://localhost:8080/"),
            "http://localhost:8080"
        );
    }

    #[test]
    fn normalize_preserves_v1_version_path() {
        // The version segment is part of the base URL and must NOT be stripped.
        assert_eq!(
            normalize_base_url("http://localhost:8080/v1"),
            "http://localhost:8080/v1"
        );
    }

    #[test]
    fn normalize_preserves_version_path_and_strips_only_trailing_slash() {
        assert_eq!(
            normalize_base_url("https://api.openai.com/v1/"),
            "https://api.openai.com/v1"
        );
    }

    #[test]
    fn normalize_preserves_non_v1_version_path() {
        // Z.ai (GLM) serves on /api/paas/v4 — no /v1 anywhere.
        assert_eq!(
            normalize_base_url("https://api.z.ai/api/paas/v4"),
            "https://api.z.ai/api/paas/v4"
        );
    }

    #[test]
    fn normalize_trims_whitespace() {
        assert_eq!(
            normalize_base_url("  http://localhost:11434  "),
            "http://localhost:11434"
        );
    }
}

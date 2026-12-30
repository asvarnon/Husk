//! Startup settings. Normal startup and `--check` both call [`StartupConfig::from_env`].
//! `husk --eval` uses [`EvalEndpoint`], which reads only the LLM settings.

use anyhow::Context;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

/// Environment required to start Husk, parsed once.
pub(crate) struct StartupConfig {
    pub(crate) token: String,
    pub(crate) llm_base_url: String,
    pub(crate) llm_model: String,
    pub(crate) llm_api_key: Option<String>,
    pub(crate) redis_url: String,
    pub(crate) searxng_url: Option<String>,
    pub(crate) system_prompt: String,
    pub(crate) owner_id: Option<u64>,
    pub(crate) lexicon_path: Option<PathBuf>,
    pub(crate) cf_english_lexicon: bool,
    pub(crate) cf_persona_lexicon: bool,
    pub(crate) fetch_max_chars: usize,
    pub(crate) db_path: String,
    pub(crate) secrets_key: Option<[u8; 32]>,
    pub(crate) state_path: PathBuf,
    pub(crate) webhook_addr: Option<SocketAddr>,
}

impl StartupConfig {
    /// Read process environment. This is the only startup parser.
    pub(crate) fn from_env() -> anyhow::Result<Self> {
        Self::from_vars(|name| std::env::var(name).ok())
    }

    fn from_vars(get: impl Fn(&str) -> Option<String>) -> anyhow::Result<Self> {
        let token = match get("DISCORD_TOKEN") {
            Some(value) if !value.trim().is_empty() => value,
            _ => anyhow::bail!("DISCORD_TOKEN not set"),
        };
        let llm_base_url = match env_alias(&get, "LLM_BASE_URL", "OLLAMA_HOST") {
            Some(value) => normalize_base_url(&value),
            None => anyhow::bail!("Set LLM_BASE_URL (or legacy OLLAMA_HOST)"),
        };
        check_url(&llm_base_url, "LLM_BASE_URL", &["http", "https"])?;
        let llm_model = env_alias(&get, "LLM_MODEL", "OLLAMA_MODEL")
            .context("Set LLM_MODEL (or legacy OLLAMA_MODEL)")?;
        // Optional bearer token for the chat endpoint (LM Studio / hosted gateways). Local
        // runners ignore it. The same key is passed to the distiller.
        let llm_api_key = get("LLM_API_KEY")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let redis_url = match get("REDIS_URL").map(|value| value.trim().to_string()) {
            Some(value) if !value.is_empty() => {
                check_url(&value, "REDIS_URL", &["redis", "rediss"])?;
                value
            }
            _ => anyhow::bail!("REDIS_URL not set"),
        };
        // Optional: without SEARXNG_URL the bot runs fine, it just doesn't offer web search.
        // Treat a blank value (e.g. `SEARXNG_URL=` in .env) the same as absent.
        let searxng_url = match get("SEARXNG_URL").map(|value| value.trim().to_string()) {
            Some(value) if !value.is_empty() => {
                check_url(&value, "SEARXNG_URL", &["http", "https"])?;
                Some(value)
            }
            _ => {
                tracing::info!("SEARXNG_URL not set — web search disabled");
                None
            }
        };
        let system_prompt = match get("PERSONA") {
            Some(value) if !value.trim().is_empty() => value,
            _ => anyhow::bail!("No Persona set."),
        };
        // The persona lexicon is one global file. Discord default permissions can be overridden
        // per server, so `/lexicon` also requires this user id. Unset disables the command.
        let owner_id = match get("HUSK_OWNER_ID") {
            Some(raw) => {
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
            None => None,
        };
        if owner_id.is_none() {
            tracing::warn!("HUSK_OWNER_ID is unset — /lexicon is disabled");
        }

        let lexicon_path = get("LEXICON_CONFIG")
            .filter(|value| !value.trim().is_empty())
            .map(PathBuf::from);
        let cf_english_lexicon = env_bool(&get, "CONTEXT_FORGE_ENGLISH_LEXICON", false);
        let cf_persona_lexicon = env_bool(&get, "CONTEXT_FORGE_PERSONA_LEXICON", true);
        let fetch_max_chars = env_usize(
            &get,
            "HUSK_FETCH_MAX_CHARS",
            crate::fetch::DEFAULT_MAX_CHARS,
            1_000,
            100_000,
        );
        let db_path = match get("CONTEXT_FORGE_DB") {
            Some(path) => path,
            None => {
                let home = get("HOME")
                    .or_else(|| get("USERPROFILE"))
                    .unwrap_or_else(|| ".".to_string());
                format!("{home}/.context-forge/discord.db")
            }
        };
        let secrets_key = match get("HUSK_SECRETS_KEY") {
            Some(raw) if !raw.trim().is_empty() => Some(
                crate::integrations::parse_secrets_key(&raw)
                    .map_err(|err| anyhow::anyhow!("HUSK_SECRETS_KEY: {err}"))?,
            ),
            _ => {
                tracing::warn!("HUSK_SECRETS_KEY is unset — integration secrets cannot be saved");
                None
            }
        };
        let state_path = match get("HUSK_STATE_PATH").filter(|value| !value.trim().is_empty()) {
            Some(path) => PathBuf::from(path),
            None => default_state_path(&db_path),
        };
        let webhook_addr = match get("HUSK_WEBHOOK_ADDR").map(|value| value.trim().to_string()) {
            Some(raw) if !raw.is_empty() => Some(
                raw.parse::<SocketAddr>()
                    .context("HUSK_WEBHOOK_ADDR must be an ip:port socket address")?,
            ),
            _ => None,
        };

        Ok(Self {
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
        })
    }
}

/// LLM settings for `husk --eval`. Discord and Redis are not read.
pub(crate) struct EvalEndpoint {
    pub(crate) base_url: String,
    pub(crate) model: String,
    pub(crate) api_key: Option<String>,
}

impl EvalEndpoint {
    pub(crate) fn from_env() -> anyhow::Result<Self> {
        Self::from_vars(|name| std::env::var(name).ok())
    }

    pub(crate) fn from_vars(get: impl Fn(&str) -> Option<String>) -> anyhow::Result<Self> {
        let base_url = match env_alias(&get, "LLM_BASE_URL", "OLLAMA_HOST") {
            Some(value) => normalize_base_url(&value),
            None => anyhow::bail!("Set LLM_BASE_URL (or legacy OLLAMA_HOST)"),
        };
        check_url(&base_url, "LLM_BASE_URL", &["http", "https"])?;
        let model = match env_alias(&get, "LLM_MODEL", "OLLAMA_MODEL") {
            Some(value) => value,
            None => anyhow::bail!("Set LLM_MODEL (or legacy OLLAMA_MODEL)"),
        };
        let api_key = get("LLM_API_KEY")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        Ok(Self {
            base_url,
            model,
            api_key,
        })
    }
}

/// First of `primary` then `alias` that is set and non-blank (trimmed). Lets the runner-neutral
/// `LLM_*` names take precedence while keeping the legacy `OLLAMA_*` names working.
fn env_alias(get: &impl Fn(&str) -> Option<String>, primary: &str, alias: &str) -> Option<String> {
    [primary, alias]
        .into_iter()
        .filter_map(get)
        .map(|value| value.trim().to_string())
        .find(|value| !value.is_empty())
}

/// Trim whitespace and trailing slashes from a configured base URL so that
/// `{base}/chat/completions` composes cleanly. The base URL is the full OpenAI
/// base *including* the version path — `.../v1` for OpenAI/Ollama/llama-server,
/// `.../api/paas/v4` for Z.ai (GLM) — exactly as an OpenAI SDK's `baseURL`
/// expects. Husk appends only `/chat/completions`; it does not assume `/v1`.
fn normalize_base_url(raw: &str) -> String {
    raw.trim().trim_end_matches('/').to_string()
}

fn check_url(raw: &str, name: &str, schemes: &[&str]) -> anyhow::Result<()> {
    let parsed = url::Url::parse(raw).with_context(|| format!("{name} is not a valid URL"))?;
    if schemes.iter().any(|scheme| parsed.scheme() == *scheme) {
        Ok(())
    } else {
        let allowed = schemes.join(" or ");
        anyhow::bail!("{name} must use {allowed}")
    }
}

fn default_state_path(db_path: &str) -> PathBuf {
    let parent = PathBuf::from(db_path)
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    parent.join("husk-integrations.json")
}

/// Integer env var, clamped to `min..=max`. Blank, missing, unparsable, and
/// out-of-range values use `default` and log a warning when the value was set.
fn env_usize(
    get: &impl Fn(&str) -> Option<String>,
    name: &str,
    default: usize,
    min: usize,
    max: usize,
) -> usize {
    match get(name) {
        Some(value) => {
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
        None => default,
    }
}

fn env_bool(get: &impl Fn(&str) -> Option<String>, name: &str, default: bool) -> bool {
    match get(name) {
        Some(value) => match value.trim().to_ascii_lowercase().as_str() {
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
        None => default,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn sample() -> HashMap<String, String> {
        HashMap::from([
            ("DISCORD_TOKEN".to_string(), "token".to_string()),
            (
                "LLM_BASE_URL".to_string(),
                "http://127.0.0.1:8080/v1/".to_string(),
            ),
            ("LLM_MODEL".to_string(), "husk-model".to_string()),
            (
                "REDIS_URL".to_string(),
                "rediss://127.0.0.1:6379".to_string(),
            ),
            ("PERSONA".to_string(), "persona".to_string()),
        ])
    }

    fn parse(vars: &HashMap<String, String>) -> anyhow::Result<StartupConfig> {
        StartupConfig::from_vars(|key| vars.get(key).cloned())
    }

    fn parse_err(vars: &HashMap<String, String>) -> String {
        match parse(vars) {
            Ok(_) => panic!("expected startup config to fail"),
            Err(err) => err.to_string(),
        }
    }

    #[test]
    fn valid_config() {
        let mut vars = sample();
        vars.insert("HUSK_OWNER_ID".to_string(), "42".to_string());
        vars.insert(
            "HUSK_WEBHOOK_ADDR".to_string(),
            "127.0.0.1:8080".to_string(),
        );
        vars.insert("HUSK_SECRETS_KEY".to_string(), "ab".repeat(32));
        vars.insert(
            "SEARXNG_URL".to_string(),
            "https://search.example/search".to_string(),
        );
        let cfg = parse(&vars).expect("valid config");
        assert_eq!(cfg.token, "token");
        assert_eq!(cfg.llm_base_url, "http://127.0.0.1:8080/v1");
        assert_eq!(cfg.llm_model, "husk-model");
        assert_eq!(cfg.redis_url, "rediss://127.0.0.1:6379");
        assert_eq!(cfg.system_prompt, "persona");
        assert_eq!(cfg.owner_id, Some(42));
        assert_eq!(
            cfg.webhook_addr,
            Some("127.0.0.1:8080".parse().expect("socket address"))
        );
        assert!(cfg.secrets_key.is_some());
        assert_eq!(
            cfg.searxng_url.as_deref(),
            Some("https://search.example/search")
        );

        let mut alias = sample();
        alias.remove("LLM_BASE_URL");
        alias.remove("LLM_MODEL");
        alias.insert(
            "OLLAMA_HOST".to_string(),
            "http://127.0.0.1:11434/v1/".to_string(),
        );
        alias.insert("OLLAMA_MODEL".to_string(), "legacy".to_string());
        let cfg = parse(&alias).expect("legacy alias");
        assert_eq!(cfg.llm_base_url, "http://127.0.0.1:11434/v1");
        assert_eq!(cfg.llm_model, "legacy");
    }

    #[test]
    fn bad_redis_url() {
        let mut vars = sample();
        vars.insert("REDIS_URL".to_string(), "not-a-url".to_string());
        let err = parse_err(&vars);
        assert!(err.contains("REDIS_URL"), "{err}");
    }

    #[test]
    fn bad_llm_base_url() {
        let mut vars = sample();
        vars.insert(
            "LLM_BASE_URL".to_string(),
            "ftp://example.com/v1".to_string(),
        );
        let err = parse_err(&vars);
        assert!(err.contains("LLM_BASE_URL"), "{err}");
    }

    #[test]
    fn bad_webhook_addr() {
        let mut vars = sample();
        vars.insert("HUSK_WEBHOOK_ADDR".to_string(), "not-an-addr".to_string());
        let err = parse_err(&vars);
        assert!(err.contains("HUSK_WEBHOOK_ADDR"), "{err}");
    }

    #[test]
    fn bad_owner_id() {
        let mut vars = sample();
        vars.insert("HUSK_OWNER_ID".to_string(), "notanumber".to_string());
        let err = parse_err(&vars);
        assert!(err.contains("HUSK_OWNER_ID"), "{err}");
    }

    #[test]
    fn eval_endpoint_does_not_require_discord_or_redis() {
        let vars = HashMap::from([
            (
                "LLM_BASE_URL".to_string(),
                "http://127.0.0.1:8080/v1/".to_string(),
            ),
            ("LLM_MODEL".to_string(), "husk-model".to_string()),
            ("LLM_API_KEY".to_string(), " secret ".to_string()),
        ]);
        let endpoint = EvalEndpoint::from_vars(|key| vars.get(key).cloned()).expect("endpoint");
        assert_eq!(endpoint.base_url, "http://127.0.0.1:8080/v1");
        assert_eq!(endpoint.model, "husk-model");
        assert_eq!(endpoint.api_key.as_deref(), Some("secret"));

        let mut alias = vars;
        alias.remove("LLM_BASE_URL");
        alias.remove("LLM_MODEL");
        alias.insert(
            "OLLAMA_HOST".to_string(),
            "http://127.0.0.1:11434/v1/".to_string(),
        );
        alias.insert("OLLAMA_MODEL".to_string(), "legacy".to_string());
        let endpoint = EvalEndpoint::from_vars(|key| alias.get(key).cloned()).expect("alias");
        assert_eq!(endpoint.base_url, "http://127.0.0.1:11434/v1");
        assert_eq!(endpoint.model, "legacy");

        let missing = HashMap::<String, String>::new();
        let err = match EvalEndpoint::from_vars(|key| missing.get(key).cloned()) {
            Ok(_) => panic!("expected eval endpoint to fail"),
            Err(err) => err.to_string(),
        };
        assert!(err.contains("LLM_BASE_URL"), "{err}");
        assert!(!err.contains("DISCORD_TOKEN"), "{err}");
        assert!(!err.contains("REDIS_URL"), "{err}");
    }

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

/// Property checks that startup URL and socket parsing fail closed.
#[cfg(test)]
mod proptest_invariants {
    use super::*;
    use proptest::prelude::*;
    use std::collections::HashMap;

    fn sample() -> HashMap<String, String> {
        HashMap::from([
            ("DISCORD_TOKEN".to_string(), "token".to_string()),
            (
                "LLM_BASE_URL".to_string(),
                "http://127.0.0.1:8080/v1/".to_string(),
            ),
            ("LLM_MODEL".to_string(), "husk-model".to_string()),
            (
                "REDIS_URL".to_string(),
                "rediss://127.0.0.1:6379".to_string(),
            ),
            ("PERSONA".to_string(), "persona".to_string()),
        ])
    }

    fn parse(vars: &HashMap<String, String>) -> anyhow::Result<StartupConfig> {
        StartupConfig::from_vars(|key| vars.get(key).cloned())
    }

    fn scheme_strategy() -> impl Strategy<Value = String> {
        "[a-z][a-z0-9+.-]{0,12}"
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 128,
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        #[test]
        fn non_http_llm_and_searxng_schemes_are_rejected(scheme in scheme_strategy()) {
            prop_assume!(!matches!(scheme.as_str(), "http" | "https"));
            let url = format!("{scheme}://127.0.0.1:8080/v1");

            let mut llm = sample();
            llm.insert("LLM_BASE_URL".to_string(), url.clone());
            prop_assert!(parse(&llm).is_err(), "LLM_BASE_URL accepted {url}");

            let mut search = sample();
            search.insert("SEARXNG_URL".to_string(), url.clone());
            prop_assert!(parse(&search).is_err(), "SEARXNG_URL accepted {url}");
        }

        #[test]
        fn non_redis_schemes_are_rejected(scheme in scheme_strategy()) {
            prop_assume!(!matches!(scheme.as_str(), "redis" | "rediss"));
            let url = format!("{scheme}://127.0.0.1:6379");
            let mut vars = sample();
            vars.insert("REDIS_URL".to_string(), url.clone());
            prop_assert!(parse(&vars).is_err(), "REDIS_URL accepted {url}");
        }

        #[test]
        fn non_socket_webhook_addrs_are_rejected(raw in ".{1,64}") {
            prop_assume!(!raw.trim().is_empty());
            prop_assume!(raw.trim().parse::<SocketAddr>().is_err());
            let mut vars = sample();
            vars.insert("HUSK_WEBHOOK_ADDR".to_string(), raw.clone());
            prop_assert!(
                parse(&vars).is_err(),
                "HUSK_WEBHOOK_ADDR accepted {raw:?}"
            );
        }

        #[test]
        fn garbage_urls_do_not_panic(raw in ".{0,48}") {
            let mut llm = sample();
            llm.insert("LLM_BASE_URL".to_string(), raw.clone());
            let _ = parse(&llm);

            let mut redis = sample();
            redis.insert("REDIS_URL".to_string(), raw.clone());
            let _ = parse(&redis);

            let mut search = sample();
            search.insert("SEARXNG_URL".to_string(), raw);
            let _ = parse(&search);
        }
    }
}

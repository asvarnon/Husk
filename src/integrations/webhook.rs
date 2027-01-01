//! Inbound webhooks. A request is mapped to a guild by the hashed route token,
//! never by the payload. Handling posts a fixed template and does not call the
//! executor, so a webhook cannot perform a write and does not reach the LLM.

use axum::body::Bytes;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use axum::Router;
use hmac::Mac;
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;

use super::manifest::InboundAuth;
use super::project::{project, render_template, scalar_at};
use super::store::IntegrationStore;
use crate::integrations::guards::GuardEnv;
use crate::perms::DenyAllChannels;

pub const DEDUPE_TTL_SECS: u64 = 600;

#[async_trait::async_trait]
pub trait NoticePoster: Send + Sync {
    async fn post(&self, channel_id: u64, content: String) -> Result<(), String>;
}

#[async_trait::async_trait]
pub trait Dedupe: Send + Sync {
    /// Returns true when this key is new.
    async fn claim(&self, key: &str, ttl_secs: u64) -> Result<bool, String>;
}

#[cfg(test)]
pub struct MemoryDedupe {
    seen: Mutex<HashMap<String, Instant>>,
}

#[cfg(test)]
impl MemoryDedupe {
    pub fn new() -> Self {
        Self {
            seen: Mutex::new(HashMap::new()),
        }
    }

    fn lock_seen(&self) -> std::sync::MutexGuard<'_, HashMap<String, Instant>> {
        self.seen.lock().unwrap_or_else(|err| err.into_inner())
    }
}

#[cfg(test)]
impl Default for MemoryDedupe {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
#[async_trait::async_trait]
impl Dedupe for MemoryDedupe {
    async fn claim(&self, key: &str, ttl_secs: u64) -> Result<bool, String> {
        let mut seen = self.lock_seen();
        let now = Instant::now();
        seen.retain(|_, expiry| *expiry > now);
        if seen.contains_key(key) {
            return Ok(false);
        }
        seen.insert(key.to_string(), now + Duration::from_secs(ttl_secs));
        Ok(true)
    }
}

pub struct WindowLimiter {
    max: u32,
    window: Duration,
    hits: Mutex<HashMap<String, VecDeque<Instant>>>,
}

impl WindowLimiter {
    pub fn new(max: u32, window: Duration) -> Self {
        Self {
            max,
            window,
            hits: Mutex::new(HashMap::new()),
        }
    }

    fn lock_hits(&self) -> std::sync::MutexGuard<'_, HashMap<String, VecDeque<Instant>>> {
        self.hits.lock().unwrap_or_else(|err| err.into_inner())
    }

    pub fn allow(&self, key: &str, now: Instant) -> bool {
        let mut hits = self.lock_hits();
        let queue = hits.entry(key.to_string()).or_default();
        while queue
            .front()
            .is_some_and(|t| now.duration_since(*t) > self.window)
        {
            queue.pop_front();
        }
        if queue.len() as u32 >= self.max {
            return false;
        }
        queue.push_back(now);
        true
    }
}

pub struct RedisDedupe {
    pub redis: Arc<tokio::sync::Mutex<crate::redis::RedisState>>,
}

#[async_trait::async_trait]
impl Dedupe for RedisDedupe {
    async fn claim(&self, key: &str, ttl_secs: u64) -> Result<bool, String> {
        let mut redis = self.redis.lock().await;
        let stored: Option<String> = redis::cmd("SET")
            .arg(format!("husk:hookdedupe:{key}"))
            .arg("1")
            .arg("EX")
            .arg(ttl_secs)
            .arg("NX")
            .query_async(&mut redis.conn)
            .await
            .map_err(|err| err.to_string())?;
        Ok(stored.is_some())
    }
}

pub struct DiscordPoster {
    pub http: Arc<serenity::http::Http>,
}

#[async_trait::async_trait]
impl NoticePoster for DiscordPoster {
    async fn post(&self, channel_id: u64, content: String) -> Result<(), String> {
        use serenity::all::{ChannelId, CreateAllowedMentions, CreateMessage};
        let mentions = CreateAllowedMentions::new()
            .everyone(false)
            .all_users(false)
            .all_roles(false);
        ChannelId::new(channel_id)
            .send_message(
                &self.http,
                CreateMessage::new()
                    .content(content)
                    .allowed_mentions(mentions),
            )
            .await
            .map(|_| ())
            .map_err(|err| err.to_string())
    }
}

pub struct HookState {
    pub registry: Arc<crate::integrations::LiveRegistry>,
    pub store: Arc<IntegrationStore>,
    pub dedupe: Arc<dyn Dedupe>,
    pub per_token: Arc<WindowLimiter>,
    pub per_ip: Arc<WindowLimiter>,
    pub poster: Arc<dyn NoticePoster>,
}

pub fn router(state: Arc<HookState>, body_limit: usize) -> Router {
    Router::new()
        .route("/hooks/:integration/:token", post(receive))
        .layer(DefaultBodyLimit::max(body_limit))
        .with_state(state)
}

pub async fn serve(
    listener: tokio::net::TcpListener,
    state: Arc<HookState>,
    body_limit: usize,
) -> std::io::Result<()> {
    let app = router(state, body_limit).into_make_service_with_connect_info::<SocketAddr>();
    axum::serve(listener, app).await
}

async fn receive(
    State(state): State<Arc<HookState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path((integration, token)): Path<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> StatusCode {
    let Some(loaded) = state.registry.find(&integration) else {
        return StatusCode::NOT_FOUND;
    };
    let manifest = &loaded.manifest;
    let Some(inbound) = &manifest.inbound else {
        return StatusCode::NOT_FOUND;
    };
    if body.len() > inbound.max_body_bytes {
        return StatusCode::PAYLOAD_TOO_LARGE;
    }
    let token_hash = hash_token(&token);
    let Some((guild_id, route)) = state.store.find_webhook(&integration, &token_hash).await else {
        return StatusCode::UNAUTHORIZED;
    };
    let now = Instant::now();
    if !state.per_token.allow(&token_hash, now) || !state.per_ip.allow(&peer.ip().to_string(), now)
    {
        return StatusCode::TOO_MANY_REQUESTS;
    }
    let secret = match state
        .store
        .reveal_secret_or_env(guild_id, manifest, &inbound.secret)
        .await
    {
        Ok(Some(secret)) => secret,
        _ => return StatusCode::UNAUTHORIZED,
    };
    let presented = headers
        .get(&inbound.header)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let authed = match inbound.auth {
        InboundAuth::SharedHeader => shared_header_eq(&secret, presented),
        InboundAuth::HmacSha256 => verify_hmac_sha256(
            secret.as_bytes(),
            &body,
            presented,
            inbound.signature_prefix.as_deref(),
        ),
    };
    // Drop the secret before any further work.
    let _ = secret;
    if !authed {
        return StatusCode::UNAUTHORIZED;
    }
    if let Some(name) = &inbound.timestamp_header {
        let raw = headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if !timestamp_fresh(raw, 300) {
            return StatusCode::UNAUTHORIZED;
        }
    }
    let value = match parse_webhook_json(&body) {
        Ok(value) => value,
        Err(()) => return StatusCode::BAD_REQUEST,
    };
    let event_name = if inbound.event_pointer.is_empty() {
        route.event.clone()
    } else {
        match scalar_at(&value, &inbound.event_pointer) {
            Some(name) => name,
            None => return StatusCode::BAD_REQUEST,
        }
    };
    if !inbound.event_pointer.is_empty() && event_name != route.event && !route.event.is_empty() {
        // A token bound to one event does not accept another event name from the payload.
        return StatusCode::FORBIDDEN;
    }
    let Some(event) = inbound.events.get(&event_name) else {
        return StatusCode::BAD_REQUEST;
    };
    if event.post != super::manifest::PostKind::Template {
        return StatusCode::BAD_REQUEST;
    }
    if let Some(check) = &event.guild_check {
        let config = crate::integrations::executor::resolve_config(
            manifest,
            guild_id,
            &state.store.config_overrides(guild_id, &integration).await,
        );
        let params = std::collections::BTreeMap::new();
        let channels = DenyAllChannels;
        // Guild check only compares a field. Channel view is unused here.
        let env = GuardEnv {
            response: &value,
            params: &params,
            config: &config,
            guild_id,
            invoker_id: 0,
            channels: &channels,
        };
        let guard = crate::integrations::manifest::Guard::ResponseFieldEquals {
            pointer: check.pointer.clone(),
            equals: check.equals.clone(),
        };
        if crate::integrations::guards::check_guards(&[guard], &env)
            .await
            .is_err()
        {
            return StatusCode::FORBIDDEN;
        }
    }
    let dedupe_key = dedupe_key(&integration, &token_hash, &headers, inbound, &body);
    match state.dedupe.claim(&dedupe_key, DEDUPE_TTL_SECS).await {
        Ok(true) => {}
        Ok(false) => return StatusCode::OK,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE,
    }
    let projected = project(&value, &event.include);
    let text = render_template(&event.template, &projected);
    // Post only. No executor, no LLM, no write.
    if let Err(err) = state.poster.post(route.channel_id, text).await {
        tracing::warn!(integration, "webhook notice failed: {err}");
    }
    StatusCode::OK
}

/// Accept only a JSON object, and only if it stays within a small nesting depth.
/// The byte cap is applied before this runs. The model never sees this value.
fn parse_webhook_json(body: &[u8]) -> Result<Value, ()> {
    if body.is_empty() || !json_within_depth(body, 16) {
        return Err(());
    }
    let mut de = serde_json::Deserializer::from_slice(body);
    let value = Value::deserialize(&mut de).map_err(|_| ())?;
    de.end().map_err(|_| ())?;
    if value.is_object() {
        Ok(value)
    } else {
        Err(())
    }
}

/// Scan the raw JSON and reject anything nested deeper than `max_depth`.
fn json_within_depth(body: &[u8], max_depth: u32) -> bool {
    let mut depth = 0u32;
    let mut in_string = false;
    let mut escape = false;
    for &byte in body {
        if in_string {
            if escape {
                escape = false;
            } else if byte == b'\\' {
                escape = true;
            } else if byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'{' | b'[' => {
                depth += 1;
                if depth > max_depth {
                    return false;
                }
            }
            b'}' | b']' => {
                if depth == 0 {
                    return false;
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    !in_string && depth == 0
}

fn dedupe_key(
    integration: &str,
    token_hash: &str,
    headers: &HeaderMap,
    inbound: &super::manifest::Inbound,
    body: &[u8],
) -> String {
    if let Some(name) = &inbound.delivery_id_header {
        if let Some(id) = headers.get(name).and_then(|v| v.to_str().ok()) {
            if !id.is_empty() {
                return format!("{integration}:{token_hash}:id:{id}");
            }
        }
    }
    let digest = hex::encode(Sha256::digest(body));
    format!("{integration}:{token_hash}:body:{digest}")
}

pub fn hash_token(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

pub fn shared_header_eq(expected: &str, provided: &str) -> bool {
    let left = Sha256::digest(expected.as_bytes());
    let right = Sha256::digest(provided.as_bytes());
    left.ct_eq(&right).into()
}

pub fn verify_hmac_sha256(
    secret: &[u8],
    body: &[u8],
    header_value: &str,
    prefix: Option<&str>,
) -> bool {
    let presented = match prefix {
        Some(prefix) => match header_value.strip_prefix(prefix) {
            Some(rest) => rest,
            None => return false,
        },
        None => header_value,
    };
    let presented = presented.trim();
    let Ok(bytes) = hex::decode(presented) else {
        return false;
    };
    let Ok(mut mac) = hmac::Hmac::<Sha256>::new_from_slice(secret) else {
        return false;
    };
    mac.update(body);
    mac.verify_slice(&bytes).is_ok()
}

pub fn timestamp_fresh(raw: &str, window_secs: i64) -> bool {
    let Ok(stamp) = raw.trim().parse::<i64>() else {
        return false;
    };
    let now = chrono::Utc::now().timestamp();
    (now - stamp).abs() <= window_secs
}

#[cfg(test)]
pub fn sign_hmac_sha256(secret: &[u8], body: &[u8]) -> String {
    let mut mac = hmac::Hmac::<Sha256>::new_from_slice(secret).expect("hmac key");
    mac.update(body);
    hex::encode(mac.finalize().into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::integrations::store::WebhookRoute;
    use std::sync::Mutex as StdMutex;

    struct Rec {
        posts: StdMutex<Vec<(u64, String)>>,
    }

    #[async_trait::async_trait]
    impl NoticePoster for Rec {
        async fn post(&self, channel_id: u64, content: String) -> Result<(), String> {
            self.posts
                .lock()
                .expect("posts")
                .push((channel_id, content));
            Ok(())
        }
    }

    fn state_with(store: Arc<IntegrationStore>, poster: Arc<Rec>) -> Arc<HookState> {
        let registry = crate::integrations::LiveRegistry::from_catalog(
            crate::integrations::catalog::load_builtin_catalog().unwrap(),
            std::path::PathBuf::from("husk-onboarded-test"),
            crate::integrations::Allowlist::default(),
        );
        Arc::new(HookState {
            registry,
            store,
            dedupe: Arc::new(MemoryDedupe::new()),
            per_token: Arc::new(WindowLimiter::new(30, Duration::from_secs(60))),
            per_ip: Arc::new(WindowLimiter::new(60, Duration::from_secs(60))),
            poster,
        })
    }

    async fn call(state: Arc<HookState>, token: &str, header: &str, body: &str) -> StatusCode {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let limit = 65_536;
        tokio::spawn(async move {
            let _ = serve(listener, state, limit).await;
        });
        let client = crate::fetch::test_client();
        client
            .post(format!("http://{addr}/hooks/raidhelper/{token}"))
            .header("Authorization", header)
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .unwrap()
            .status()
    }

    #[test]
    fn hmac_and_shared_header_accept_the_right_secret_only() {
        assert!(shared_header_eq("abc", "abc"));
        assert!(!shared_header_eq("abc", "abd"));
        assert!(!shared_header_eq("abc", "abc "));
        let body = br#"{"title":"x"}"#;
        let sig = sign_hmac_sha256(b"topsecret", body);
        assert!(verify_hmac_sha256(b"topsecret", body, &sig, None));
        assert!(verify_hmac_sha256(
            b"topsecret",
            body,
            &format!("sha256={sig}"),
            Some("sha256=")
        ));
        assert!(!verify_hmac_sha256(b"other", body, &sig, None));
        assert!(!verify_hmac_sha256(b"topsecret", b"tampered", &sig, None));
    }

    #[test]
    fn timestamp_window() {
        let now = chrono::Utc::now().timestamp();
        assert!(timestamp_fresh(&now.to_string(), 300));
        assert!(!timestamp_fresh(&(now - 301).to_string(), 300));
        assert!(!timestamp_fresh("not-a-time", 300));
    }

    #[test]
    fn limiter_trips() {
        let limiter = WindowLimiter::new(2, Duration::from_secs(60));
        let now = Instant::now();
        assert!(limiter.allow("a", now));
        assert!(limiter.allow("a", now));
        assert!(!limiter.allow("a", now));
        assert!(limiter.allow("b", now));
    }

    #[tokio::test]
    async fn valid_webhook_posts_a_template_and_rejects_the_rest() {
        let store = IntegrationStore::memory();
        store.set_enabled(42, "raidhelper", true).await.unwrap();
        store
            .set_secret(42, "raidhelper", "webhook_key", "hook-secret")
            .await
            .unwrap();
        let token = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        store
            .set_webhook(
                42,
                "raidhelper",
                WebhookRoute {
                    token_hash: hash_token(token),
                    channel_id: 77,
                    event: "event.create".into(),
                },
            )
            .await
            .unwrap();
        let poster = Arc::new(Rec {
            posts: StdMutex::new(Vec::new()),
        });
        let body = r#"{"title":"Hyjal @everyone","date":"Sat","time":"20:00","serverId":"42"}"#;
        let status = call(
            state_with(store.clone(), poster.clone()),
            token,
            "hook-secret",
            body,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let posts = poster.posts.lock().unwrap().clone();
        assert_eq!(posts.len(), 1);
        assert_eq!(posts[0].0, 77);
        assert!(posts[0].1.contains("Hyjal"));
        assert!(!posts[0].1.contains("@everyone"));

        let bad_token = call(
            state_with(store.clone(), poster.clone()),
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "hook-secret",
            body,
        )
        .await;
        assert_eq!(bad_token, StatusCode::UNAUTHORIZED);

        let bad_header = call(
            state_with(store.clone(), poster.clone()),
            token,
            "nope",
            body,
        )
        .await;
        assert_eq!(bad_header, StatusCode::UNAUTHORIZED);

        let wrong_server = r#"{"title":"Hyjal","date":"Sat","time":"20:00","serverId":"999"}"#;
        let mismatch = call(
            state_with(store.clone(), poster.clone()),
            token,
            "hook-secret",
            wrong_server,
        )
        .await;
        assert_eq!(mismatch, StatusCode::FORBIDDEN);

        let huge = "x".repeat(70_000);
        let oversized = call(
            state_with(store, poster.clone()),
            token,
            "hook-secret",
            &huge,
        )
        .await;
        assert_eq!(oversized, StatusCode::PAYLOAD_TOO_LARGE);
        // The foreign server and the failures did not post.
        assert_eq!(poster.posts.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn duplicate_body_does_not_post_twice() {
        let store = IntegrationStore::memory();
        store.set_enabled(42, "raidhelper", true).await.unwrap();
        store
            .set_secret(42, "raidhelper", "webhook_key", "hook-secret")
            .await
            .unwrap();
        let token = "cccccccccccccccccccccccccccccccc";
        store
            .set_webhook(
                42,
                "raidhelper",
                WebhookRoute {
                    token_hash: hash_token(token),
                    channel_id: 77,
                    event: "event.create".into(),
                },
            )
            .await
            .unwrap();
        let poster = Arc::new(Rec {
            posts: StdMutex::new(Vec::new()),
        });
        let state = state_with(store, poster.clone());
        let body = r#"{"title":"Hyjal","date":"Sat","time":"20:00","serverId":"42"}"#;
        assert_eq!(
            call(state.clone(), token, "hook-secret", body).await,
            StatusCode::OK
        );
        assert_eq!(
            call(state, token, "hook-secret", body).await,
            StatusCode::OK
        );
        assert_eq!(poster.posts.lock().unwrap().len(), 1);
    }
}

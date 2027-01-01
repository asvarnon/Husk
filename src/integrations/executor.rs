//! The only code that performs outbound integration HTTP.
//!
//! Order for a read: validate model args, check permissions, bind params from
//! the invoker (never from the model for hidden sources), request, guards,
//! allowlist, size cap, label as untrusted.
//!
//! Order for a write: the same through guards (preflight response and/or bound
//! params), then stop for Confirm. The click runs `execute_confirmed`, which
//! checks permissions and guards again before the write.

use reqwest::redirect::Policy;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use super::guards::{check_guards, GuardEnv};
use super::manifest::*;
use super::project::{
    applied_receipt, fallback_preview, label_untrusted, project, render_preview,
    truncate_utf8_bytes,
};
use super::validate::required_names;
use crate::perms::{effective_permissions, satisfies};
use crate::tools::{IntegrationPending, PendingAction, ToolContext};

#[derive(Debug)]
pub enum ExecError {
    Denied(String),
    Failed(String),
}

impl ExecError {
    pub fn into_tool_text(self) -> String {
        match self {
            ExecError::Denied(msg) | ExecError::Failed(msg) => {
                if msg.starts_with("error:") || msg.starts_with("denied:") {
                    msg
                } else {
                    format!("error: {msg}")
                }
            }
        }
    }
}

pub fn integration_client(https_only: bool) -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .redirect(Policy::none())
        .https_only(https_only)
        .connect_timeout(Duration::from_secs(5))
        // Per-request timeouts override this ceiling. The ceiling is the
        // largest timeout a manifest may declare.
        .timeout(Duration::from_secs(MAX_TIMEOUT_SECS))
        .build()
}

pub struct Executor {
    https_client: reqwest::Client,
    http_client: reqwest::Client,
    /// Test-only. Production is https unless the manifest sets `allow_http`.
    allow_http: bool,
    allow: super::ssrf::Allowlist,
    registry: RwLock<Option<Arc<super::registry::LiveRegistry>>>,
}

impl Executor {
    pub fn new() -> Result<Self, reqwest::Error> {
        Ok(Self {
            https_client: integration_client(true)?,
            http_client: integration_client(false)?,
            allow_http: false,
            allow: super::ssrf::Allowlist::from_env(),
            registry: RwLock::new(None),
        })
    }

    /// Same redirect policy and timeouts, but http is allowed so tests can use a local server.
    #[cfg(test)]
    pub fn for_tests() -> Self {
        Self {
            https_client: integration_client(false).expect("integration HTTP client"),
            http_client: integration_client(false).expect("integration HTTP client"),
            allow_http: true,
            allow: super::ssrf::Allowlist::default(),
            registry: RwLock::new(None),
        }
    }

    pub fn bind_registry(&self, registry: Arc<super::registry::LiveRegistry>) {
        *self
            .registry
            .write()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(registry);
    }

    #[cfg(test)]
    pub fn set_allowlist(&mut self, allow: super::ssrf::Allowlist) {
        self.allow = allow;
    }

    #[cfg(test)]
    pub fn client(&self) -> &reqwest::Client {
        &self.http_client
    }

    fn http_allowed(&self, manifest: &Manifest) -> bool {
        self.allow_http || manifest.allow_http
    }

    fn client_for(&self, url: &reqwest::Url) -> &reqwest::Client {
        if url.scheme() == "http" {
            &self.http_client
        } else {
            &self.https_client
        }
    }

    fn onboarded(&self, id: &str) -> bool {
        self.registry
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .as_ref()
            .and_then(|registry| registry.find(id))
            .is_some_and(|item| item.origin == super::catalog::ManifestOrigin::Onboarded)
    }

    /// Resolve, re-check, and pin addresses for onboarded integrations so a
    /// later DNS answer cannot move the socket onto a blocked range.
    async fn pinned_client(
        &self,
        manifest: &Manifest,
        base_url: &str,
        url: &reqwest::Url,
    ) -> Result<Option<reqwest::Client>, ExecError> {
        if !self.onboarded(&manifest.id) {
            return Ok(None);
        }
        let ips = super::ssrf::validate_onboard_base_url(base_url, &self.allow)
            .await
            .map_err(|err| ExecError::Failed(format!("error: {err}")))?;
        if ips.is_empty() {
            return Ok(None);
        }
        let Some(host) = url.host_str() else {
            return Err(ExecError::Failed("error: base_url has no host".into()));
        };
        let host = host
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
            .unwrap_or(host);
        let port = url.port_or_known_default().unwrap_or(443);
        let addrs = super::ssrf::pin_addrs(port, &ips);
        let builder = reqwest::Client::builder()
            .redirect(Policy::none())
            .https_only(url.scheme() == "https")
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(MAX_TIMEOUT_SECS))
            .resolve_to_addrs(host, &addrs);
        builder.build().map(Some).map_err(|_| {
            ExecError::Failed("error: connect: could not build a pinned client".into())
        })
    }
}

/// Manifest `base_url`, or a guild/env override when the manifest declares `config.base_url`.
pub fn effective_base_url(
    manifest: &Manifest,
    config: &BTreeMap<String, String>,
) -> Result<String, ExecError> {
    if let Some(decl) = manifest.config.get("base_url") {
        if decl.required && !config.contains_key("base_url") {
            return Err(ExecError::Failed(
                "error: config 'base_url' is not set".into(),
            ));
        }
    }
    let raw = if manifest.config.contains_key("base_url") {
        config
            .get("base_url")
            .map(String::as_str)
            .unwrap_or(manifest.base_url.as_str())
    } else {
        manifest.base_url.as_str()
    };
    // Accept http or https here. `build_url` rejects HTTP unless the manifest
    // sets `allow_http` or the test executor is talking to a local stub.
    crate::integrations::validate::validate_base_url(raw, true)
        .map_err(|err| ExecError::Failed(format!("error: {err}")))?;
    Ok(raw.to_string())
}

pub struct Prepared {
    pub summary: String,
    pub params: BTreeMap<String, Value>,
    pub config: BTreeMap<String, String>,
    pub base_url: String,
}

/// Validate, authorize, and bind. Does not perform HTTP.
pub fn prepare(
    manifest: &Manifest,
    op_name: &str,
    cx: &ToolContext,
    args: &Value,
    enabled: bool,
    op_enabled: bool,
    config_overrides: &BTreeMap<String, String>,
) -> Result<Prepared, ExecError> {
    let op = manifest
        .op(op_name)
        .ok_or_else(|| ExecError::Failed(format!("unknown op {op_name}")))?;
    let guild_id = cx
        .guild_id
        .map(|g| g.get())
        .ok_or_else(|| ExecError::Denied("denied: integrations are not available in DMs".into()))?;
    if cx.private_thread {
        return Err(ExecError::Denied(
            "denied: integrations are not available in private threads".into(),
        ));
    }
    if cx.invoker_id.get() == 0 {
        return Err(ExecError::Denied("denied: missing invoker".into()));
    }
    tracing::debug!(
        invoker = %cx.invoker_id,
        channel = %cx.channel_id,
        perm_channel = %cx.perm_channel_id,
        roles = cx.invoker_roles.len(),
        bot = %cx.bot_id,
        "preparing integration call"
    );
    if !enabled || !op_enabled {
        return Err(ExecError::Denied(format!(
            "denied: {} is not enabled for that action in this server",
            manifest.display_name
        )));
    }
    validate_model_args(op, args)?;
    if !permissions_allow(op, cx) {
        return Err(ExecError::Denied(
            "denied: you do not have permission for that".into(),
        ));
    }
    let config = resolve_config(manifest, guild_id, config_overrides);
    let params = bind_params(
        op,
        args,
        cx.invoker_id.get(),
        guild_id,
        cx.perm_channel_id.get(),
        &config,
    )?;
    let summary = summarize(manifest, op_name, &params);
    let base_url = effective_base_url(manifest, &config)?;
    Ok(Prepared {
        summary,
        params,
        config,
        base_url,
    })
}

pub fn permissions_allow(op: &Op, cx: &ToolContext) -> bool {
    if cx.private_thread || cx.guild_id.is_none() {
        return false;
    }
    let required = required_bits(op);
    let effective = effective_permissions(cx.invoker_perms, cx.bot_perms, cx.timed_out);
    satisfies(effective, required)
}

pub fn required_bits(op: &Op) -> serenity::all::Permissions {
    let mut bits = serenity::all::Permissions::empty();
    for name in required_names(op) {
        if let Some(flag) = crate::perms::parse_permission_name(&name) {
            bits |= flag;
        }
    }
    bits
}

pub fn resolve_config(
    manifest: &Manifest,
    guild_id: u64,
    overrides: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (name, decl) in &manifest.config {
        if let Some(value) = overrides.get(name) {
            out.insert(name.clone(), value.clone());
        } else if decl.default_from == Some(DefaultFrom::GuildId) {
            out.insert(name.clone(), guild_id.to_string());
        } else if let Some(env) = decl.env.as_deref() {
            if let Some(value) = crate::integrations::validate::env_value(env) {
                out.insert(name.clone(), value);
            }
        }
    }
    out
}

pub fn validate_model_args(op: &Op, args: &Value) -> Result<(), ExecError> {
    let empty = Map::new();
    let map = match args {
        Value::Object(map) => map,
        Value::Null => &empty,
        _ => {
            return Err(ExecError::Failed(
                "error: tool arguments must be a JSON object".into(),
            ))
        }
    };
    for key in map.keys() {
        match op.params.get(key) {
            Some(param) if param.is_model() => {}
            _ => {
                return Err(ExecError::Failed(format!(
                    "error: unexpected argument '{key}'"
                )))
            }
        }
    }
    for (name, param) in &op.params {
        if !param.is_model() {
            continue;
        }
        match map.get(name) {
            None if param.model_required() => {
                return Err(ExecError::Failed(format!(
                    "error: missing argument '{name}'"
                )))
            }
            None => {}
            Some(value) => check_model_value(name, param, value)?,
        }
    }
    Ok(())
}

fn check_model_value(name: &str, param: &Param, value: &Value) -> Result<(), ExecError> {
    match param.ty {
        ParamType::String => {
            let Some(text) = value.as_str() else {
                return Err(ExecError::Failed(format!(
                    "error: '{name}' must be a string"
                )));
            };
            if let Some(max) = param.max_length {
                if text.chars().count() > max {
                    return Err(ExecError::Failed(format!("error: '{name}' is too long")));
                }
            }
            if let Some(pattern) = &param.pattern {
                let re = regex::Regex::new(pattern).map_err(|_| {
                    ExecError::Failed(format!("error: '{name}' pattern is invalid"))
                })?;
                if !re.is_match(text) {
                    return Err(ExecError::Failed(format!(
                        "error: '{name}' does not match the required pattern"
                    )));
                }
            }
            if let Some(values) = &param.enum_values {
                if !values.iter().any(|v| v == text) {
                    return Err(ExecError::Failed(format!(
                        "error: '{name}' is not an allowed value"
                    )));
                }
            }
        }
        ParamType::Integer => {
            if !value.is_i64() && !value.is_u64() {
                return Err(ExecError::Failed(format!(
                    "error: '{name}' must be an integer"
                )));
            }
        }
        ParamType::Boolean => {
            if !value.is_boolean() {
                return Err(ExecError::Failed(format!(
                    "error: '{name}' must be a boolean"
                )));
            }
        }
    }
    Ok(())
}

/// Fill every param. Model values are taken only for model-sourced params.
/// A model-supplied `userId` is ignored when that param's source is `invoker`.
pub fn bind_params(
    op: &Op,
    args: &Value,
    invoker_id: u64,
    guild_id: u64,
    channel_id: u64,
    config: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, Value>, ExecError> {
    let map = args.as_object();
    let mut bound = BTreeMap::new();
    for (name, param) in &op.params {
        let value = match param.source {
            SourceKind::Model => match map.and_then(|m| m.get(name)) {
                Some(raw) => raw.clone(),
                None if param.default_from == Some(ParamDefaultFrom::Channel) => {
                    Value::String(channel_id.to_string())
                }
                None if param.model_required() => {
                    return Err(ExecError::Failed(format!(
                        "error: missing argument '{name}'"
                    )));
                }
                None => continue,
            },
            SourceKind::Invoker => Value::String(invoker_id.to_string()),
            SourceKind::Guild => Value::String(guild_id.to_string()),
            SourceKind::Config => {
                let key = param.key.as_deref().unwrap_or(name);
                let Some(raw) = config.get(key) else {
                    return Err(ExecError::Failed(format!(
                        "error: config '{key}' is not set"
                    )));
                };
                Value::String(raw.clone())
            }
            SourceKind::Const => param
                .value
                .clone()
                .ok_or_else(|| ExecError::Failed(format!("error: const '{name}' is missing")))?,
        };
        if param.location == ParamIn::Path {
            let text = value.as_str().ok_or_else(|| {
                ExecError::Failed(format!("error: path param '{name}' is not a string"))
            })?;
            check_path_value(name, param, text)?;
        }
        bound.insert(name.clone(), value);
    }
    Ok(bound)
}

fn check_path_value(name: &str, param: &Param, text: &str) -> Result<(), ExecError> {
    if text.is_empty()
        || text.contains(['/', '\\', '?', '#', '%', ' ', '\n', '\r'])
        || text.contains("..")
    {
        return Err(ExecError::Failed(format!(
            "error: path param '{name}' contains a forbidden character"
        )));
    }
    if let Some(pattern) = &param.pattern {
        let re = regex::Regex::new(pattern)
            .map_err(|_| ExecError::Failed(format!("error: '{name}' pattern is invalid")))?;
        if !re.is_match(text) {
            return Err(ExecError::Failed(format!(
                "error: path param '{name}' does not match the required pattern"
            )));
        }
    }
    Ok(())
}

pub fn build_url(
    base_url: &str,
    path: &str,
    params: &BTreeMap<String, Value>,
    param_defs: &BTreeMap<String, Param>,
    allow_http: bool,
) -> Result<reqwest::Url, ExecError> {
    let base = reqwest::Url::parse(base_url)
        .map_err(|_| ExecError::Failed("error: base url is invalid".into()))?;
    if base.scheme() != "https" && !(allow_http && base.scheme() == "http") {
        return Err(ExecError::Failed("error: only https is allowed".into()));
    }
    let host = base
        .host_str()
        .ok_or_else(|| ExecError::Failed("error: base url has no host".into()))?
        .to_string();
    let mut rendered = path.to_string();
    for (name, param) in param_defs {
        if param.location != ParamIn::Path {
            continue;
        }
        let raw = params
            .get(name)
            .and_then(|v| v.as_str())
            .ok_or_else(|| ExecError::Failed(format!("error: missing path param '{name}'")))?;
        let encoded = percent_encode(raw);
        rendered = rendered.replace(&format!("{{{name}}}"), &encoded);
    }
    if rendered.contains('{') || rendered.contains("..") {
        return Err(ExecError::Failed(
            "error: path template was not fully bound".into(),
        ));
    }
    let prefix = base.path().trim_end_matches('/');
    let full_path = format!("{prefix}{rendered}");
    let mut url = base.clone();
    url.set_path(&full_path);
    url.set_query(None);
    url.set_fragment(None);
    {
        let mut pairs = url.query_pairs_mut();
        for (name, param) in param_defs {
            if param.location != ParamIn::Query {
                continue;
            }
            if let Some(value) = params.get(name) {
                pairs.append_pair(name, &scalar(value));
            }
        }
    }
    if url.query().is_none() {
        // query_pairs_mut may leave an empty query. Drop it.
    }
    if url.host_str() != Some(host.as_str()) || (url.scheme() != "https" && url.scheme() != "http")
    {
        return Err(ExecError::Failed(
            "error: request host does not match the manifest".into(),
        ));
    }
    if url.scheme() == "http" && !allow_http {
        return Err(ExecError::Failed("error: only https is allowed".into()));
    }
    Ok(url)
}

fn percent_encode(raw: &str) -> String {
    let mut out = String::new();
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn scalar(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        other => other.to_string(),
    }
}

pub fn body_json(params: &BTreeMap<String, Value>, defs: &BTreeMap<String, Param>) -> Value {
    let mut map = Map::new();
    for (name, param) in defs {
        if param.location == ParamIn::Body {
            if let Some(value) = params.get(name) {
                map.insert(name.clone(), value.clone());
            }
        }
    }
    Value::Object(map)
}

pub fn summarize(manifest: &Manifest, op_name: &str, params: &BTreeMap<String, Value>) -> String {
    let Some(op) = manifest.op(op_name) else {
        return format!(
            "Confirm {} {}?",
            manifest.display_name,
            op_name.replace('_', " ")
        );
    };
    if let Some(template) = op.preview.as_deref() {
        let rendered = render_preview(template, params);
        if !rendered.is_empty() {
            return rendered;
        }
    }
    fallback_preview(&manifest.display_name, op_name, params, &op.params)
}

pub fn receipt_for(summary: &str) -> String {
    applied_receipt(summary)
}

pub async fn read_body_capped(resp: reqwest::Response, cap: usize) -> Result<Vec<u8>, ExecError> {
    let mut buf = Vec::new();
    let mut resp = resp;
    while let Some(chunk) = resp.chunk().await.map_err(map_body_error)? {
        if buf.len() + chunk.len() > cap {
            return Err(ExecError::Failed(format!(
                "error: too_large: response exceeded {cap} bytes and was cut"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

fn map_body_error(err: reqwest::Error) -> ExecError {
    if err.is_timeout() {
        ExecError::Failed("error: timeout: the request timed out".into())
    } else {
        ExecError::Failed("error: request: reading the response failed".into())
    }
}

fn map_send_error(err: reqwest::Error) -> ExecError {
    // Never format `err`: reqwest Display includes the URL, which may carry
    // query-string secrets, and request debug can include auth headers.
    if err.is_timeout() {
        ExecError::Failed("error: timeout: the request timed out".into())
    } else if err.is_connect() {
        ExecError::Failed("error: connect: could not connect".into())
    } else {
        ExecError::Failed("error: request: the request failed".into())
    }
}

fn is_unavailable_failure(err: &ExecError) -> bool {
    match err {
        ExecError::Failed(msg) => {
            msg.contains("error: timeout:") || msg.contains("error: connect:")
        }
        ExecError::Denied(_) => false,
    }
}

fn effective_timeout(tool: Duration, remaining: Option<Duration>) -> Result<Duration, ExecError> {
    let timeout = match remaining {
        Some(left) => tool.min(left),
        None => tool,
    };
    if timeout.is_zero() {
        Err(ExecError::Failed(
            "error: timeout: the turn time budget is exhausted".into(),
        ))
    } else {
        Ok(timeout)
    }
}

fn labeled_for_model(manifest: &Manifest, op_name: &str, op: &Op, projected: &Value) -> String {
    let labeled = label_untrusted(&manifest.tool_name(op_name), projected);
    truncate_utf8_bytes(&labeled, manifest.output_cap_for(op))
}

impl Executor {
    pub async fn execute_read(
        &self,
        manifest: &Manifest,
        op_name: &str,
        prepared: &Prepared,
        cx: &ToolContext,
        secret: Option<&str>,
    ) -> Result<String, ExecError> {
        let op = manifest
            .op(op_name)
            .ok_or_else(|| ExecError::Failed("unknown op".into()))?;
        let value = self
            .request(
                manifest,
                op,
                &prepared.params,
                secret,
                cx,
                &prepared.base_url,
            )
            .await?;
        self.finish_read(manifest, op_name, op, prepared, cx, value)
            .await
    }

    async fn finish_read(
        &self,
        manifest: &Manifest,
        op_name: &str,
        op: &Op,
        prepared: &Prepared,
        cx: &ToolContext,
        value: Value,
    ) -> Result<String, ExecError> {
        let env = GuardEnv {
            response: &value,
            params: &prepared.params,
            config: &prepared.config,
            guild_id: cx.guild_id.map(|g| g.get()).unwrap_or(0),
            invoker_id: cx.invoker_id.get(),
            channels: cx.channels.as_ref(),
        };
        // Guards on a read see the response. A denial returns no projected body.
        check_guards(&op.guards, &env)
            .await
            .map_err(ExecError::Denied)?;
        let projected = project(&value, &op.response.include);
        Ok(labeled_for_model(manifest, op_name, op, &projected))
    }

    /// Run preflight and guards. Returns the pending action. Does not write.
    pub async fn prepare_write(
        &self,
        manifest: &Manifest,
        op_name: &str,
        prepared: &Prepared,
        cx: &ToolContext,
        secret: Option<&str>,
    ) -> Result<PendingAction, ExecError> {
        let op = manifest
            .op(op_name)
            .ok_or_else(|| ExecError::Failed("unknown op".into()))?;
        if !op.access.needs_confirm() {
            return Err(ExecError::Failed(
                "error: write op is missing confirm".into(),
            ));
        }
        self.run_preflight(manifest, op, prepared, cx, secret)
            .await?;
        Ok(PendingAction::Integration(IntegrationPending {
            integration_id: manifest.id.clone(),
            op_name: op_name.to_string(),
            guild_id: cx.guild_id.map(|g| g.get()).unwrap_or(0),
            invoker_id: cx.invoker_id.get(),
            summary: prepared.summary.clone(),
            params: prepared.params.clone(),
        }))
    }

    /// Apply an AutoWrite immediately after preflight. Confirm is not used.
    pub async fn execute_auto_write(
        &self,
        manifest: &Manifest,
        op_name: &str,
        prepared: &Prepared,
        cx: &ToolContext,
        secret: Option<&str>,
    ) -> Result<String, ExecError> {
        let op = manifest
            .op(op_name)
            .ok_or_else(|| ExecError::Failed("unknown op".into()))?;
        if op.access != Access::AutoWrite {
            return Err(ExecError::Denied(
                "denied: that action is not an immediate write".into(),
            ));
        }
        if !permissions_allow(op, cx) {
            return Err(ExecError::Denied(
                "denied: you do not have permission for that".into(),
            ));
        }
        self.run_preflight(manifest, op, prepared, cx, secret)
            .await?;
        let value = self
            .request(
                manifest,
                op,
                &prepared.params,
                secret,
                cx,
                &prepared.base_url,
            )
            .await?;
        let projected = project(&value, &op.response.include);
        Ok(labeled_for_model(manifest, op_name, op, &projected))
    }

    async fn run_preflight(
        &self,
        manifest: &Manifest,
        op: &Op,
        prepared: &Prepared,
        cx: &ToolContext,
        secret: Option<&str>,
    ) -> Result<(), ExecError> {
        let pre_value = if let Some(pre_name) = &op.preflight {
            let pre = manifest
                .op(pre_name)
                .ok_or_else(|| ExecError::Failed("error: preflight op is missing".into()))?;
            self.request(
                manifest,
                pre,
                &prepared.params,
                secret,
                cx,
                &prepared.base_url,
            )
            .await?
        } else {
            Value::Object(Map::new())
        };
        let env = GuardEnv {
            response: &pre_value,
            params: &prepared.params,
            config: &prepared.config,
            guild_id: cx.guild_id.map(|g| g.get()).unwrap_or(0),
            invoker_id: cx.invoker_id.get(),
            channels: cx.channels.as_ref(),
        };
        check_guards(&op.guards, &env)
            .await
            .map_err(ExecError::Denied)
    }

    /// Recheck permissions and preflight guards, then perform the write.
    /// [`crate::discord_admin::VerifiedConfirm`] proves the clicker and guild
    /// matched the pending plan. `userId` in the stored params must still be
    /// the invoker.
    pub async fn execute_confirmed_with_config(
        &self,
        manifest: &Manifest,
        action: &IntegrationPending,
        cx: &ToolContext,
        secret: Option<&str>,
        overrides: &BTreeMap<String, String>,
        verified: crate::discord_admin::VerifiedConfirm,
    ) -> Result<String, ExecError> {
        let op = manifest
            .op(&action.op_name)
            .ok_or_else(|| ExecError::Failed("unknown op".into()))?;
        if !op.access.needs_confirm() {
            return Err(ExecError::Denied(
                "denied: that action is not waiting for Confirm".into(),
            ));
        }
        if verified.invoker_id() != action.invoker_id || verified.guild_id() != action.guild_id {
            return Err(ExecError::Denied(
                "denied: only the person who asked can confirm this".into(),
            ));
        }
        if action.invoker_id != cx.invoker_id.get() {
            return Err(ExecError::Denied(
                "denied: only the person who asked can confirm this".into(),
            ));
        }
        if action.guild_id != cx.guild_id.map(|g| g.get()).unwrap_or(0) {
            return Err(ExecError::Denied(
                "denied: that confirmation belongs to a different server".into(),
            ));
        }
        if let Some(user_id) = action.params.get("userId").and_then(|v| v.as_str()) {
            if user_id != cx.invoker_id.get().to_string() {
                return Err(ExecError::Denied(
                    "denied: the signup target is not the invoker".into(),
                ));
            }
        }
        if !permissions_allow(op, cx) {
            return Err(ExecError::Denied(
                "denied: permissions changed, so this was not applied".into(),
            ));
        }
        let config = resolve_config(manifest, action.guild_id, overrides);
        let base_url = effective_base_url(manifest, &config)?;
        let pre_value = if let Some(pre_name) = &op.preflight {
            let pre = manifest
                .op(pre_name)
                .ok_or_else(|| ExecError::Failed("error: preflight op is missing".into()))?;
            self.request(manifest, pre, &action.params, secret, cx, &base_url)
                .await?
        } else {
            Value::Object(Map::new())
        };
        let env = GuardEnv {
            response: &pre_value,
            params: &action.params,
            config: &config,
            guild_id: action.guild_id,
            invoker_id: cx.invoker_id.get(),
            channels: cx.channels.as_ref(),
        };
        check_guards(&op.guards, &env)
            .await
            .map_err(ExecError::Denied)?;
        let value = self
            .request(manifest, op, &action.params, secret, cx, &base_url)
            .await?;
        let projected = project(&value, &op.response.include);
        Ok(labeled_for_model(manifest, &action.op_name, op, &projected))
    }

    async fn request(
        &self,
        manifest: &Manifest,
        op: &Op,
        params: &BTreeMap<String, Value>,
        secret: Option<&str>,
        cx: &ToolContext,
        base_url: &str,
    ) -> Result<Value, ExecError> {
        if cx.turn.is_unavailable(&manifest.id) {
            return Err(ExecError::Failed(format!(
                "error: unavailable: {} failed earlier this turn",
                manifest.display_name
            )));
        }
        let timeout = effective_timeout(manifest.timeout_for(op), cx.turn.remaining())?;
        let allow_http = self.http_allowed(manifest);
        let url = build_url(base_url, &op.path, params, &op.params, allow_http)?;
        let pinned = self.pinned_client(manifest, base_url, &url).await?;
        let use_auth = op.auth.unwrap_or(manifest.auth.kind != AuthKind::None);
        let client = pinned.as_ref().unwrap_or_else(|| self.client_for(&url));
        let mut req = client.request(method(op.method), url).timeout(timeout);
        if matches!(op.method, Method::Post | Method::Put | Method::Patch) {
            req = req.json(&body_json(params, &op.params));
        }
        if use_auth {
            let secret = secret.ok_or_else(|| {
                ExecError::Failed("error: this integration has no API key saved".into())
            })?;
            match manifest.auth.kind {
                AuthKind::Header => {
                    let header = manifest.auth.header.as_deref().unwrap_or("Authorization");
                    req = req.header(header, secret);
                }
                AuthKind::Bearer => {
                    req = req.bearer_auth(secret);
                }
                AuthKind::None => {}
            }
        }
        // Writes are never retried. A timeout or connect failure marks the
        // integration unavailable for the rest of this turn.
        let resp = match req.send().await {
            Ok(resp) => resp,
            Err(err) => {
                let mapped = map_send_error(err);
                if is_unavailable_failure(&mapped) {
                    cx.turn.mark_unavailable(&manifest.id);
                }
                return Err(mapped);
            }
        };
        let status = resp.status();
        if status.is_redirection() {
            return Err(ExecError::Failed(format!(
                "error: http: upstream returned HTTP {status} and the redirect was not followed"
            )));
        }
        let cap = manifest.response_cap_for(op);
        let bytes = match read_body_capped(resp, cap).await {
            Ok(bytes) => bytes,
            Err(err) => {
                if is_unavailable_failure(&err) {
                    cx.turn.mark_unavailable(&manifest.id);
                }
                return Err(err);
            }
        };
        if !status.is_success() {
            return Err(ExecError::Failed(format!(
                "error: http: upstream returned HTTP {status}"
            )));
        }
        serde_json::from_slice(&bytes)
            .map_err(|_| ExecError::Failed("error: request: upstream did not return JSON".into()))
    }
}

fn method(method: Method) -> reqwest::Method {
    match method {
        Method::Get => reqwest::Method::GET,
        Method::Post => reqwest::Method::POST,
        Method::Put => reqwest::Method::PUT,
        Method::Patch => reqwest::Method::PATCH,
        Method::Delete => reqwest::Method::DELETE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::perms::MapChannelView;
    use crate::tools::ToolContext;
    use serenity::all::{ChannelId, GuildId, Permissions, UserId};
    use std::sync::Arc;

    fn manifest() -> Manifest {
        super::super::validate::load_builtin_id("raidhelper")
    }

    fn cx(perms: Permissions) -> ToolContext {
        ToolContext {
            http: crate::fetch::test_client(),
            guild_id: Some(GuildId::new(42)),
            channel_id: ChannelId::new(1),
            perm_channel_id: ChannelId::new(1),
            invoker_id: UserId::new(7),
            invoker_perms: perms,
            bot_perms: perms,
            invoker_roles: Vec::new(),
            bot_id: UserId::new(99),
            bot_roles: Vec::new(),
            timed_out: false,
            private_thread: false,
            channels: Arc::new(MapChannelView {
                rows: vec![(42, 55, true, true)],
                ..Default::default()
            }),
            turn: crate::tools::TurnLimits::new(),
        }
    }

    #[test]
    fn model_cannot_override_the_invoker_and_only_model_params_are_accepted() {
        let manifest = manifest();
        let op = manifest.op("add_signup").unwrap();
        let args = serde_json::json!({
            "event_id": "123456",
            "className": "Healer",
            "userId": "999999"
        });
        let config = resolve_config(&manifest, 42, &BTreeMap::new());
        let bound = bind_params(op, &args, 7, 42, 1, &config).unwrap();
        assert_eq!(bound.get("userId").unwrap(), "7");
        assert_eq!(bound.get("event_id").unwrap(), "123456");
        let sneaky = serde_json::json!({
            "event_id": "123456",
            "className": "Healer",
            "guild_id": "1"
        });
        let err = validate_model_args(op, &sneaky).unwrap_err();
        let text = err.into_tool_text();
        assert!(text.contains("unexpected"));
    }

    #[test]
    fn create_event_binds_guild_and_invoker_and_hides_snowflakes_from_preview() {
        let manifest = manifest();
        let op = manifest.op("create_event").unwrap();
        let args = serde_json::json!({
            "channel_id": "55000",
            "title": "Hyjal",
            "date": "02-01-2027",
            "time": "20:00",
            "leaderId": "999999",
            "guild_id": "1"
        });
        let err = validate_model_args(op, &args).unwrap_err();
        assert!(err.into_tool_text().contains("unexpected"));

        let args = serde_json::json!({
            "channel_id": "55000",
            "title": "Hyjal",
            "date": "02-01-2027",
            "time": "20:00"
        });
        validate_model_args(op, &args).unwrap();
        let guild = 123456789012345678u64;
        let config = resolve_config(&manifest, guild, &BTreeMap::new());
        let bound = bind_params(op, &args, 7, guild, 1, &config).unwrap();
        assert_eq!(
            bound.get("guild_id").unwrap(),
            &Value::String(guild.to_string())
        );
        assert_eq!(bound.get("leaderId").unwrap(), "7");
        assert_eq!(bound.get("channel_id").unwrap(), "55000");
        let url = build_url(&manifest.base_url, &op.path, &bound, &op.params, false).unwrap();
        assert!(
            url.path()
                .ends_with(&format!("/servers/{guild}/channels/55000/event")),
            "{}",
            url.path()
        );

        let preview = summarize(&manifest, "create_event", &bound);
        assert_eq!(
            preview,
            "Create Raid-Helper event Hyjal on 02-01-2027 at 20:00?"
        );
        assert!(!preview.contains("55000"), "{preview}");
        assert!(!preview.contains(&guild.to_string()), "{preview}");
        assert!(!preview.contains("leaderId"), "{preview}");
        assert!(!preview.contains("channel_id"), "{preview}");

        let bad = serde_json::json!({
            "channel_id": "not-a-channel",
            "title": "Hyjal",
            "date": "02-01-2027",
            "time": "20:00"
        });
        let err = validate_model_args(op, &bad).unwrap_err();
        let text = err.into_tool_text();
        assert!(text.contains("pattern"), "{text}");

        let missing = serde_json::json!({
            "channel_id": "55000",
            "date": "02-01-2027",
            "time": "20:00"
        });
        let err = validate_model_args(op, &missing).unwrap_err();
        assert!(err.into_tool_text().contains("title"));

        let omitted = serde_json::json!({
            "title": "Hyjal",
            "date": "02-01-2027",
            "time": "20:00"
        });
        validate_model_args(op, &omitted).unwrap();
        let bound = bind_params(op, &omitted, 7, guild, 55000, &config).unwrap();
        assert_eq!(bound.get("channel_id").unwrap(), "55000");
        let url = build_url(&manifest.base_url, &op.path, &bound, &op.params, false).unwrap();
        assert!(
            url.path()
                .ends_with(&format!("/servers/{guild}/channels/55000/event")),
            "{}",
            url.path()
        );
    }

    #[test]
    fn guild_param_comes_from_context_and_path_rejects_traversal() {
        let manifest = manifest();
        let op = manifest.op("list_events").unwrap();
        let guild = 123456789012345678u64;
        let config = resolve_config(&manifest, guild, &BTreeMap::new());
        let bound = bind_params(op, &Value::Null, 7, guild, 1, &config).unwrap();
        assert_eq!(
            bound.get("guild_id").unwrap(),
            &Value::String(guild.to_string())
        );
        let url = build_url(&manifest.base_url, &op.path, &bound, &op.params, false).unwrap();
        assert_eq!(url.host_str(), Some("raid-helper.xyz"));
        assert!(url.path().ends_with(&format!("/servers/{guild}/events")));
        assert_eq!(url.scheme(), "https");

        let mut bad = bound.clone();
        bad.insert("guild_id".into(), Value::String("../admin".into()));
        let err = build_url(&manifest.base_url, &op.path, &bad, &op.params, false).unwrap_err();
        let text = err.into_tool_text();
        assert!(text.contains("bound"), "{text}");
    }

    #[tokio::test]
    async fn get_event_denies_a_foreign_server_and_does_not_follow_redirects() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits2 = hits.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                hits2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut buf = vec![0u8; 2048];
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let _ = socket.read(&mut buf).await;
                let req = String::from_utf8_lossy(&buf);
                let body = if req.contains("/events/123456") {
                    br#"{"serverId":"999","title":"other server","channelId":"55","id":"123456"}"#
                        .to_vec()
                } else if req.contains("/redirect") {
                    let msg = b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1/secret\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = socket.write_all(msg).await;
                    continue;
                } else {
                    br#"{"postedEvents":[]}"#.to_vec()
                };
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(&body).await;
            }
        });

        let mut manifest = manifest();
        manifest.base_url = format!("http://{addr}");
        let exec = Executor::for_tests();
        let context = cx(Permissions::VIEW_CHANNEL | Permissions::SEND_MESSAGES);
        let op = manifest.op("get_event").unwrap();
        let args = serde_json::json!({"event_id": "123456"});
        let config = resolve_config(&manifest, 42, &BTreeMap::new());
        let params = bind_params(op, &args, 7, 42, 1, &config).unwrap();
        let prepared = Prepared {
            summary: String::new(),
            params,
            config,
            base_url: manifest.base_url.clone(),
        };
        let err = exec
            .execute_read(&manifest, "get_event", &prepared, &context, None)
            .await
            .unwrap_err();
        let text = err.into_tool_text();
        assert!(text.contains("denied"), "{text}");
        assert!(!text.contains("other server"), "{text}");

        // Redirect: one connection, not followed.
        let before = hits.load(std::sync::atomic::Ordering::SeqCst);
        let url = format!("http://{addr}/redirect");
        let resp = exec.client().get(&url).send().await.unwrap();
        assert_eq!(resp.status(), 302);
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), before + 1);
    }

    #[tokio::test]
    async fn oversized_response_is_cut() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut buf = vec![0u8; 1024];
            let _ = socket.read(&mut buf).await;
            let body = vec![b'a'; 8_000];
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = socket.write_all(header.as_bytes()).await;
            let _ = socket.write_all(&body).await;
        });
        let client = integration_client(false).unwrap();
        let resp = client.get(format!("http://{addr}/")).send().await.unwrap();
        let err = read_body_capped(resp, 1000).await.unwrap_err();
        assert!(err.into_tool_text().contains("cut"));
    }

    fn tier_manifest() -> Manifest {
        super::super::validate::load_toml(
            r#"
id = "demo"
display_name = "Demo"
base_url = "https://example.com/api"
response_max_bytes = 1024
[auth]
kind = "none"
[ops.status]
method = "GET"
path = "/status"
access = "read"
requires = ["VIEW_CHANNEL"]
[ops.status.response]
include = ["/ok"]
[ops.note]
method = "POST"
path = "/note"
access = "auto_write"
requires = ["VIEW_CHANNEL", "SEND_MESSAGES"]
[ops.note.params.body]
in = "body"
type = "string"
source = "model"
max_length = 40
[ops.note.response]
include = ["/ok"]
[ops.wipe]
method = "POST"
path = "/wipe"
access = "confirm_write"
requires = ["MANAGE_GUILD"]
preview = "Wipe {body}?"
[ops.wipe.params.body]
in = "body"
type = "string"
source = "model"
max_length = 40
[ops.wipe.response]
include = ["/ok"]
"#,
        )
        .unwrap()
    }

    async fn serve_ok() -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits2 = hits.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                hits2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = vec![0u8; 2048];
                let _ = socket.read(&mut buf).await;
                let body = br#"{"ok":true}"#;
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(body).await;
            }
        });
        (format!("http://{addr}"), hits)
    }

    fn prepared_for(manifest: &Manifest, op_name: &str, args: &Value) -> Prepared {
        let op = manifest.op(op_name).unwrap();
        let config = resolve_config(manifest, 42, &BTreeMap::new());
        let params = bind_params(op, args, 7, 42, 1, &config).unwrap();
        Prepared {
            summary: summarize(manifest, op_name, &params),
            params,
            config,
            base_url: manifest.base_url.clone(),
        }
    }

    #[test]
    fn preview_template_and_fallback_are_human_readable() {
        let manifest = tier_manifest();
        let mut params = BTreeMap::new();
        params.insert("body".into(), Value::String("scratch @everyone".into()));
        let preview = summarize(&manifest, "wipe", &params);
        assert!(preview.contains("Wipe scratch"), "{preview}");
        assert!(!preview.contains("@everyone"), "{preview}");
        assert!(preview.contains("@\u{200b}everyone"), "{preview}");
        assert!(!preview.contains("userId"), "{preview}");

        let fallback = summarize(&manifest, "note", &params);
        assert!(fallback.starts_with("Confirm Demo note"), "{fallback}");
        assert!(fallback.contains("body scratch"), "{fallback}");
        assert_eq!(receipt_for("Wipe scratch?"), "Applied: Wipe scratch.");
    }

    #[tokio::test]
    async fn auto_write_posts_immediately_and_confirm_write_does_not() {
        let (base, hits) = serve_ok().await;
        let mut manifest = tier_manifest();
        manifest.base_url = base;
        let exec = Executor::for_tests();
        let context = cx(Permissions::all());
        let args = serde_json::json!({"body": "hello"});

        let note = prepared_for(&manifest, "note", &args);
        let text = exec
            .execute_auto_write(&manifest, "note", &note, &context, None)
            .await
            .unwrap();
        assert!(text.contains("untrusted"), "{text}");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);

        let wipe = prepared_for(&manifest, "wipe", &args);
        let pending = exec
            .prepare_write(&manifest, "wipe", &wipe, &context, None)
            .await
            .unwrap();
        match pending {
            PendingAction::Integration(action) => {
                assert!(action.summary.contains("Wipe hello"), "{}", action.summary);
            }
            other => panic!("expected integration pending, got {other:?}"),
        }
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn confirmed_write_rechecks_authorization_before_post() {
        let (base, hits) = serve_ok().await;
        let mut manifest = tier_manifest();
        manifest.base_url = base;
        let exec = Executor::for_tests();
        let args = serde_json::json!({"body": "hello"});
        let wipe = prepared_for(&manifest, "wipe", &args);
        let pending = match exec
            .prepare_write(&manifest, "wipe", &wipe, &cx(Permissions::all()), None)
            .await
            .unwrap()
        {
            PendingAction::Integration(action) => action,
            other => panic!("expected integration pending, got {other:?}"),
        };

        let proof = crate::discord_admin::VerifiedConfirm::verify_ids(7, 42, 7, 42).unwrap();
        let denied = exec
            .execute_confirmed_with_config(
                &manifest,
                &pending,
                &cx(Permissions::VIEW_CHANNEL),
                None,
                &BTreeMap::new(),
                proof,
            )
            .await
            .unwrap_err();
        assert!(denied.into_tool_text().contains("permissions changed"));
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);

        let wrong = crate::discord_admin::VerifiedConfirm::verify_ids(8, 42, 8, 42).unwrap();
        let mismatch = exec
            .execute_confirmed_with_config(
                &manifest,
                &pending,
                &cx(Permissions::all()),
                None,
                &BTreeMap::new(),
                wrong,
            )
            .await
            .unwrap_err();
        assert!(mismatch.into_tool_text().contains("person who asked"));
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);

        let ok = exec
            .execute_confirmed_with_config(
                &manifest,
                &pending,
                &cx(Permissions::all()),
                None,
                &BTreeMap::new(),
                proof,
            )
            .await
            .unwrap();
        assert!(ok.contains("untrusted"), "{ok}");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn cancel_consumes_token_without_a_write() {
        let book = crate::integrations::confirm::TokenBook::new();
        let now = std::time::Instant::now();
        let record = crate::integrations::PendingRecord {
            invoker_id: 7,
            action: PendingAction::Integration(IntegrationPending {
                integration_id: "demo".into(),
                op_name: "wipe".into(),
                guild_id: 42,
                invoker_id: 7,
                summary: "Wipe hello?".into(),
                params: BTreeMap::new(),
            }),
        };
        book.insert("tok", record, std::time::Duration::from_secs(300), now);
        match book.take_if_invoker("tok", 7, now) {
            crate::integrations::confirm::TakeResult::Taken(_) => {}
            other => panic!("cancel should take, got {other:?}"),
        }
        assert_eq!(
            book.take_if_invoker("tok", 7, now),
            crate::integrations::confirm::TakeResult::Missing
        );
    }

    fn limits_manifest(extra: &str) -> Manifest {
        super::super::validate::load_toml(&format!(
            r#"
id = "demo"
display_name = "Demo"
base_url = "https://example.com/api"
response_max_bytes = 1024
timeout_secs = 1
output_max_bytes = 180
[auth]
kind = "header"
header = "Authorization"
secret = "api_key"
[secrets.api_key]
description = "test key"
[ops.status]
method = "GET"
path = "/status"
access = "read"
requires = ["VIEW_CHANNEL"]
{extra}
[ops.status.params.token]
in = "query"
type = "string"
source = "const"
value = "query-secret-value"
[ops.status.response]
include = ["/ok", "/title"]
[ops.write]
method = "POST"
path = "/write"
access = "auto_write"
requires = ["VIEW_CHANNEL", "SEND_MESSAGES"]
[ops.write.response]
include = ["/ok"]
"#
        ))
        .unwrap()
    }

    async fn serve_script(
        handler: impl Fn(&str) -> (u16, Vec<u8>, Duration) + Send + Sync + 'static,
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits2 = hits.clone();
        let handler = Arc::new(handler);
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                hits2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let handler = handler.clone();
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buf = vec![0u8; 4096];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let (status, body, delay) = handler(&req);
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    let reason = if status == 200 { "OK" } else { "ERR" };
                    let header = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(header.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                });
            }
        });
        (format!("http://{addr}"), hits)
    }

    async fn read_status(manifest: &Manifest, secret: Option<&str>) -> Result<String, String> {
        let exec = Executor::for_tests();
        let context = cx(Permissions::VIEW_CHANNEL | Permissions::SEND_MESSAGES);
        let prepared = prepared_for(manifest, "status", &Value::Null);
        exec.execute_read(manifest, "status", &prepared, &context, secret)
            .await
            .map_err(|err| err.into_tool_text())
    }

    #[tokio::test]
    async fn hung_upstream_times_out_promptly() {
        let (base, _) = serve_script(|_| {
            (
                200,
                br#"{"ok":true,"title":"late"}"#.to_vec(),
                Duration::from_secs(6),
            )
        })
        .await;
        let mut manifest = limits_manifest("");
        manifest.base_url = base;
        let started = std::time::Instant::now();
        let err = read_status(&manifest, Some("header-secret-value"))
            .await
            .unwrap_err();
        assert!(err.contains("timeout"), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "timeout took {:?}",
            started.elapsed()
        );
        assert!(!err.contains("header-secret-value"), "{err}");
        assert!(!err.contains("query-secret-value"), "{err}");
        assert!(!err.to_ascii_lowercase().contains("authorization"), "{err}");
    }

    #[tokio::test]
    async fn remaining_turn_budget_caps_the_tool_timeout() {
        let (base, _) = serve_script(|_| {
            (
                200,
                br#"{"ok":true,"title":"late"}"#.to_vec(),
                Duration::from_secs(6),
            )
        })
        .await;
        let mut manifest = limits_manifest("timeout_secs = 10");
        manifest.base_url = base;
        let exec = Executor::for_tests();
        let context = cx(Permissions::VIEW_CHANNEL | Permissions::SEND_MESSAGES);
        context.begin_round(Duration::from_secs(1));
        let prepared = prepared_for(&manifest, "status", &Value::Null);
        let started = std::time::Instant::now();
        let err = exec
            .execute_read(
                &manifest,
                "status",
                &prepared,
                &context,
                Some("header-secret-value"),
            )
            .await
            .unwrap_err()
            .into_tool_text();
        assert!(err.contains("timeout"), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "budget cap took {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn refused_connection_is_categorized_and_secret_safe() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let mut manifest = limits_manifest("");
        manifest.base_url = format!("http://{addr}");
        let err = read_status(&manifest, Some("header-secret-value"))
            .await
            .unwrap_err();
        assert!(
            err.contains("connect") || err.contains("timeout") || err.contains("request"),
            "{err}"
        );
        assert!(!err.contains("header-secret-value"), "{err}");
        assert!(!err.contains("query-secret-value"), "{err}");
        assert!(!err.contains(&addr.to_string()), "{err}");
    }

    #[tokio::test]
    async fn http_4xx_and_5xx_are_categorized_without_secrets() {
        let (base, _) = serve_script(|req| {
            if req.contains("/status") {
                (503, br#"{"error":"nope"}"#.to_vec(), Duration::ZERO)
            } else {
                (404, br#"{"error":"missing"}"#.to_vec(), Duration::ZERO)
            }
        })
        .await;
        let mut manifest = limits_manifest("");
        manifest.base_url = base;
        let err = read_status(&manifest, Some("header-secret-value"))
            .await
            .unwrap_err();
        assert!(err.contains("http"), "{err}");
        assert!(err.contains("503"), "{err}");
        assert!(!err.contains("header-secret-value"), "{err}");
        assert!(!err.contains("query-secret-value"), "{err}");
        assert!(!err.contains("nope"), "{err}");
    }

    #[tokio::test]
    async fn oversized_stream_is_capped_and_long_text_is_utf8_truncated() {
        let long_title = format!("{}🙂{}", "é".repeat(80), "x".repeat(80));
        let body = serde_json::json!({"ok": true, "title": long_title}).to_string();
        let (base, _) = serve_script({
            let body = body.clone().into_bytes();
            move |_| (200, body.clone(), Duration::ZERO)
        })
        .await;
        let mut manifest = limits_manifest("");
        manifest.base_url = base.clone();
        manifest.response_max_bytes = 40;
        let err = read_status(&manifest, Some("header-secret-value"))
            .await
            .unwrap_err();
        assert!(err.contains("too_large") || err.contains("cut"), "{err}");

        let mut manifest = limits_manifest("");
        manifest.base_url = base;
        manifest.response_max_bytes = 8_192;
        manifest.output_max_bytes = 120;
        let text = read_status(&manifest, Some("header-secret-value"))
            .await
            .unwrap();
        assert!(std::str::from_utf8(text.as_bytes()).is_ok());
        assert!(text.contains("[truncated]"), "{text}");
        assert!(text.len() <= 120, "{}", text.len());
        assert!(!text.contains("header-secret-value"), "{text}");
    }

    #[tokio::test]
    async fn timeout_fails_fast_on_the_next_call_in_the_same_turn() {
        let (base, hits) = serve_script(|_| {
            (
                200,
                br#"{"ok":true,"title":"late"}"#.to_vec(),
                Duration::from_secs(6),
            )
        })
        .await;
        let mut manifest = limits_manifest("");
        manifest.base_url = base;
        let exec = Executor::for_tests();
        let context = cx(Permissions::VIEW_CHANNEL | Permissions::SEND_MESSAGES);
        let prepared = prepared_for(&manifest, "status", &Value::Null);
        let first = exec
            .execute_read(
                &manifest,
                "status",
                &prepared,
                &context,
                Some("header-secret-value"),
            )
            .await
            .unwrap_err()
            .into_tool_text();
        assert!(first.contains("timeout"), "{first}");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);

        let started = std::time::Instant::now();
        let second = exec
            .execute_read(
                &manifest,
                "status",
                &prepared,
                &context,
                Some("header-secret-value"),
            )
            .await
            .unwrap_err()
            .into_tool_text();
        assert!(second.contains("unavailable"), "{second}");
        assert!(
            started.elapsed() < Duration::from_millis(300),
            "fast fail took {:?}",
            started.elapsed()
        );
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn write_timeout_is_not_retried() {
        let (base, hits) =
            serve_script(|_| (200, br#"{"ok":true}"#.to_vec(), Duration::from_secs(6))).await;
        let mut manifest = limits_manifest("");
        manifest.base_url = base;
        let exec = Executor::for_tests();
        let context = cx(Permissions::all());
        let prepared = prepared_for(&manifest, "write", &Value::Null);
        let err = exec
            .execute_auto_write(
                &manifest,
                "write",
                &prepared,
                &context,
                Some("header-secret-value"),
            )
            .await
            .unwrap_err()
            .into_tool_text();
        assert!(err.contains("timeout"), "{err}");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(!err.contains("header-secret-value"), "{err}");
    }

    #[tokio::test]
    async fn onboarded_requests_recheck_ssrf_and_pin_resolved_addresses() {
        let (base, hits) = serve_script(|_| {
            (
                200,
                br#"{"ok":true,"title":"lan"}"#.to_vec(),
                Duration::ZERO,
            )
        })
        .await;
        let mut manifest = limits_manifest("");
        manifest.id = "lanbridge".into();
        manifest.base_url = base.clone();
        manifest.allow_http = true;
        let catalog = crate::integrations::catalog::Catalog {
            loaded: vec![crate::integrations::catalog::LoadedManifest {
                file: "lanbridge.toml".into(),
                manifest: manifest.clone(),
                origin: crate::integrations::catalog::ManifestOrigin::Onboarded,
            }],
            failed: Vec::new(),
        };
        let denied = crate::integrations::LiveRegistry::from_catalog(
            catalog.clone(),
            std::path::PathBuf::from("unused-onboarded"),
            crate::integrations::Allowlist::default(),
        );
        let exec = Executor::for_tests();
        exec.bind_registry(denied);
        let context = cx(Permissions::VIEW_CHANNEL | Permissions::SEND_MESSAGES);
        let prepared = prepared_for(&manifest, "status", &Value::Null);
        let err = exec
            .execute_read(
                &manifest,
                "status",
                &prepared,
                &context,
                Some("header-secret-value"),
            )
            .await
            .unwrap_err()
            .into_tool_text();
        assert!(err.contains("not allowed"), "{err}");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(!err.contains("header-secret-value"), "{err}");

        let allowed = crate::integrations::LiveRegistry::from_catalog(
            catalog,
            std::path::PathBuf::from("unused-onboarded"),
            crate::integrations::Allowlist::parse(Some("127.0.0.1")),
        );
        let mut exec = Executor::for_tests();
        exec.set_allowlist(crate::integrations::Allowlist::parse(Some("127.0.0.1")));
        exec.bind_registry(allowed);
        let text = exec
            .execute_read(
                &manifest,
                "status",
                &prepared_for(&manifest, "status", &Value::Null),
                &context,
                Some("header-secret-value"),
            )
            .await
            .expect("allowlisted loopback");
        assert!(text.contains("lan"), "{text}");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
}

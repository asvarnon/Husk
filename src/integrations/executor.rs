//! The only code that performs outbound integration HTTP.
//!
//! Order for a read: validate model args, check permissions, bind params from
//! the invoker (never from the model for hidden sources), request, guards,
//! allowlist, size cap, label as untrusted.
//!
//! Order for a write: the same through guards on the preflight response, then
//! stop for Confirm. The click runs `execute_confirmed`, which checks
//! permissions and guards again before the write.

use reqwest::redirect::Policy;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::time::Duration;

use super::guards::{check_guards, GuardEnv};
use super::manifest::*;
use super::project::{applied_receipt, fallback_preview, label_untrusted, project, render_preview};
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
        .timeout(Duration::from_secs(20))
        .build()
}

pub struct Executor {
    client: reqwest::Client,
    /// Test-only. Production is https and the fixed manifest host.
    allow_http: bool,
}

impl Executor {
    pub fn new() -> Result<Self, reqwest::Error> {
        Ok(Self {
            client: integration_client(true)?,
            allow_http: false,
        })
    }

    /// Same redirect policy and timeouts, but http is allowed so tests can use a local server.
    #[cfg(test)]
    pub fn for_tests() -> Self {
        Self {
            client: integration_client(false).expect("integration HTTP client"),
            allow_http: true,
        }
    }

    #[cfg(test)]
    pub fn client(&self) -> &reqwest::Client {
        &self.client
    }
}

pub struct Prepared {
    pub summary: String,
    pub params: BTreeMap<String, Value>,
    pub config: BTreeMap<String, String>,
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
    let params = bind_params(op, args, cx.invoker_id.get(), guild_id, &config)?;
    let summary = summarize(manifest, op_name, &params);
    Ok(Prepared {
        summary,
        params,
        config,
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
    config: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, Value>, ExecError> {
    let map = args.as_object();
    let mut bound = BTreeMap::new();
    for (name, param) in &op.params {
        let value = match param.source {
            SourceKind::Model => {
                let Some(raw) = map.and_then(|m| m.get(name)) else {
                    if param.model_required() {
                        return Err(ExecError::Failed(format!(
                            "error: missing argument '{name}'"
                        )));
                    }
                    continue;
                };
                raw.clone()
            }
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
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|_| ExecError::Failed("error: reading the response failed".into()))?
    {
        if buf.len() + chunk.len() > cap {
            return Err(ExecError::Failed(format!(
                "error: response exceeded {cap} bytes and was cut"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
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
        let value = self.request(manifest, op, &prepared.params, secret).await?;
        self.finish_read(manifest, op_name, op, &prepared.config, cx, value)
            .await
    }

    async fn finish_read(
        &self,
        manifest: &Manifest,
        op_name: &str,
        op: &Op,
        config: &BTreeMap<String, String>,
        cx: &ToolContext,
        value: Value,
    ) -> Result<String, ExecError> {
        let env = GuardEnv {
            response: &value,
            params: &BTreeMap::new(),
            config,
            guild_id: cx.guild_id.map(|g| g.get()).unwrap_or(0),
            invoker_id: cx.invoker_id.get(),
            channels: cx.channels.as_ref(),
        };
        // Guards on a read see the response. A denial returns no projected body.
        check_guards(&op.guards, &env)
            .await
            .map_err(ExecError::Denied)?;
        let projected = project(&value, &op.response.include);
        Ok(label_untrusted(&manifest.tool_name(op_name), &projected))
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
        let value = self.request(manifest, op, &prepared.params, secret).await?;
        let projected = project(&value, &op.response.include);
        Ok(label_untrusted(&manifest.tool_name(op_name), &projected))
    }

    async fn run_preflight(
        &self,
        manifest: &Manifest,
        op: &Op,
        prepared: &Prepared,
        cx: &ToolContext,
        secret: Option<&str>,
    ) -> Result<(), ExecError> {
        let Some(pre_name) = &op.preflight else {
            return Ok(());
        };
        let pre = manifest
            .op(pre_name)
            .ok_or_else(|| ExecError::Failed("error: preflight op is missing".into()))?;
        let pre_value = self
            .request(manifest, pre, &prepared.params, secret)
            .await?;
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
        if let Some(pre_name) = &op.preflight {
            let pre = manifest
                .op(pre_name)
                .ok_or_else(|| ExecError::Failed("error: preflight op is missing".into()))?;
            let pre_value = self.request(manifest, pre, &action.params, secret).await?;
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
        }
        let value = self.request(manifest, op, &action.params, secret).await?;
        let projected = project(&value, &op.response.include);
        Ok(label_untrusted(
            &manifest.tool_name(&action.op_name),
            &projected,
        ))
    }

    async fn request(
        &self,
        manifest: &Manifest,
        op: &Op,
        params: &BTreeMap<String, Value>,
        secret: Option<&str>,
    ) -> Result<Value, ExecError> {
        let url = build_url(
            &manifest.base_url,
            &op.path,
            params,
            &op.params,
            self.allow_http,
        )?;
        let use_auth = op.auth.unwrap_or(manifest.auth.kind != AuthKind::None);
        let mut req = self.client.request(method(op.method), url);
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
        let resp = req
            .send()
            .await
            .map_err(|_| ExecError::Failed("error: the request failed".into()))?;
        let status = resp.status();
        if status.is_redirection() {
            return Err(ExecError::Failed(format!(
                "error: upstream returned HTTP {status} and the redirect was not followed"
            )));
        }
        let cap = op.response_max_bytes.unwrap_or(manifest.response_max_bytes);
        let bytes = read_body_capped(resp, cap).await?;
        if !status.is_success() {
            return Err(ExecError::Failed(format!(
                "error: upstream returned HTTP {status}"
            )));
        }
        serde_json::from_slice(&bytes)
            .map_err(|_| ExecError::Failed("error: upstream did not return JSON".into()))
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
        super::super::validate::load_builtin().unwrap().remove(0)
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
            }),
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
        let bound = bind_params(op, &args, 7, 42, &config).unwrap();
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
    fn guild_param_comes_from_context_and_path_rejects_traversal() {
        let manifest = manifest();
        let op = manifest.op("list_events").unwrap();
        let guild = 123456789012345678u64;
        let config = resolve_config(&manifest, guild, &BTreeMap::new());
        let bound = bind_params(op, &Value::Null, 7, guild, &config).unwrap();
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
        let params = bind_params(op, &args, 7, 42, &config).unwrap();
        let prepared = Prepared {
            summary: String::new(),
            params,
            config,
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
        let params = bind_params(op, args, 7, 42, &config).unwrap();
        Prepared {
            summary: summarize(manifest, op_name, &params),
            params,
            config,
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
}

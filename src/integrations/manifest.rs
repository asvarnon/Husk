//! Manifest shapes. Data only: no expressions, no computed values, no scripts.
//! Unknown fields are rejected by serde. Semantic checks live in `validate`.

use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub id: String,
    pub display_name: String,
    /// Short catalog blurb. Optional so extra and onboarded manifests stay valid.
    #[serde(default)]
    pub description: Option<String>,
    pub base_url: String,
    #[serde(default = "default_response_max")]
    pub response_max_bytes: usize,
    /// HTTP timeout for every op unless the op overrides it. Seconds.
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    /// Cap on labeled tool text passed to the model. Bytes, UTF-8 safe.
    #[serde(default = "default_output_max")]
    pub output_max_bytes: usize,
    pub auth: Auth,
    /// When true, `base_url` and a configured override may use `http`.
    /// Default false: production integrations stay HTTPS-only.
    #[serde(default)]
    pub allow_http: bool,
    #[serde(default)]
    pub secrets: BTreeMap<String, SecretDecl>,
    #[serde(default)]
    pub config: BTreeMap<String, ConfigDecl>,
    pub ops: BTreeMap<String, Op>,
    #[serde(default)]
    pub inbound: Option<Inbound>,
}

fn default_response_max() -> usize {
    65_536
}

fn default_timeout_secs() -> u64 {
    DEFAULT_TIMEOUT_SECS
}

fn default_output_max() -> usize {
    DEFAULT_OUTPUT_MAX_BYTES
}

/// Default per-tool HTTP timeout. Short enough that a hung API cannot eat the
/// 120-second LLM round budget.
pub const DEFAULT_TIMEOUT_SECS: u64 = 10;
pub const MIN_TIMEOUT_SECS: u64 = 1;
pub const MAX_TIMEOUT_SECS: u64 = 30;
pub const DEFAULT_OUTPUT_MAX_BYTES: usize = 32_768;
pub const MAX_OUTPUT_MAX_BYTES: usize = 1_048_576;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Auth {
    pub kind: AuthKind,
    #[serde(default)]
    pub header: Option<String>,
    #[serde(default)]
    pub secret: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthKind {
    Header,
    Bearer,
    None,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretDecl {
    #[serde(default)]
    pub description: Option<String>,
    /// Optional `HUSK_*` environment variable used when the guild has not
    /// stored this secret. The value is never logged or shown.
    #[serde(default)]
    pub env: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigDecl {
    #[serde(default)]
    pub default_from: Option<DefaultFrom>,
    /// Optional `HUSK_*` environment variable used when the guild has no override.
    #[serde(default)]
    pub env: Option<String>,
    /// When true, an enabled integration is misconfigured until this key is set.
    #[serde(default)]
    pub required: bool,
    /// Admin-facing note. The executor reads `default_from` and `env`, not this text.
    #[serde(default)]
    #[allow(dead_code)]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DefaultFrom {
    GuildId,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Op {
    pub method: Method,
    pub path: String,
    /// `false` skips the manifest auth (public endpoints). Omitted means use it.
    #[serde(default)]
    pub auth: Option<bool>,
    /// Resolved 3-tier access. `normalize_manifest` fills this after parse.
    /// The default is ConfirmWrite so a skipped normalize cannot auto-write.
    #[serde(skip)]
    pub access: Access,
    /// Raw `access` from TOML, including legacy write names.
    #[serde(default, rename = "access")]
    pub declared_access: Option<DeclaredAccess>,
    /// Omitted applies the fail-closed default for `access`.
    #[serde(default)]
    pub requires: Option<Vec<String>>,
    /// Legacy confirm flag. After normalize, true only for ConfirmWrite.
    #[serde(default)]
    pub confirm: bool,
    /// Human-readable Confirm card text. `{param}` is filled from bound args.
    #[serde(default)]
    pub preview: Option<String>,
    #[serde(default)]
    pub preflight: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub params: BTreeMap<String, Param>,
    #[serde(default)]
    pub guards: Vec<Guard>,
    pub response: ResponseSpec,
    #[serde(default)]
    pub response_max_bytes: Option<usize>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub output_max_bytes: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Method {
    Get,
    Post,
    Put,
    Patch,
    Delete,
}

/// 3-tier access used at dispatch. Matches built-in tool tiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Access {
    Read,
    AutoWrite,
    /// Fail-closed default when normalize has not run.
    #[default]
    ConfirmWrite,
}

impl Access {
    pub fn needs_confirm(self) -> bool {
        matches!(self, Access::ConfirmWrite)
    }
}

/// Manifest `access` values, including legacy write names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeclaredAccess {
    Read,
    AutoWrite,
    ConfirmWrite,
    WriteSelf,
    WriteOthers,
    Admin,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Param {
    #[serde(rename = "in")]
    pub location: ParamIn,
    #[serde(rename = "type")]
    pub ty: ParamType,
    pub source: SourceKind,
    /// Config key when `source = "config"`.
    #[serde(default)]
    pub key: Option<String>,
    /// Literal when `source = "const"`.
    #[serde(default)]
    pub value: Option<serde_json::Value>,
    #[serde(default)]
    pub pattern: Option<String>,
    #[serde(default)]
    pub max_length: Option<usize>,
    #[serde(default)]
    pub description: Option<String>,
    /// Model params default to required. `required = false` makes one optional.
    #[serde(default)]
    pub required: Option<bool>,
    /// When an optional model param is omitted, fill it from request context.
    #[serde(default)]
    pub default_from: Option<ParamDefaultFrom>,
    #[serde(default, rename = "enum")]
    pub enum_values: Option<Vec<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParamDefaultFrom {
    /// Current Discord channel. Public threads use the parent channel.
    Channel,
}

impl Param {
    pub fn is_model(&self) -> bool {
        self.source == SourceKind::Model
    }

    pub fn model_required(&self) -> bool {
        self.is_model() && self.required.unwrap_or(true)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParamIn {
    Path,
    Query,
    Body,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParamType {
    String,
    Integer,
    Boolean,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    Model,
    Invoker,
    Guild,
    Config,
    Const,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Guard {
    ResponseFieldEquals {
        pointer: String,
        equals: ValueRef,
    },
    InvokerCanView {
        /// JSON pointer into the preflight or read response.
        #[serde(default)]
        pointer: Option<String>,
        /// Bound parameter that holds a channel id. Used when the write has no
        /// preflight response to read a channel from.
        #[serde(default)]
        param: Option<String>,
        /// When true, the invoker and bot must also have `SEND_MESSAGES` in
        /// that channel. Used for writes that post into a destination channel.
        #[serde(default)]
        require_send: bool,
    },
    ArrayItemFieldEquals {
        array_pointer: String,
        match_pointer: String,
        match_param: String,
        field_pointer: String,
        equals: ValueRef,
    },
}

/// What a guard compares a response field to. Exactly one arm is set.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValueRef {
    #[serde(default)]
    pub config: Option<String>,
    #[serde(default)]
    pub guild: bool,
    #[serde(default)]
    pub invoker: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResponseSpec {
    pub include: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Inbound {
    pub auth: InboundAuth,
    pub header: String,
    pub secret: String,
    /// Optional prefix stripped before an HMAC compare, such as `sha256=`.
    #[serde(default)]
    pub signature_prefix: Option<String>,
    pub max_body_bytes: usize,
    /// JSON pointer of the event name. Empty means the route token selects it.
    #[serde(default)]
    pub event_pointer: String,
    #[serde(default)]
    pub timestamp_header: Option<String>,
    #[serde(default)]
    pub delivery_id_header: Option<String>,
    pub events: BTreeMap<String, InboundEvent>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InboundAuth {
    HmacSha256,
    SharedHeader,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InboundEvent {
    pub post: PostKind,
    pub template: String,
    pub include: Vec<String>,
    #[serde(default)]
    pub guild_check: Option<GuildCheck>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PostKind {
    Template,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuildCheck {
    pub pointer: String,
    pub equals: ValueRef,
}

impl Manifest {
    pub fn tool_name(&self, op: &str) -> String {
        format!("{}__{op}", self.id)
    }

    pub fn op(&self, name: &str) -> Option<&Op> {
        self.ops.get(name)
    }

    pub fn timeout_for(&self, op: &Op) -> std::time::Duration {
        std::time::Duration::from_secs(op.timeout_secs.unwrap_or(self.timeout_secs))
    }

    pub fn response_cap_for(&self, op: &Op) -> usize {
        op.response_max_bytes.unwrap_or(self.response_max_bytes)
    }

    pub fn output_cap_for(&self, op: &Op) -> usize {
        op.output_max_bytes.unwrap_or(self.output_max_bytes)
    }

    pub fn secret_env(&self, name: &str) -> Option<&str> {
        self.secrets.get(name).and_then(|decl| decl.env.as_deref())
    }
}

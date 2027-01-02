//! One `Tool` per manifest operation. The same code runs every integration.

use async_trait::async_trait;
use serde_json::{json, Map, Value};
use std::sync::Arc;
use zeroize::Zeroize;

use super::executor::{permissions_allow, prepare, Executor};
use super::manifest::{AuthKind, Manifest, Op, ParamType};
use super::store::IntegrationStore;
use crate::tools::{Access, Tool, ToolContext, ToolOutcome};

pub struct ManifestTool {
    pub llm_name: String,
    pub manifest: Arc<Manifest>,
    pub op_name: String,
    pub executor: Arc<Executor>,
    pub store: Arc<IntegrationStore>,
}

#[async_trait]
impl Tool for ManifestTool {
    fn name(&self) -> &str {
        &self.llm_name
    }

    fn definition(&self) -> Value {
        ManifestTool::definition(self)
    }

    fn access(&self) -> Access {
        self.access_kind()
    }

    fn access_for(&self, _args: &Value) -> Access {
        self.access_kind()
    }

    fn required(&self) -> serenity::all::Permissions {
        self.required_bits()
    }

    async fn call(&self, cx: &ToolContext, args: Value) -> ToolOutcome {
        ManifestTool::call(self, cx, args).await
    }
}

impl ManifestTool {
    pub fn definition(&self) -> Value {
        let op = &self.manifest.ops[&self.op_name];
        let mut properties = Map::new();
        let mut required = Vec::new();
        for (name, param) in &op.params {
            if !param.is_model() {
                continue;
            }
            let mut schema = Map::new();
            schema.insert(
                "type".into(),
                json!(match param.ty {
                    ParamType::String => "string",
                    ParamType::Integer => "integer",
                    ParamType::Boolean => "boolean",
                }),
            );
            if let Some(desc) = &param.description {
                schema.insert("description".into(), json!(desc));
            }
            if let Some(pattern) = &param.pattern {
                schema.insert("pattern".into(), json!(pattern));
            }
            if let Some(max) = param.max_length {
                schema.insert("maxLength".into(), json!(max));
            }
            if let Some(values) = &param.enum_values {
                schema.insert("enum".into(), json!(values));
            }
            properties.insert(name.clone(), Value::Object(schema));
            if param.model_required() {
                required.push(Value::String(name.clone()));
            }
        }
        let description = op
            .description
            .clone()
            .unwrap_or_else(|| format!("{} {}", self.manifest.display_name, self.op_name));
        json!({
            "type": "function",
            "function": {
                "name": self.llm_name,
                "description": description,
                "parameters": {
                    "type": "object",
                    "properties": properties,
                    "required": required,
                    "additionalProperties": false
                }
            }
        })
    }

    fn access_kind(&self) -> Access {
        match self.manifest.ops[&self.op_name].access {
            super::manifest::Access::Read => Access::Read,
            super::manifest::Access::AutoWrite => Access::AutoWrite,
            super::manifest::Access::ConfirmWrite => Access::ConfirmWrite,
        }
    }

    fn required_bits(&self) -> serenity::all::Permissions {
        super::executor::required_bits(&self.manifest.ops[&self.op_name])
    }

    pub async fn visible(&self, cx: &ToolContext) -> bool {
        let Some(guild) = cx.guild_id.map(|g| g.get()) else {
            return false;
        };
        if cx.private_thread {
            return false;
        }
        let _ = self.access_kind();
        let op = &self.manifest.ops[&self.op_name];
        if !crate::perms::satisfies(
            crate::perms::effective_permissions(cx.invoker_perms, cx.bot_perms, cx.timed_out),
            self.required_bits(),
        ) {
            return false;
        }
        if !permissions_allow(op, cx) {
            return false;
        }
        self.store
            .op_enabled(guild, &self.manifest.id, &self.op_name)
            .await
    }

    pub async fn call(&self, cx: &ToolContext, args: Value) -> ToolOutcome {
        let Some(guild) = cx.guild_id.map(|g| g.get()) else {
            return ToolOutcome::Result(
                "error: denied: integrations are not available in DMs".into(),
            );
        };
        let enabled = self.store.is_enabled(guild, &self.manifest.id).await;
        let op_enabled = self
            .store
            .op_enabled(guild, &self.manifest.id, &self.op_name)
            .await;
        let overrides = self.store.config_overrides(guild, &self.manifest.id).await;
        let prepared = match prepare(
            &self.manifest,
            &self.op_name,
            cx,
            &args,
            enabled,
            op_enabled,
            &overrides,
        ) {
            Ok(prepared) => prepared,
            Err(err) => return ToolOutcome::Result(err.into_tool_text()),
        };
        let op = &self.manifest.ops[&self.op_name];
        let mut secret = match self.secret_if_needed(guild, op).await {
            Ok(secret) => secret,
            Err(text) => return ToolOutcome::Result(text),
        };
        // Access comes from the manifest, never from model arguments.
        let outcome = match op.access {
            super::manifest::Access::ConfirmWrite => match self
                .executor
                .prepare_write(
                    &self.manifest,
                    &self.op_name,
                    &prepared,
                    cx,
                    secret.as_deref(),
                )
                .await
            {
                Ok(action) => ToolOutcome::NeedsConfirmation(action),
                Err(err) => ToolOutcome::Result(err.into_tool_text()),
            },
            super::manifest::Access::AutoWrite => match self
                .executor
                .execute_auto_write(
                    &self.manifest,
                    &self.op_name,
                    &prepared,
                    cx,
                    secret.as_deref(),
                )
                .await
            {
                Ok(text) => ToolOutcome::Result(text),
                Err(err) => ToolOutcome::Result(err.into_tool_text()),
            },
            super::manifest::Access::Read => match self
                .executor
                .execute_read(
                    &self.manifest,
                    &self.op_name,
                    &prepared,
                    cx,
                    secret.as_deref(),
                )
                .await
            {
                Ok(text) => ToolOutcome::Result(text),
                Err(err) => ToolOutcome::Result(err.into_tool_text()),
            },
        };
        if let Some(value) = secret.as_mut() {
            value.zeroize();
        }
        outcome
    }

    async fn secret_if_needed(&self, guild: u64, op: &Op) -> Result<Option<String>, String> {
        let use_auth = op.auth.unwrap_or(self.manifest.auth.kind != AuthKind::None);
        if !use_auth {
            return Ok(None);
        }
        let Some(name) = self.manifest.auth.secret.as_deref() else {
            return Err("error: this integration has no API key configured".into());
        };
        match self
            .store
            .reveal_secret_or_env(guild, &self.manifest, name)
            .await
        {
            Ok(Some(value)) => Ok(Some(value)),
            Ok(None) => Err("error: this integration has no API key saved".into()),
            Err(err) => Err(format!("error: {err}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::perms::MapChannelView;
    use serenity::all::{ChannelId, GuildId, Permissions, UserId};

    #[test]
    fn definition_exposes_only_model_params() {
        let manifest = super::super::validate::load_builtin_id("raidhelper");
        let manifest = Arc::new(manifest);
        let tool = ManifestTool {
            llm_name: manifest.tool_name("add_signup"),
            op_name: "add_signup".into(),
            manifest,
            executor: Arc::new(Executor::new().unwrap()),
            store: IntegrationStore::memory(),
        };
        let def = tool.definition();
        let props = &def["function"]["parameters"]["properties"];
        assert!(props.get("className").is_some());
        assert!(props.get("event_id").is_some());
        assert!(props.get("specName").is_some());
        assert!(props.get("userId").is_none());
        assert!(props.get("api_key").is_none());
        assert_eq!(def["function"]["parameters"]["additionalProperties"], false);
        assert_eq!(def["function"]["name"], "raidhelper__add_signup");
        let description = def["function"]["description"].as_str().unwrap();
        assert!(
            description.contains("Call this tool immediately"),
            "{description}"
        );
        assert!(
            description.contains("Discord Confirm button"),
            "{description}"
        );
        assert!(
            description.contains("do not ask for confirmation in chat first"),
            "{description}"
        );
        assert!(
            !description.to_ascii_lowercase().contains("must confirm"),
            "{description}"
        );
    }

    #[tokio::test]
    async fn hidden_tool_is_still_refused() {
        let manifest = Arc::new(super::super::validate::load_builtin_id("raidhelper"));
        let tool = ManifestTool {
            llm_name: manifest.tool_name("get_event"),
            op_name: "get_event".into(),
            manifest,
            executor: Arc::new(Executor::new().unwrap()),
            store: IntegrationStore::memory(),
        };
        let cx = ToolContext {
            http: crate::fetch::test_client(),
            guild_id: Some(GuildId::new(42)),
            channel_id: ChannelId::new(1),
            perm_channel_id: ChannelId::new(1),
            invoker_id: UserId::new(7),
            invoker_perms: Permissions::all(),
            bot_perms: Permissions::all(),
            invoker_roles: Vec::new(),
            bot_id: UserId::new(9),
            bot_roles: Vec::new(),
            timed_out: false,
            private_thread: false,
            channels: Arc::new(MapChannelView {
                rows: vec![],
                ..Default::default()
            }),
            turn: crate::tools::TurnLimits::new(),
        };
        assert!(!tool.visible(&cx).await);
        let offered = crate::tools::OfferedTool {
            inner: Arc::new(tool),
            show: false,
        };
        assert!(!offered.advertise(&cx));
        let _ = offered.access();
        let _ = offered.required();
        let outcome = offered
            .call(&cx, serde_json::json!({"event_id": "123456"}))
            .await;
        match outcome {
            ToolOutcome::Result(text) => assert!(
                text.contains("denied") || text.contains("not enabled"),
                "{text}"
            ),
            ToolOutcome::NeedsConfirmation(_) => panic!("read op asked for confirm"),
        }
    }

    fn demo_manifest() -> Manifest {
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
[ops.wipe.response]
include = ["/ok"]
"#,
        )
        .unwrap()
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
            bot_id: UserId::new(9),
            bot_roles: Vec::new(),
            timed_out: false,
            private_thread: false,
            channels: Arc::new(MapChannelView {
                rows: vec![],
                ..Default::default()
            }),
            turn: crate::tools::TurnLimits::new(),
        }
    }

    async fn serve_ok() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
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
        format!("http://{addr}")
    }

    async fn tool_for(manifest: Manifest, op: &str, store: Arc<IntegrationStore>) -> ManifestTool {
        ManifestTool {
            llm_name: manifest.tool_name(op),
            op_name: op.into(),
            manifest: Arc::new(manifest),
            executor: Arc::new(Executor::for_tests()),
            store,
        }
    }

    #[test]
    fn manifest_tools_advertise_three_tier_access() {
        let manifest = demo_manifest();
        let store = IntegrationStore::memory();
        let read = ManifestTool {
            llm_name: manifest.tool_name("status"),
            op_name: "status".into(),
            manifest: Arc::new(manifest.clone()),
            executor: Arc::new(Executor::new().unwrap()),
            store: store.clone(),
        };
        let auto = ManifestTool {
            llm_name: manifest.tool_name("note"),
            op_name: "note".into(),
            manifest: Arc::new(manifest.clone()),
            executor: Arc::new(Executor::new().unwrap()),
            store: store.clone(),
        };
        let confirm = ManifestTool {
            llm_name: manifest.tool_name("wipe"),
            op_name: "wipe".into(),
            manifest: Arc::new(manifest),
            executor: Arc::new(Executor::new().unwrap()),
            store,
        };
        assert_eq!(read.access(), crate::tools::Access::Read);
        assert_eq!(auto.access(), crate::tools::Access::AutoWrite);
        assert_eq!(confirm.access(), crate::tools::Access::ConfirmWrite);
        let sneaky = serde_json::json!({"body": "x", "access": "read", "confirm": false});
        assert_eq!(
            confirm.access_for(&sneaky),
            crate::tools::Access::ConfirmWrite
        );
        assert_eq!(auto.access_for(&sneaky), crate::tools::Access::AutoWrite);
    }

    #[tokio::test]
    async fn dispatch_enforces_tiers_and_model_cannot_downgrade_access() {
        let base = serve_ok().await;
        let mut manifest = demo_manifest();
        manifest.base_url = base;
        let store = IntegrationStore::memory();
        store.set_enabled(42, "demo", true).await.unwrap();
        let context = cx(Permissions::all());

        let read = tool_for(manifest.clone(), "status", store.clone()).await;
        match read.call(&context, serde_json::json!({})).await {
            ToolOutcome::Result(text) => assert!(text.contains("untrusted"), "{text}"),
            ToolOutcome::NeedsConfirmation(_) => panic!("read asked for confirm"),
        }

        let auto = tool_for(manifest.clone(), "note", store.clone()).await;
        match auto
            .call(&context, serde_json::json!({"body": "hello"}))
            .await
        {
            ToolOutcome::Result(text) => assert!(text.contains("untrusted"), "{text}"),
            ToolOutcome::NeedsConfirmation(_) => panic!("auto_write asked for confirm"),
        }

        let confirm = tool_for(manifest.clone(), "wipe", store.clone()).await;
        match confirm
            .call(
                &context,
                serde_json::json!({"body": "scratch", "access": "read"}),
            )
            .await
        {
            ToolOutcome::Result(text) => {
                assert!(text.contains("unexpected"), "{text}");
            }
            ToolOutcome::NeedsConfirmation(_) => {
                panic!("unexpected access arg should be rejected before confirm")
            }
        }
        match confirm
            .call(&context, serde_json::json!({"body": "scratch"}))
            .await
        {
            ToolOutcome::NeedsConfirmation(action) => {
                assert_eq!(action.summary(), "Wipe scratch?");
            }
            ToolOutcome::Result(text) => panic!("confirm_write returned {text}"),
        }
    }

    #[tokio::test]
    async fn permission_denial_blocks_each_tier() {
        let store = IntegrationStore::memory();
        store.set_enabled(42, "demo", true).await.unwrap();
        let manifest = demo_manifest();
        let none = cx(Permissions::empty());

        for op in ["status", "note", "wipe"] {
            let tool = tool_for(manifest.clone(), op, store.clone()).await;
            let args = if op == "status" {
                serde_json::json!({})
            } else {
                serde_json::json!({"body": "x"})
            };
            match tool.call(&none, args).await {
                ToolOutcome::Result(text) => {
                    assert!(text.contains("denied"), "{op}: {text}")
                }
                ToolOutcome::NeedsConfirmation(_) => panic!("{op} asked for confirm after denial"),
            }
        }
    }
}

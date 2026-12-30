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
            super::manifest::Access::WriteSelf => Access::WriteSelf,
            super::manifest::Access::WriteOthers => Access::WriteOthers,
            super::manifest::Access::Admin => Access::Admin,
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
        let outcome = if op.confirm {
            match self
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
            }
        } else {
            match self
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
            }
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
            .reveal_secret(guild, &self.manifest.id, name)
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
        let manifest = super::super::validate::load_builtin().unwrap().remove(0);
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
        let manifest = Arc::new(super::super::validate::load_builtin().unwrap().remove(0));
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
            channels: Arc::new(MapChannelView { rows: vec![] }),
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
}

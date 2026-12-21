//! Tools the model can call. `run_chat` only sees a name, a JSON schema, and
//! `call`. It does not know whether a tool is web search or a manifest op.
//!
//! Authorization uses the invoker on [`ToolContext`], never the text of the
//! conversation. Hiding a tool from the schema is not a security check: `call`
//! enforces its own rules, and an unknown name or a tool error is text the
//! model can recover from.

mod fetch_url;
mod web_search;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serenity::all::{ChannelId, GuildId, Permissions, RoleId, UserId};
use std::collections::BTreeMap;
use std::sync::Arc;

use crate::perms::ChannelView;

pub use fetch_url::FetchUrlTool;
pub use web_search::WebSearchTool;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Read,
    WriteSelf,
    WriteOthers,
    Admin,
}

/// A write the executor runs only after the invoker clicks Confirm.
/// Parameters are already bound. Secrets are not stored here.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingAction {
    pub integration_id: String,
    pub op_name: String,
    pub guild_id: u64,
    pub invoker_id: u64,
    pub summary: String,
    pub params: BTreeMap<String, serde_json::Value>,
}

pub enum ToolOutcome {
    /// Fed back to the model as a tool result, including failures.
    Result(String),
    /// Stop the tool loop. The handler posts Confirm / Cancel.
    NeedsConfirmation(PendingAction),
}

/// Facts for one chat turn. Built from the @mention, or from a button click
/// when a write is confirmed.
pub struct ToolContext {
    /// Shared client. SearXNG uses this on purpose; integration HTTP does not.
    pub http: reqwest::Client,
    pub guild_id: Option<GuildId>,
    pub channel_id: ChannelId,
    pub perm_channel_id: ChannelId,
    pub invoker_id: UserId,
    pub invoker_perms: Permissions,
    pub bot_perms: Permissions,
    pub invoker_roles: Vec<RoleId>,
    pub bot_id: UserId,
    pub bot_roles: Vec<RoleId>,
    pub timed_out: bool,
    pub private_thread: bool,
    pub channels: Arc<dyn ChannelView>,
}

impl ToolContext {
    /// No guild, no permissions. Integration tools must refuse this.
    pub fn bare(http: reqwest::Client) -> Self {
        Self {
            http,
            guild_id: None,
            channel_id: ChannelId::new(1),
            perm_channel_id: ChannelId::new(1),
            invoker_id: UserId::new(1),
            invoker_perms: Permissions::empty(),
            bot_perms: Permissions::empty(),
            invoker_roles: Vec::new(),
            bot_id: UserId::new(1),
            bot_roles: Vec::new(),
            timed_out: false,
            private_thread: false,
            channels: Arc::new(crate::perms::DenyAllChannels),
        }
    }
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn definition(&self) -> serde_json::Value;
    #[allow(dead_code)]
    fn access(&self) -> Access {
        Access::Read
    }
    #[allow(dead_code)]
    fn required(&self) -> Permissions {
        Permissions::empty()
    }
    /// When false, the schema is omitted. `call` still runs if the model names it.
    fn advertise(&self, _cx: &ToolContext) -> bool {
        true
    }
    async fn call(&self, cx: &ToolContext, args: serde_json::Value) -> ToolOutcome;
}

pub struct ToolSet {
    tools: Vec<Arc<dyn Tool>>,
}

impl ToolSet {
    pub fn new() -> Self {
        Self { tools: Vec::new() }
    }

    pub fn push(&mut self, tool: Arc<dyn Tool>) {
        self.tools.push(tool);
    }

    pub fn get(&self, name: &str) -> Option<&Arc<dyn Tool>> {
        self.tools.iter().find(|t| t.name() == name)
    }

    pub fn definitions(&self, cx: &ToolContext) -> Vec<serde_json::Value> {
        self.tools
            .iter()
            .filter(|t| t.advertise(cx))
            .map(|t| t.definition())
            .collect()
    }

    pub async fn dispatch(
        &self,
        cx: &ToolContext,
        name: &str,
        args: serde_json::Value,
    ) -> ToolOutcome {
        let Some(tool) = self.get(name) else {
            return ToolOutcome::Result(format!("error: unknown tool '{name}'"));
        };
        tool.call(cx, args).await
    }
}

impl Default for ToolSet {
    fn default() -> Self {
        Self::new()
    }
}

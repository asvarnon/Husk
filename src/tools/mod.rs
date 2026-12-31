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
use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::perms::ChannelView;

pub use fetch_url::FetchUrlTool;
pub use web_search::WebSearchTool;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Read,
    /// Routine Discord creates and edits. `call` applies them immediately.
    AutoWrite,
    /// Destructive or security-sensitive writes. `call` stops for Confirm.
    ConfirmWrite,
}

impl Access {
    /// True when this access class changes Discord or an integration.
    pub fn is_write(self) -> bool {
        !matches!(self, Access::Read)
    }

    /// True when `run_chat` must hold the write for a Discord Confirm button.
    pub fn needs_confirm(self) -> bool {
        matches!(self, Access::ConfirmWrite)
    }

    /// True when Discord admin Confirm batching applies to this tool.
    pub fn is_confirm_write(self) -> bool {
        matches!(self, Access::ConfirmWrite)
    }
}

/// Integration write waiting for Confirm. Parameters are already bound.
/// Secrets are not stored here.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntegrationPending {
    pub integration_id: String,
    pub op_name: String,
    pub guild_id: u64,
    pub invoker_id: u64,
    pub summary: String,
    pub params: BTreeMap<String, serde_json::Value>,
}

/// A write the executor runs only after the invoker clicks Confirm.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PendingAction {
    Integration(IntegrationPending),
    DiscordAdmin(crate::discord_admin::AdminPending),
    DiscordAdminBatch(crate::discord_admin::AdminBatchPending),
}

impl PendingAction {
    pub fn guild_id(&self) -> u64 {
        match self {
            PendingAction::Integration(action) => action.guild_id,
            PendingAction::DiscordAdmin(action) => action.guild_id,
            PendingAction::DiscordAdminBatch(action) => action.guild_id,
        }
    }

    pub fn invoker_id(&self) -> u64 {
        match self {
            PendingAction::Integration(action) => action.invoker_id,
            PendingAction::DiscordAdmin(action) => action.invoker_id,
            PendingAction::DiscordAdminBatch(action) => action.invoker_id,
        }
    }

    pub fn summary(&self) -> &str {
        match self {
            PendingAction::Integration(action) => &action.summary,
            PendingAction::DiscordAdmin(action) => &action.summary,
            PendingAction::DiscordAdminBatch(action) => &action.summary,
        }
    }

    pub fn is_batch(&self) -> bool {
        matches!(self, PendingAction::DiscordAdminBatch(action) if action.actions.len() > 1)
    }
}

/// Per-request wrapper. `show` controls the schema only. `call` still checks.
pub struct OfferedTool {
    pub inner: Arc<dyn Tool>,
    pub show: bool,
}

#[async_trait]
impl Tool for OfferedTool {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn definition(&self) -> serde_json::Value {
        self.inner.definition()
    }

    fn access(&self) -> Access {
        self.inner.access()
    }

    fn access_for(&self, args: &serde_json::Value) -> Access {
        self.inner.access_for(args)
    }

    fn required(&self) -> Permissions {
        self.inner.required()
    }

    fn advertise(&self, _cx: &ToolContext) -> bool {
        self.show
    }

    async fn call(&self, cx: &ToolContext, args: serde_json::Value) -> ToolOutcome {
        self.inner.call(cx, args).await
    }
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
    /// Conversation channel or thread Husk is answering in.
    pub channel_id: ChannelId,
    /// Channel whose permission overwrites apply. Public threads use the parent.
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
    /// Remaining round budget and in-turn fast-fail state for integrations.
    pub turn: TurnLimits,
}

/// Per-turn clock and recently unavailable integrations.
///
/// `run_chat` starts a round budget from `LLM_TIMEOUT_SECS`. Integration HTTP
/// uses the leftover time. A timeout or connect failure marks that integration
/// unavailable for the rest of the turn so later calls fail immediately.
pub struct TurnLimits {
    deadline: Mutex<Option<Instant>>,
    unavailable: Mutex<HashSet<String>>,
}

impl TurnLimits {
    pub fn new() -> Self {
        Self {
            deadline: Mutex::new(None),
            unavailable: Mutex::new(HashSet::new()),
        }
    }

    /// Start (or restart) the current round's time budget.
    pub fn begin_round(&self, budget: Duration) {
        *lock(&self.deadline) = Some(Instant::now() + budget);
    }

    /// Time left in the current round. `None` means no round budget is set
    /// (Confirm clicks and unit tests).
    pub fn remaining(&self) -> Option<Duration> {
        lock(&self.deadline).map(|deadline| deadline.saturating_duration_since(Instant::now()))
    }

    pub fn is_unavailable(&self, integration_id: &str) -> bool {
        lock(&self.unavailable).contains(integration_id)
    }

    pub fn mark_unavailable(&self, integration_id: &str) {
        lock(&self.unavailable).insert(integration_id.to_string());
    }
}

impl Default for TurnLimits {
    fn default() -> Self {
        Self::new()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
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
            turn: TurnLimits::new(),
        }
    }

    /// Bind this turn to the current LLM round timeout.
    pub fn begin_round(&self, budget: Duration) {
        self.turn.begin_round(budget);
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
    /// Access for one invocation. Mixed tools override this from the arguments.
    fn access_for(&self, _args: &serde_json::Value) -> Access {
        self.access()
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

/// Records a tool call that never reached a [`Tool::call`] implementation.
/// Eval uses this for unknown names and arguments that were not valid JSON.
pub type UnhandledCallObserver = Arc<dyn Fn(&str, &serde_json::Value) + Send + Sync>;

pub struct ToolSet {
    tools: Vec<Arc<dyn Tool>>,
    extra_guidance: Option<String>,
    unhandled_observer: Option<UnhandledCallObserver>,
    round: Arc<AtomicUsize>,
}

impl ToolSet {
    pub fn new() -> Self {
        Self {
            tools: Vec::new(),
            extra_guidance: None,
            unhandled_observer: None,
            round: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Marks the start of one LLM tool-call batch. Eval stubs share [`Self::round_clock`].
    pub fn begin_tool_round(&self) {
        self.round.fetch_add(1, Ordering::SeqCst);
    }

    pub fn round_clock(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.round)
    }

    pub fn set_extra_guidance(&mut self, text: String) {
        self.extra_guidance = Some(text);
    }

    /// Called for tool names that are not in this set, and for arguments that
    /// are not JSON. Known tools record themselves inside `call`.
    pub fn set_unhandled_observer(&mut self, observer: UnhandledCallObserver) {
        self.unhandled_observer = Some(observer);
    }

    pub fn note_unhandled_call(&self, name: &str, args: &serde_json::Value) {
        if let Some(observer) = &self.unhandled_observer {
            observer(name, args);
        }
    }

    pub fn extra_guidance(&self) -> Option<&str> {
        self.extra_guidance.as_deref()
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

    /// True when this turn is offering a tool that changes Discord or an integration.
    pub fn advertises_write(&self, cx: &ToolContext) -> bool {
        self.tools
            .iter()
            .any(|tool| tool.advertise(cx) && tool.access().is_write())
    }

    pub async fn dispatch(
        &self,
        cx: &ToolContext,
        name: &str,
        args: serde_json::Value,
    ) -> ToolOutcome {
        let Some(tool) = self.get(name) else {
            self.note_unhandled_call(name, &args);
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

#[cfg(test)]
mod pending_tests {
    use super::*;
    use crate::discord_admin::AdminPending;
    use crate::integrations::PendingRecord;

    fn integration_action() -> PendingAction {
        PendingAction::Integration(IntegrationPending {
            integration_id: "raidhelper".into(),
            op_name: "add_signup".into(),
            guild_id: 1,
            invoker_id: 7,
            summary: "Sign you up".into(),
            params: BTreeMap::new(),
        })
    }

    #[test]
    fn pending_action_serde_roundtrip_keeps_kind_tag() {
        let action = integration_action();
        let json = serde_json::to_value(&action).unwrap();
        assert_eq!(json["kind"], "integration");
        let back: PendingAction = serde_json::from_value(json).unwrap();
        assert_eq!(back, action);

        let admin = PendingAction::DiscordAdmin(AdminPending {
            invoker_id: 7,
            guild_id: 2,
            channel_id: 50,
            perm_channel_id: 50,
            summary: "Create category `Raids`.".into(),
            action: crate::discord_admin::AdminAction::CreateCategory {
                name: "Raids".into(),
                position: None,
            },
        });
        let json = serde_json::to_value(&admin).unwrap();
        assert_eq!(json["kind"], "discord_admin");
        let back: PendingAction = serde_json::from_value(json).unwrap();
        assert_eq!(back, admin);

        let batch = PendingAction::DiscordAdminBatch(crate::discord_admin::AdminBatchPending {
            invoker_id: 7,
            guild_id: 2,
            summary: "Confirm these server changes:\n1. Create category `Raids`.\n2. Create category `Ops`.".into(),
            actions: vec![
                AdminPending {
                    invoker_id: 7,
                    guild_id: 2,
                    channel_id: 50,
                    perm_channel_id: 50,
                    summary: "Create category `Raids`.".into(),
                    action: crate::discord_admin::AdminAction::CreateCategory {
                        name: "Raids".into(),
                        position: None,
                    },
                },
                AdminPending {
                    invoker_id: 7,
                    guild_id: 2,
                    channel_id: 50,
                    perm_channel_id: 50,
                    summary: "Create category `Ops`.".into(),
                    action: crate::discord_admin::AdminAction::CreateCategory {
                        name: "Ops".into(),
                        position: None,
                    },
                },
            ],
        });
        let json = serde_json::to_value(&batch).unwrap();
        assert_eq!(json["kind"], "discord_admin_batch");
        let back: PendingAction = serde_json::from_value(json).unwrap();
        assert_eq!(back, batch);
        assert_eq!(batch.guild_id(), 2);
        assert_eq!(batch.invoker_id(), 7);
        assert!(batch.is_batch());
        assert!(!admin.is_batch());
    }

    #[test]
    fn pending_record_serializes_invoker_id_first_for_lua() {
        let record = PendingRecord {
            invoker_id: 42,
            action: integration_action(),
        };
        let json = serde_json::to_string(&record).unwrap();
        assert!(
            json.starts_with("{\"invoker_id\":42"),
            "Lua take_if_invoker matches the first invoker_id: {json}"
        );
        let re = regex::Regex::new(r#""invoker_id":(\d+)"#).unwrap();
        let caps = re.captures(&json).unwrap();
        assert_eq!(&caps[1], "42");

        let batch = PendingRecord {
            invoker_id: 42,
            action: PendingAction::DiscordAdminBatch(crate::discord_admin::AdminBatchPending {
                invoker_id: 42,
                guild_id: 1,
                summary: "Confirm these server changes:\n1. A\n2. B".into(),
                actions: vec![],
            }),
        };
        let json = serde_json::to_string(&batch).unwrap();
        assert!(
            json.starts_with("{\"invoker_id\":42"),
            "Lua take_if_invoker matches the first invoker_id: {json}"
        );
        let caps = re.captures(&json).unwrap();
        assert_eq!(&caps[1], "42");
    }

    #[test]
    fn admin_batch_pending_serializes_invoker_id_first() {
        let batch = crate::discord_admin::AdminBatchPending {
            invoker_id: 42,
            guild_id: 1,
            summary: "Confirm these server changes:\n1. A\n2. B".into(),
            actions: vec![],
        };
        let json = serde_json::to_string(&batch).unwrap();
        assert!(
            json.starts_with("{\"invoker_id\":42"),
            "AdminBatchPending keeps invoker_id first: {json}"
        );
    }

    #[test]
    fn legacy_pending_without_kind_does_not_parse() {
        let legacy = r#"{"integration_id":"raidhelper","op_name":"add_signup","guild_id":1,"invoker_id":7,"summary":"Sign you up","params":{}}"#;
        assert!(serde_json::from_str::<PendingAction>(legacy).is_err());
    }
}

/// Property checks for the 3-tier Discord access classes used by Confirm routing.
#[cfg(test)]
mod proptest_invariants {
    use super::*;
    use proptest::prelude::*;

    fn access_strategy() -> impl Strategy<Value = Access> {
        prop_oneof![
            Just(Access::Read),
            Just(Access::AutoWrite),
            Just(Access::ConfirmWrite),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 64,
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        #[test]
        fn access_tiers_route_confirm_and_batching(access in access_strategy()) {
            match access {
                Access::Read => {
                    prop_assert!(!access.is_write());
                    prop_assert!(!access.needs_confirm());
                    prop_assert!(!access.is_confirm_write());
                }
                Access::AutoWrite => {
                    prop_assert!(access.is_write());
                    prop_assert!(!access.needs_confirm());
                    prop_assert!(!access.is_confirm_write());
                }
                Access::ConfirmWrite => {
                    prop_assert!(access.is_write());
                    prop_assert!(access.needs_confirm());
                    prop_assert!(access.is_confirm_write());
                }
            }
        }
    }
}

//! v1 Discord admin tools. Reads return labeled untrusted JSON. Writes stop
//! for Confirm. Disabled, DM, and private-thread calls are refused in `call`.

use super::actions::{
    bind_edit_parent, bind_overwrite_target, bind_parent, load_guild, names_to_bits,
    parse_color_opt, parse_create_kind, propose, AdminAction, AdminDeps, ConversationScope,
    CreateKind,
};
use super::policy::{channel_permission_names, permission_names, PolicyError};
use crate::integrations::label_untrusted;
use crate::perms::{effective_permissions, satisfies};
use crate::tools::{Access, Tool, ToolContext, ToolOutcome};
use async_trait::async_trait;
use serde_json::{json, Value};
use serenity::all::Permissions;

#[derive(Clone, Copy)]
pub enum AdminToolKind {
    ListChannels,
    ListRoles,
    ListThreads,
    CreateCategory,
    CreateChannel,
    EditChannel,
    CreateRole,
    EditRole,
    SetChannelOverwrite,
    DeleteThread,
    DeleteChannel,
    DeleteRole,
}

impl AdminToolKind {
    pub const ALL: [AdminToolKind; 12] = [
        AdminToolKind::ListChannels,
        AdminToolKind::ListRoles,
        AdminToolKind::ListThreads,
        AdminToolKind::CreateCategory,
        AdminToolKind::CreateChannel,
        AdminToolKind::EditChannel,
        AdminToolKind::CreateRole,
        AdminToolKind::EditRole,
        AdminToolKind::SetChannelOverwrite,
        AdminToolKind::DeleteThread,
        AdminToolKind::DeleteChannel,
        AdminToolKind::DeleteRole,
    ];

    fn name(self) -> &'static str {
        match self {
            AdminToolKind::ListChannels => "discord_list_channels",
            AdminToolKind::ListRoles => "discord_list_roles",
            AdminToolKind::ListThreads => "discord_list_threads",
            AdminToolKind::CreateCategory => "discord_create_category",
            AdminToolKind::CreateChannel => "discord_create_channel",
            AdminToolKind::EditChannel => "discord_edit_channel",
            AdminToolKind::CreateRole => "discord_create_role",
            AdminToolKind::EditRole => "discord_edit_role",
            AdminToolKind::SetChannelOverwrite => "discord_set_channel_overwrite",
            AdminToolKind::DeleteThread => "discord_delete_thread",
            AdminToolKind::DeleteChannel => "discord_delete_channel",
            AdminToolKind::DeleteRole => "discord_delete_role",
        }
    }

    fn write(self) -> bool {
        !matches!(
            self,
            AdminToolKind::ListChannels | AdminToolKind::ListRoles | AdminToolKind::ListThreads
        )
    }

    fn required(self) -> Permissions {
        match self {
            AdminToolKind::ListChannels | AdminToolKind::ListRoles | AdminToolKind::ListThreads => {
                Permissions::VIEW_CHANNEL
            }
            AdminToolKind::CreateCategory
            | AdminToolKind::CreateChannel
            | AdminToolKind::EditChannel
            | AdminToolKind::DeleteChannel => Permissions::MANAGE_CHANNELS,
            AdminToolKind::CreateRole
            | AdminToolKind::EditRole
            | AdminToolKind::SetChannelOverwrite
            | AdminToolKind::DeleteRole => Permissions::MANAGE_ROLES,
            AdminToolKind::DeleteThread => Permissions::MANAGE_THREADS,
        }
    }
}

pub struct DiscordAdminTool {
    pub kind: AdminToolKind,
    pub deps: AdminDeps,
}

impl DiscordAdminTool {
    pub async fn visible(&self, cx: &ToolContext) -> bool {
        let Some(guild) = cx.guild_id.map(|g| g.get()) else {
            return false;
        };
        if cx.private_thread {
            return false;
        }
        if !self.deps.store.discord_admin_enabled(guild).await {
            return false;
        }
        satisfies(
            effective_permissions(cx.invoker_perms, cx.bot_perms, cx.timed_out),
            self.kind.required(),
        )
    }

    async fn refuse_scope(&self, cx: &ToolContext) -> Option<ToolOutcome> {
        let Some(guild) = cx.guild_id.map(|g| g.get()) else {
            return Some(ToolOutcome::Result(
                "denied: Discord server tools are not available in DMs".into(),
            ));
        };
        if cx.private_thread {
            return Some(ToolOutcome::Result(
                "denied: Discord server tools are not available in private threads".into(),
            ));
        }
        if cx.timed_out && self.kind.write() {
            return Some(ToolOutcome::Result(
                "denied: a communication timeout blocks server management writes".into(),
            ));
        }
        if !self.deps.store.discord_admin_enabled(guild).await {
            return Some(ToolOutcome::Result(
                "denied: Discord server tools are not enabled in this server".into(),
            ));
        }
        None
    }
}

#[async_trait]
impl Tool for DiscordAdminTool {
    fn name(&self) -> &str {
        self.kind.name()
    }

    fn definition(&self) -> Value {
        definition(self.kind)
    }

    fn access(&self) -> Access {
        if self.kind.write() {
            Access::Admin
        } else {
            Access::Read
        }
    }

    fn required(&self) -> Permissions {
        self.kind.required()
    }

    async fn call(&self, cx: &ToolContext, args: Value) -> ToolOutcome {
        if let Some(denied) = self.refuse_scope(cx).await {
            return denied;
        }
        match self.run(cx, args).await {
            Ok(outcome) => outcome,
            Err(err) => ToolOutcome::Result(err.into_tool_text()),
        }
    }
}

impl DiscordAdminTool {
    async fn run(&self, cx: &ToolContext, args: Value) -> Result<ToolOutcome, PolicyError> {
        let guild_id = cx.guild_id.map(|g| g.get()).unwrap_or(0);
        match self.kind {
            AdminToolKind::ListChannels => self.list_channels(guild_id).await,
            AdminToolKind::ListRoles => self.list_roles(guild_id).await,
            AdminToolKind::ListThreads => self.list_threads(cx, guild_id, args).await,
            _ => self.propose_write(cx, guild_id, args).await,
        }
    }

    async fn list_channels(&self, guild_id: u64) -> Result<ToolOutcome, PolicyError> {
        let guild = self
            .deps
            .gateway
            .guild(guild_id)
            .await
            .map_err(|e| PolicyError::Denied(e.to_string()))?;
        let channels = self
            .deps
            .gateway
            .channels(guild_id)
            .await
            .map_err(|e| PolicyError::Denied(e.to_string()))?;
        let mut rows = Vec::new();
        for channel in channels {
            let mut overwrites = Vec::new();
            for overwrite in &channel.overwrites {
                let (target_type, target_id, target_name) = match overwrite.target {
                    super::policy::OverwriteTarget::Role(id) => {
                        let name = guild
                            .role(id)
                            .map(|r| r.name.clone())
                            .unwrap_or_else(|| id.to_string());
                        ("role", id, name)
                    }
                    super::policy::OverwriteTarget::Member(id) => {
                        let name = self
                            .deps
                            .gateway
                            .member(guild_id, id)
                            .await
                            .map(|m| m.display_name().to_string())
                            .unwrap_or_else(|_| id.to_string());
                        ("member", id, name)
                    }
                };
                overwrites.push(json!({
                    "target_type": target_type,
                    "target_id": target_id.to_string(),
                    "target_name": target_name,
                    "allow": permission_names(overwrite.allow),
                    "deny": permission_names(overwrite.deny),
                }));
            }
            rows.push(json!({
                "id": channel.id.to_string(),
                "name": channel.name,
                "kind": channel.kind.as_str(),
                "parent_id": channel.parent_id.map(|id| id.to_string()),
                "position": channel.position,
                "topic": channel.topic,
                "overwrites": overwrites,
            }));
        }
        let projected = json!({ "channels": rows });
        Ok(ToolOutcome::Result(label_untrusted(
            self.kind.name(),
            &projected,
        )))
    }

    async fn list_roles(&self, guild_id: u64) -> Result<ToolOutcome, PolicyError> {
        let guild = self
            .deps
            .gateway
            .guild(guild_id)
            .await
            .map_err(|e| PolicyError::Denied(e.to_string()))?;
        let mut roles: Vec<_> = guild.roles.iter().collect();
        roles.sort_by(|a, b| super::policy::role_cmp(b, a));
        let rows: Vec<Value> = roles
            .into_iter()
            .map(|role| {
                json!({
                    "id": role.id.to_string(),
                    "name": role.name,
                    "position": role.position,
                    "color": role.color,
                    "hoist": role.hoist,
                    "mentionable": role.mentionable,
                    "managed": role.managed || role.tags_present,
                })
            })
            .collect();
        Ok(ToolOutcome::Result(label_untrusted(
            self.kind.name(),
            &json!({ "roles": rows }),
        )))
    }

    async fn list_threads(
        &self,
        cx: &ToolContext,
        guild_id: u64,
        args: Value,
    ) -> Result<ToolOutcome, PolicyError> {
        let channels = self
            .deps
            .gateway
            .channels(guild_id)
            .await
            .map_err(|e| PolicyError::Denied(e.to_string()))?;
        let parent_id = match optional_query(&args, "parent_channel")? {
            None => None,
            Some(query) => Some(super::policy::resolve_channel(&channels, query)?.id),
        };
        let threads = self
            .deps
            .gateway
            .threads(guild_id)
            .await
            .map_err(|e| PolicyError::Denied(e.to_string()))?;
        let current = cx.channel_id.get();
        let rows: Vec<Value> = threads
            .into_iter()
            .filter(|thread| !thread.private)
            .filter(|thread| parent_id.is_none_or(|id| thread.parent_id == Some(id)))
            .map(|thread| {
                let parent_name = thread.parent_id.and_then(|id| {
                    channels
                        .iter()
                        .find(|channel| channel.id == id)
                        .map(|channel| channel.name.clone())
                });
                json!({
                    "id": thread.id.to_string(),
                    "name": thread.name,
                    "parent_id": thread.parent_id.map(|id| id.to_string()),
                    "parent_name": parent_name,
                    "archived": thread.archived,
                    "locked": thread.locked,
                    "is_current_thread": thread.id == current,
                })
            })
            .collect();
        Ok(ToolOutcome::Result(label_untrusted(
            self.kind.name(),
            &json!({ "threads": rows }),
        )))
    }

    async fn propose_write(
        &self,
        cx: &ToolContext,
        guild_id: u64,
        args: Value,
    ) -> Result<ToolOutcome, PolicyError> {
        let loaded = load_guild(
            self.deps.gateway.as_ref(),
            guild_id,
            cx.invoker_id.get(),
            cx.bot_id.get(),
        )
        .await?;
        let members = self
            .deps
            .gateway
            .members(guild_id)
            .await
            .unwrap_or_default();
        let threads = if matches!(self.kind, AdminToolKind::DeleteThread) {
            self.deps
                .gateway
                .threads(guild_id)
                .await
                .map_err(|e| PolicyError::Denied(e.to_string()))?
        } else {
            Vec::new()
        };
        let action = bind_action(self.kind, &loaded, &members, &threads, &args)?;
        let pending = propose(
            self.deps.gateway.as_ref(),
            guild_id,
            cx.invoker_id.get(),
            cx.bot_id.get(),
            action,
            ConversationScope {
                channel_id: cx.channel_id.get(),
                perm_channel_id: cx.perm_channel_id.get(),
            },
        )
        .await?;
        Ok(ToolOutcome::NeedsConfirmation(
            crate::tools::PendingAction::DiscordAdmin(pending),
        ))
    }
}

fn bind_action(
    kind: AdminToolKind,
    loaded: &super::actions::LoadedGuild,
    members: &[super::policy::MemberSnapshot],
    threads: &[super::policy::ThreadSnapshot],
    args: &Value,
) -> Result<AdminAction, PolicyError> {
    match kind {
        AdminToolKind::CreateCategory => Ok(AdminAction::CreateCategory {
            name: required_str(args, "name")?.to_string(),
            position: optional_u16(args, "position")?,
        }),
        AdminToolKind::CreateChannel => {
            let parent = match args.get("parent") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => Some(s.as_str()),
                Some(Value::Number(n)) => {
                    let id = n.as_u64().ok_or_else(|| {
                        PolicyError::Invalid("parent must be a category id or name".into())
                    })?;
                    return Ok(AdminAction::CreateChannel {
                        name: required_str(args, "name")?.to_string(),
                        kind: parse_create_kind(required_str(args, "kind")?)?,
                        parent_id: bind_parent(&loaded.channels, Some(&id.to_string()))?,
                        topic: optional_str(args, "topic").map(str::to_string),
                    });
                }
                Some(_) => {
                    return Err(PolicyError::Invalid(
                        "parent must be a category id or name".into(),
                    ))
                }
            };
            let create_kind = parse_create_kind(required_str(args, "kind")?)?;
            let topic = optional_str(args, "topic").map(str::to_string);
            if topic.is_some() && create_kind != CreateKind::Text {
                return Err(PolicyError::Invalid(
                    "topic is only valid on text channels".into(),
                ));
            }
            Ok(AdminAction::CreateChannel {
                name: required_str(args, "name")?.to_string(),
                kind: create_kind,
                parent_id: bind_parent(&loaded.channels, parent)?,
                topic,
            })
        }
        AdminToolKind::EditChannel => {
            let channel =
                super::policy::resolve_channel(&loaded.channels, required_str(args, "channel")?)?;
            Ok(AdminAction::EditChannel {
                channel_id: channel.id,
                name: optional_str(args, "name").map(str::to_string),
                topic: optional_str(args, "topic").map(str::to_string),
                parent: bind_edit_parent(&loaded.channels, args.get("parent"))?,
                position: optional_u16(args, "position")?,
            })
        }
        AdminToolKind::CreateRole => Ok(AdminAction::CreateRole {
            name: required_str(args, "name")?.to_string(),
            color: parse_color_opt(optional_str(args, "color"))?,
            hoist: optional_bool(args, "hoist")?,
            mentionable: optional_bool(args, "mentionable")?,
        }),
        AdminToolKind::EditRole => {
            let role =
                super::policy::resolve_role(&loaded.guild.roles, required_str(args, "role")?)?;
            Ok(AdminAction::EditRole {
                role_id: role.id,
                name: optional_str(args, "name").map(str::to_string),
                color: parse_color_opt(optional_str(args, "color"))?,
                hoist: optional_bool(args, "hoist")?,
                mentionable: optional_bool(args, "mentionable")?,
            })
        }
        AdminToolKind::SetChannelOverwrite => {
            let channel =
                super::policy::resolve_channel(&loaded.channels, required_str(args, "channel")?)?;
            let target = bind_overwrite_target(
                loaded,
                members,
                required_str(args, "target_type")?,
                required_str(args, "target")?,
            )?;
            Ok(AdminAction::SetChannelOverwrite {
                channel_id: channel.id,
                target,
                allow: names_to_bits(args.get("allow"))?,
                deny: names_to_bits(args.get("deny"))?,
                clear: names_to_bits(args.get("clear"))?,
            })
        }
        AdminToolKind::DeleteThread => {
            let query = required_str(args, "thread")?;
            if let Ok(id) = query.trim().parse::<u64>() {
                return Ok(AdminAction::DeleteThread { thread_id: id });
            }
            let thread = super::policy::resolve_thread(threads, query)?;
            Ok(AdminAction::DeleteThread {
                thread_id: thread.id,
            })
        }
        AdminToolKind::DeleteChannel => {
            let channel =
                super::policy::resolve_channel(&loaded.channels, required_str(args, "channel")?)?;
            Ok(AdminAction::DeleteChannel {
                channel_id: channel.id,
            })
        }
        AdminToolKind::DeleteRole => {
            let role =
                super::policy::resolve_role(&loaded.guild.roles, required_str(args, "role")?)?;
            Ok(AdminAction::DeleteRole { role_id: role.id })
        }
        AdminToolKind::ListChannels | AdminToolKind::ListRoles | AdminToolKind::ListThreads => Err(
            PolicyError::Invalid("read tools do not propose writes".into()),
        ),
    }
}

fn required_str<'a>(args: &'a Value, name: &str) -> Result<&'a str, PolicyError> {
    args.get(name)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| PolicyError::Invalid(format!("{name} is required")))
}

fn optional_str<'a>(args: &'a Value, name: &str) -> Option<&'a str> {
    args.get(name).and_then(Value::as_str)
}

fn optional_query<'a>(args: &'a Value, name: &str) -> Result<Option<&'a str>, PolicyError> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(PolicyError::Invalid(format!(
            "{name} must be a channel id or unique name"
        ))),
    }
}

fn optional_bool(args: &Value, name: &str) -> Result<Option<bool>, PolicyError> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(v)) => Ok(Some(*v)),
        Some(_) => Err(PolicyError::Invalid(format!("{name} must be a boolean"))),
    }
}

fn optional_u16(args: &Value, name: &str) -> Result<Option<u16>, PolicyError> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_u64()
            .and_then(|v| u16::try_from(v).ok())
            .map(Some)
            .ok_or_else(|| PolicyError::Invalid(format!("{name} must be a position integer"))),
        Some(_) => Err(PolicyError::Invalid(format!(
            "{name} must be a position integer"
        ))),
    }
}

/// Action-first wording for Confirm-gated writes. Passive "must Confirm" text
/// led small models to ask in chat and skip the tool call.
const WRITE_ACTION_HINT: &str = "Call this tool immediately when the user asks to make this change. Husk automatically displays a Discord Confirm button before applying anything, so do not ask for confirmation in chat first.";

fn write_description(action: &str) -> String {
    format!("{action} {WRITE_ACTION_HINT}")
}

fn definition(kind: AdminToolKind) -> Value {
    let (description, properties, required): (String, Value, Value) = match kind {
        AdminToolKind::ListChannels => (
            "List this server's categories and channels, including permission overwrites. Read-only."
                .into(),
            json!({}),
            json!([]),
        ),
        AdminToolKind::ListRoles => ("List this server's roles. Read-only.".into(), json!({}), json!([])),
        AdminToolKind::ListThreads => (
            "List this server's public threads, including archived public threads. Optional parent_channel filters to one channel. Each row includes is_current_thread so the current conversation thread can be left alone. Read-only.".into(),
            json!({
                "parent_channel": {"type": "string", "description": "Optional parent channel id or unique name"}
            }),
            json!([]),
        ),
        AdminToolKind::CreateCategory => (
            write_description("Create a category."),
            json!({
                "name": {"type": "string", "description": "Category name"},
                "position": {"type": "integer", "description": "Optional position"}
            }),
            json!(["name"]),
        ),
        AdminToolKind::CreateChannel => (
            write_description("Create a text or voice channel."),
            json!({
                "name": {"type": "string"},
                "kind": {"type": "string", "enum": ["text", "voice"]},
                "parent": {"type": "string", "description": "Optional category id or unique name"},
                "topic": {"type": "string", "description": "Text channels only"}
            }),
            json!(["name", "kind"]),
        ),
        AdminToolKind::EditChannel => (
            write_description(
                "Edit a channel or category. Pass parent as null to clear the category. Moving a channel does not sync overwrites with the category.",
            ),
            json!({
                "channel": {"type": "string", "description": "Channel id or unique name"},
                "name": {"type": "string"},
                "topic": {"type": "string", "description": "Text channels only"},
                "parent": {"description": "Category id, unique name, or null to clear"},
                "position": {"type": "integer"}
            }),
            json!(["channel"]),
        ),
        AdminToolKind::CreateRole => (
            write_description("Create a role with no permission bits."),
            json!({
                "name": {"type": "string"},
                "color": {"type": "string", "description": "Hex color such as #5865F2"},
                "hoist": {"type": "boolean"},
                "mentionable": {"type": "boolean"}
            }),
            json!(["name"]),
        ),
        AdminToolKind::EditRole => (
            write_description(
                "Edit a role's name, color, hoist, or mentionable flag. Cannot edit @everyone or managed roles.",
            ),
            json!({
                "role": {"type": "string", "description": "Role id or unique name"},
                "name": {"type": "string"},
                "color": {"type": "string"},
                "hoist": {"type": "boolean"},
                "mentionable": {"type": "boolean"}
            }),
            json!(["role"]),
        ),
        AdminToolKind::SetChannelOverwrite => {
            let permission_list = json!({
                "type": "array",
                "items": {"type": "string", "enum": channel_permission_names()}
            });
            (
                write_description(
                    "Edit one role or member overwrite on a channel or category. allow, deny, and clear are lists of named channel permissions, never raw bitmasks. MANAGE_ROLES in a channel overwrite is Discord's Manage Permissions.",
                ),
                json!({
                    "channel": {"type": "string"},
                    "target_type": {"type": "string", "enum": ["role", "member"]},
                    "target": {"type": "string", "description": "Role or member id, or unique name"},
                    "allow": permission_list.clone(),
                    "deny": permission_list.clone(),
                    "clear": permission_list
                }),
                json!(["channel", "target_type", "target"]),
            )
        }
        AdminToolKind::DeleteThread => (
            write_description(
                "Delete a public thread. Pass the thread id or unique name. The current conversation thread cannot be deleted. Deletion is permanent.",
            ),
            json!({
                "thread": {"type": "string", "description": "Thread id or unique thread name"}
            }),
            json!(["thread"]),
        ),
        AdminToolKind::DeleteChannel => (
            write_description(
                "Delete a channel or category. Pass the channel id or unique name. The current channel and the parent of the current thread cannot be deleted. Deleting a category leaves child channels uncategorized. Deletion is permanent.",
            ),
            json!({
                "channel": {"type": "string", "description": "Channel or category id or unique name"}
            }),
            json!(["channel"]),
        ),
        AdminToolKind::DeleteRole => (
            write_description(
                "Delete a role. Pass the role id or unique name. Cannot delete @everyone, managed roles, or a role at or above your highest role or the bot's highest role.",
            ),
            json!({
                "role": {"type": "string", "description": "Role id or unique name"}
            }),
            json!(["role"]),
        ),
    };
    json!({
        "type": "function",
        "function": {
            "name": kind.name(),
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

pub async fn register_tools(
    tools: &mut crate::tools::ToolSet,
    cx: &ToolContext,
    store: std::sync::Arc<crate::integrations::IntegrationStore>,
    gateway: std::sync::Arc<dyn super::GuildAdmin>,
) {
    let deps = AdminDeps { gateway, store };
    for kind in AdminToolKind::ALL {
        let inner = std::sync::Arc::new(DiscordAdminTool {
            kind,
            deps: deps.clone(),
        });
        let show = inner.visible(cx).await;
        tools.push(std::sync::Arc::new(crate::tools::OfferedTool {
            inner,
            show,
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discord_admin::actions::{execute_confirmed, AdminPending, MemoryWriteLimit};
    use crate::discord_admin::gateway::{GuildAdmin, MemoryGuildAdmin};
    use crate::discord_admin::policy::{
        ChannelKind, ChannelSnapshot, GuildSnapshot, MemberSnapshot, OverwriteSnapshot,
        OverwriteTarget, RoleSnapshot, ThreadSnapshot,
    };
    use crate::integrations::IntegrationStore;
    use crate::perms::MapChannelView;
    use crate::tools::{PendingAction, ToolOutcome};
    use serenity::all::{ChannelId, GuildId, Permissions, UserId};
    use std::sync::Arc;

    fn role(id: u64, name: &str, position: u16, permissions: Permissions) -> RoleSnapshot {
        RoleSnapshot {
            id,
            name: name.into(),
            position,
            permissions,
            color: 0,
            hoist: false,
            mentionable: false,
            managed: false,
            tags_present: false,
        }
    }

    fn fixture() -> (Arc<MemoryGuildAdmin>, Arc<IntegrationStore>) {
        let guild = GuildSnapshot {
            id: 1,
            owner_id: 99,
            roles: vec![
                role(
                    1,
                    "@everyone",
                    0,
                    Permissions::VIEW_CHANNEL | Permissions::SEND_MESSAGES,
                ),
                role(
                    10,
                    "Mod",
                    5,
                    Permissions::MANAGE_CHANNELS
                        | Permissions::MANAGE_ROLES
                        | Permissions::MANAGE_THREADS
                        | Permissions::VIEW_CHANNEL,
                ),
                role(
                    12,
                    "Husk",
                    6,
                    Permissions::MANAGE_CHANNELS
                        | Permissions::MANAGE_ROLES
                        | Permissions::MANAGE_THREADS
                        | Permissions::VIEW_CHANNEL,
                ),
                role(13, "Admin", 8, Permissions::ADMINISTRATOR),
                {
                    let mut managed = role(14, "Bot Role", 1, Permissions::empty());
                    managed.managed = true;
                    managed
                },
                role(15, "Temp", 1, Permissions::empty()),
            ],
        };
        let members = vec![
            MemberSnapshot {
                id: 7,
                username: "ada".into(),
                nick: None,
                roles: vec![10],
            },
            MemberSnapshot {
                id: 2,
                username: "husk".into(),
                nick: None,
                roles: vec![12],
            },
            MemberSnapshot {
                id: 99,
                username: "owner".into(),
                nick: None,
                roles: vec![],
            },
        ];
        let channels = vec![
            ChannelSnapshot {
                id: 40,
                guild_id: 1,
                name: "Staff".into(),
                kind: ChannelKind::Category,
                parent_id: None,
                position: 0,
                topic: None,
                overwrites: vec![],
            },
            ChannelSnapshot {
                id: 50,
                guild_id: 1,
                name: "general".into(),
                kind: ChannelKind::Text,
                parent_id: Some(40),
                position: 1,
                topic: Some("hello".into()),
                overwrites: vec![OverwriteSnapshot {
                    target: OverwriteTarget::Role(1),
                    allow: Permissions::empty(),
                    deny: Permissions::empty(),
                }],
            },
            ChannelSnapshot {
                id: 51,
                guild_id: 1,
                name: "scratch".into(),
                kind: ChannelKind::Text,
                parent_id: Some(40),
                position: 2,
                topic: None,
                overwrites: vec![],
            },
            ChannelSnapshot {
                id: 52,
                guild_id: 1,
                name: "offtopic".into(),
                kind: ChannelKind::Text,
                parent_id: None,
                position: 3,
                topic: None,
                overwrites: vec![],
            },
        ];
        let threads = vec![
            ThreadSnapshot {
                id: 80,
                guild_id: 1,
                name: "chat".into(),
                parent_id: Some(50),
                archived: false,
                locked: false,
                private: false,
            },
            ThreadSnapshot {
                id: 81,
                guild_id: 1,
                name: "old-thread".into(),
                parent_id: Some(50),
                archived: false,
                locked: true,
                private: false,
            },
            ThreadSnapshot {
                id: 82,
                guild_id: 1,
                name: "archived-old".into(),
                parent_id: Some(50),
                archived: true,
                locked: false,
                private: false,
            },
            ThreadSnapshot {
                id: 83,
                guild_id: 1,
                name: "secret".into(),
                parent_id: Some(50),
                archived: false,
                locked: false,
                private: true,
            },
            ThreadSnapshot {
                id: 84,
                guild_id: 1,
                name: "other-parent".into(),
                parent_id: Some(52),
                archived: false,
                locked: false,
                private: false,
            },
        ];
        (
            Arc::new(MemoryGuildAdmin::new(guild, members, channels).with_threads(threads)),
            IntegrationStore::memory(),
        )
    }

    fn cx() -> ToolContext {
        ToolContext {
            http: reqwest::Client::new(),
            guild_id: Some(GuildId::new(1)),
            channel_id: ChannelId::new(50),
            perm_channel_id: ChannelId::new(50),
            invoker_id: UserId::new(7),
            invoker_perms: Permissions::all(),
            bot_perms: Permissions::all(),
            invoker_roles: vec![],
            bot_id: UserId::new(2),
            bot_roles: vec![],
            timed_out: false,
            private_thread: false,
            channels: Arc::new(MapChannelView { rows: vec![] }),
        }
    }

    fn tool(
        kind: AdminToolKind,
        gateway: Arc<MemoryGuildAdmin>,
        store: Arc<IntegrationStore>,
    ) -> DiscordAdminTool {
        DiscordAdminTool {
            kind,
            deps: AdminDeps { gateway, store },
        }
    }

    #[test]
    fn set_channel_overwrite_schema_enums_match_canonical_permission_names() {
        let schema = definition(AdminToolKind::SetChannelOverwrite);
        let properties = &schema["function"]["parameters"]["properties"];
        let canonical: Vec<String> = channel_permission_names()
            .into_iter()
            .map(str::to_string)
            .collect();
        assert!(
            !canonical.is_empty(),
            "canonical channel permission names must be non-empty"
        );
        for field in ["allow", "deny", "clear"] {
            let items = &properties[field];
            assert_eq!(items["type"], "array", "{field}");
            assert_eq!(items["items"]["type"], "string", "{field}");
            let enum_values: Vec<String> = items["items"]["enum"]
                .as_array()
                .unwrap_or_else(|| panic!("{field} items must carry an enum"))
                .iter()
                .map(|value| {
                    value
                        .as_str()
                        .unwrap_or_else(|| panic!("{field} enum values must be strings"))
                        .to_string()
                })
                .collect();
            assert_eq!(enum_values, canonical, "{field}");
            assert!(!enum_values.is_empty(), "{field} enum must be non-empty");
            for name in &enum_values {
                names_to_bits(Some(&json!([name]))).unwrap_or_else(|err| {
                    panic!(
                        "{field} enum name {name} failed names_to_bits: {}",
                        err.into_tool_text()
                    )
                });
            }
        }
    }

    #[test]
    fn write_tool_descriptions_tell_the_model_to_call_immediately() {
        for kind in AdminToolKind::ALL {
            let description = definition(kind)["function"]["description"]
                .as_str()
                .unwrap()
                .to_string();
            if kind.write() {
                assert!(
                    description.contains("Call this tool immediately"),
                    "{}: {description}",
                    kind.name()
                );
                assert!(
                    description.contains("Discord Confirm button"),
                    "{}: {description}",
                    kind.name()
                );
                assert!(
                    description.contains("do not ask for confirmation in chat first"),
                    "{}: {description}",
                    kind.name()
                );
                assert!(
                    !description.to_ascii_lowercase().contains("must confirm"),
                    "{} still uses passive Confirm wording: {description}",
                    kind.name()
                );
            } else {
                assert!(
                    !description.contains("Call this tool immediately"),
                    "{}: {description}",
                    kind.name()
                );
            }
        }
    }

    #[tokio::test]
    async fn disabled_tools_are_hidden_and_still_refused() {
        let (gateway, store) = fixture();
        let list = tool(AdminToolKind::ListChannels, gateway, store);
        let cx = cx();
        assert!(!list.visible(&cx).await);
        match list.call(&cx, json!({})).await {
            ToolOutcome::Result(text) => assert!(text.contains("not enabled"), "{text}"),
            ToolOutcome::NeedsConfirmation(_) => panic!("read asked for confirm"),
        }
    }

    #[tokio::test]
    async fn list_channels_labels_untrusted_output() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        let list = tool(AdminToolKind::ListChannels, gateway, store);
        match list.call(&cx(), json!({})).await {
            ToolOutcome::Result(text) => {
                assert!(text.contains("untrusted"), "{text}");
                assert!(text.contains("general"), "{text}");
            }
            ToolOutcome::NeedsConfirmation(_) => panic!("read asked for confirm"),
        }
    }

    #[tokio::test]
    async fn create_category_asks_for_confirm_then_applies() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        let create = tool(
            AdminToolKind::CreateCategory,
            gateway.clone(),
            store.clone(),
        );
        let pending = match create.call(&cx(), json!({"name": "Raids"})).await {
            ToolOutcome::NeedsConfirmation(PendingAction::DiscordAdmin(pending)) => pending,
            ToolOutcome::Result(text) => panic!("expected confirm, got {text}"),
            ToolOutcome::NeedsConfirmation(_) => panic!("expected discord admin confirm"),
        };
        assert!(pending.summary.contains("Raids"));
        assert!(!pending.summary.contains("<@"));
        let limit = MemoryWriteLimit::new(20);
        let msg = execute_confirmed(gateway.as_ref(), store.as_ref(), &limit, &pending, 2, 1)
            .await
            .unwrap();
        assert!(msg.contains("Raids"), "{msg}");
        assert!(gateway
            .snapshot_channels()
            .iter()
            .any(|c| c.name == "Raids" && c.kind == ChannelKind::Category));
    }

    #[tokio::test]
    async fn confirm_revalidates_opt_in_and_guild() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        let pending = AdminPending {
            invoker_id: 7,
            guild_id: 1,
            channel_id: 50,
            perm_channel_id: 50,
            summary: "Create category `Raids`.".into(),
            action: AdminAction::CreateCategory {
                name: "Raids".into(),
                position: None,
            },
        };
        let limit = MemoryWriteLimit::new(20);
        store.set_discord_admin(1, false).await.unwrap();
        let err = execute_confirmed(gateway.as_ref(), store.as_ref(), &limit, &pending, 2, 1)
            .await
            .unwrap_err();
        assert!(err.into_tool_text().contains("not enabled"));

        store.set_discord_admin(1, true).await.unwrap();
        let err = execute_confirmed(gateway.as_ref(), store.as_ref(), &limit, &pending, 2, 99)
            .await
            .unwrap_err();
        assert!(err.into_tool_text().contains("different server"));
    }

    #[tokio::test]
    async fn overwrite_confirm_merges_fresh_base_and_can_delete() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        gateway
            .put_overwrite(
                50,
                OverwriteTarget::Role(1),
                Permissions::VIEW_CHANNEL,
                Permissions::empty(),
                "setup",
            )
            .await
            .unwrap();
        let set = tool(
            AdminToolKind::SetChannelOverwrite,
            gateway.clone(),
            store.clone(),
        );
        let pending = match set
            .call(
                &cx(),
                json!({
                    "channel": "general",
                    "target_type": "role",
                    "target": "@everyone",
                    "deny": ["SEND_MESSAGES"]
                }),
            )
            .await
        {
            ToolOutcome::NeedsConfirmation(PendingAction::DiscordAdmin(pending)) => pending,
            ToolOutcome::Result(text) => panic!("expected confirm, got {text}"),
            ToolOutcome::NeedsConfirmation(_) => panic!("expected discord admin confirm"),
        };
        let limit = MemoryWriteLimit::new(20);
        execute_confirmed(gateway.as_ref(), store.as_ref(), &limit, &pending, 2, 1)
            .await
            .unwrap();
        let channel = gateway
            .snapshot_channels()
            .into_iter()
            .find(|c| c.id == 50)
            .unwrap();
        let overwrite = channel
            .overwrites
            .iter()
            .find(|row| row.target == OverwriteTarget::Role(1))
            .unwrap();
        assert!(overwrite.allow.contains(Permissions::VIEW_CHANNEL));
        assert!(overwrite.deny.contains(Permissions::SEND_MESSAGES));

        let pending = match set
            .call(
                &cx(),
                json!({
                    "channel": "50",
                    "target_type": "role",
                    "target": "1",
                    "clear": ["VIEW_CHANNEL", "SEND_MESSAGES"]
                }),
            )
            .await
        {
            ToolOutcome::NeedsConfirmation(PendingAction::DiscordAdmin(pending)) => pending,
            ToolOutcome::Result(text) => panic!("expected confirm, got {text}"),
            ToolOutcome::NeedsConfirmation(_) => panic!("expected discord admin confirm"),
        };
        execute_confirmed(gateway.as_ref(), store.as_ref(), &limit, &pending, 2, 1)
            .await
            .unwrap();
        let channel = gateway
            .snapshot_channels()
            .into_iter()
            .find(|c| c.id == 50)
            .unwrap();
        assert!(channel
            .overwrites
            .iter()
            .all(|row| row.target != OverwriteTarget::Role(1)));
    }

    #[tokio::test]
    async fn dm_and_private_thread_are_refused() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        let list = tool(AdminToolKind::ListRoles, gateway, store);
        let mut dm = cx();
        dm.guild_id = None;
        match list.call(&dm, json!({})).await {
            ToolOutcome::Result(text) => assert!(text.contains("DMs"), "{text}"),
            ToolOutcome::NeedsConfirmation(_) => panic!("dm asked for confirm"),
        }
        let mut private = cx();
        private.private_thread = true;
        match list.call(&private, json!({})).await {
            ToolOutcome::Result(text) => assert!(text.contains("private threads"), "{text}"),
            ToolOutcome::NeedsConfirmation(_) => panic!("private thread asked for confirm"),
        }
    }

    fn category_pending(name: &str) -> AdminPending {
        AdminPending {
            invoker_id: 7,
            guild_id: 1,
            channel_id: 50,
            perm_channel_id: 50,
            summary: format!("Create category `{name}`."),
            action: AdminAction::CreateCategory {
                name: name.into(),
                position: None,
            },
        }
    }

    fn thread_pending(thread_id: u64, name: &str) -> AdminPending {
        AdminPending {
            invoker_id: 7,
            guild_id: 1,
            channel_id: 50,
            perm_channel_id: 50,
            summary: format!("Delete thread `{name}` (`{thread_id}`)."),
            action: AdminAction::DeleteThread { thread_id },
        }
    }

    #[test]
    fn batch_summary_numbers_every_planned_action() {
        let one = category_pending("Raids");
        assert_eq!(
            crate::discord_admin::actions::format_batch_summary(std::slice::from_ref(&one)),
            "Create category `Raids`."
        );
        let many = [category_pending("Raids"), category_pending("Ops")];
        let summary = crate::discord_admin::actions::format_batch_summary(&many);
        assert_eq!(
            summary,
            "Confirm these server changes:\n1. Create category `Raids`.\n2. Create category `Ops`."
        );
        let batch = crate::discord_admin::AdminBatchPending::from_actions(many.to_vec()).unwrap();
        assert_eq!(batch.invoker_id, 7);
        assert_eq!(batch.summary, summary);
    }

    #[tokio::test]
    async fn single_action_confirm_still_applies() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        let pending = category_pending("Raids");
        let limit = MemoryWriteLimit::new(20);
        let msg = execute_confirmed(gateway.as_ref(), store.as_ref(), &limit, &pending, 2, 1)
            .await
            .unwrap();
        assert!(msg.contains("Raids"), "{msg}");
        assert!(!msg.contains("Applied 1"), "{msg}");
        assert!(gateway
            .snapshot_channels()
            .iter()
            .any(|c| c.name == "Raids" && c.kind == ChannelKind::Category));
    }

    #[tokio::test]
    async fn sequential_batch_applies_every_step() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        let actions = [category_pending("Raids"), category_pending("Ops")];
        let limit = MemoryWriteLimit::new(20);
        let msg = crate::discord_admin::execute_confirmed_batch(
            gateway.as_ref(),
            store.as_ref(),
            &limit,
            &actions,
            2,
            1,
        )
        .await
        .unwrap();
        assert!(msg.contains("Applied 2 server changes"), "{msg}");
        assert!(msg.contains("1. "), "{msg}");
        assert!(msg.contains("2. "), "{msg}");
        let names: Vec<_> = gateway
            .snapshot_channels()
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert!(names.iter().any(|n| n == "Raids"), "{names:?}");
        assert!(names.iter().any(|n| n == "Ops"), "{names:?}");
    }

    #[tokio::test]
    async fn mid_batch_failure_stops_and_reports_partial_progress() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        let actions = [
            category_pending("Raids"),
            AdminPending {
                invoker_id: 7,
                guild_id: 1,
                channel_id: 50,
                perm_channel_id: 50,
                summary: "Edit `missing`.".into(),
                action: AdminAction::EditChannel {
                    channel_id: 999,
                    name: Some("gone".into()),
                    topic: None,
                    parent: crate::discord_admin::actions::StoredParent::Unchanged,
                    position: None,
                },
            },
            category_pending("Ops"),
        ];
        let limit = MemoryWriteLimit::new(20);
        let msg = crate::discord_admin::execute_confirmed_batch(
            gateway.as_ref(),
            store.as_ref(),
            &limit,
            &actions,
            2,
            1,
        )
        .await
        .unwrap();
        assert!(msg.contains("Stopped after a failure"), "{msg}");
        assert!(msg.contains("Applied:"), "{msg}");
        assert!(msg.contains("Raids"), "{msg}");
        assert!(msg.contains("Failed step 2"), "{msg}");
        assert!(msg.contains("Not applied:"), "{msg}");
        assert!(msg.contains("Ops"), "{msg}");
        let names: Vec<_> = gateway
            .snapshot_channels()
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert!(names.iter().any(|n| n == "Raids"), "{names:?}");
        assert!(!names.iter().any(|n| n == "Ops"), "{names:?}");
    }

    #[tokio::test]
    async fn batch_rate_limit_rejects_the_whole_plan() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        let actions = [category_pending("Raids"), category_pending("Ops")];
        let limit = MemoryWriteLimit::new(1);
        let err = crate::discord_admin::execute_confirmed_batch(
            gateway.as_ref(),
            store.as_ref(),
            &limit,
            &actions,
            2,
            1,
        )
        .await
        .unwrap_err();
        assert!(err.into_tool_text().contains("write limit"));
        let names: Vec<_> = gateway
            .snapshot_channels()
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert!(
            !names.iter().any(|n| n == "Raids" || n == "Ops"),
            "{names:?}"
        );
    }

    #[tokio::test]
    async fn batch_confirm_rechecks_guild_and_opt_in() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        let actions = [category_pending("Raids"), category_pending("Ops")];
        let limit = MemoryWriteLimit::new(20);
        let err = crate::discord_admin::execute_confirmed_batch(
            gateway.as_ref(),
            store.as_ref(),
            &limit,
            &actions,
            2,
            99,
        )
        .await
        .unwrap_err();
        assert!(err.into_tool_text().contains("different server"));

        store.set_discord_admin(1, false).await.unwrap();
        let err = crate::discord_admin::execute_confirmed_batch(
            gateway.as_ref(),
            store.as_ref(),
            &limit,
            &actions,
            2,
            1,
        )
        .await
        .unwrap_err();
        assert!(err.into_tool_text().contains("not enabled"));
        assert!(gateway
            .snapshot_channels()
            .iter()
            .all(|c| c.name != "Raids" && c.name != "Ops"));
    }

    #[tokio::test]
    async fn batch_delete_threads_applies_every_step() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        let actions = [
            thread_pending(81, "old-thread"),
            thread_pending(82, "archived-old"),
        ];
        let limit = MemoryWriteLimit::new(20);
        let msg = crate::discord_admin::execute_confirmed_batch(
            gateway.as_ref(),
            store.as_ref(),
            &limit,
            &actions,
            2,
            1,
        )
        .await
        .unwrap();
        assert!(msg.contains("Applied 2 server changes"), "{msg}");
        let remaining: Vec<_> = gateway
            .snapshot_threads()
            .into_iter()
            .map(|thread| thread.id)
            .collect();
        assert!(!remaining.contains(&81), "{remaining:?}");
        assert!(!remaining.contains(&82), "{remaining:?}");
        assert!(remaining.contains(&80), "{remaining:?}");
    }

    fn thread_cx() -> ToolContext {
        let mut cx = cx();
        cx.channel_id = ChannelId::new(80);
        cx.perm_channel_id = ChannelId::new(50);
        cx
    }

    async fn confirm(
        gateway: &MemoryGuildAdmin,
        store: &IntegrationStore,
        pending: &crate::discord_admin::actions::AdminPending,
    ) -> String {
        let limit = MemoryWriteLimit::new(20);
        execute_confirmed(gateway, store, &limit, pending, 2, 1)
            .await
            .unwrap()
    }

    fn pending_of(outcome: ToolOutcome) -> crate::discord_admin::actions::AdminPending {
        match outcome {
            ToolOutcome::NeedsConfirmation(PendingAction::DiscordAdmin(pending)) => pending,
            ToolOutcome::Result(text) => panic!("expected confirm, got {text}"),
            ToolOutcome::NeedsConfirmation(_) => panic!("expected discord admin confirm"),
        }
    }

    fn result_text(outcome: ToolOutcome) -> String {
        match outcome {
            ToolOutcome::Result(text) => text,
            ToolOutcome::NeedsConfirmation(_) => panic!("expected a tool result"),
        }
    }

    #[tokio::test]
    async fn list_threads_labels_rows_and_marks_the_current_thread() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        let list = tool(AdminToolKind::ListThreads, gateway, store);
        let text = result_text(list.call(&thread_cx(), json!({})).await);
        assert!(text.contains("untrusted"), "{text}");
        assert!(text.contains("discord_list_threads"), "{text}");
        assert!(text.contains("old-thread"), "{text}");
        assert!(text.contains("archived-old"), "{text}");
        assert!(!text.contains("secret"), "{text}");
        assert!(
            text.contains("\"is_current_thread\":true")
                || text.contains("\"is_current_thread\": true"),
            "{text}"
        );
        assert!(text.contains("general"), "{text}");

        let filtered = result_text(
            list.call(&thread_cx(), json!({"parent_channel": "offtopic"}))
                .await,
        );
        assert!(filtered.contains("other-parent"), "{filtered}");
        assert!(!filtered.contains("old-thread"), "{filtered}");
    }

    #[tokio::test]
    async fn delete_thread_confirms_then_deletes_and_records_audit_reason() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        let delete = tool(AdminToolKind::DeleteThread, gateway.clone(), store.clone());
        let pending = pending_of(
            delete
                .call(&thread_cx(), json!({"thread": "old-thread"}))
                .await,
        );
        assert!(
            pending.summary.contains("old-thread"),
            "{}",
            pending.summary
        );
        assert!(pending.summary.contains("81"), "{}", pending.summary);
        assert!(pending.summary.contains("general"), "{}", pending.summary);
        assert!(
            pending.summary.to_ascii_lowercase().contains("permanent"),
            "{}",
            pending.summary
        );
        let msg = confirm(gateway.as_ref(), store.as_ref(), &pending).await;
        assert!(msg.contains("old-thread"), "{msg}");
        assert!(gateway
            .snapshot_threads()
            .iter()
            .all(|thread| thread.id != 81));
        let reason = gateway.last_reason().expect("audit reason");
        assert!(reason.contains("ada"), "{reason}");
        assert!(reason.contains("(7)"), "{reason}");
    }

    #[tokio::test]
    async fn delete_thread_refuses_the_current_thread() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        let delete = tool(AdminToolKind::DeleteThread, gateway, store);
        let text = result_text(delete.call(&thread_cx(), json!({"thread": "80"})).await);
        assert!(text.contains("current thread"), "{text}");
    }

    #[tokio::test]
    async fn delete_channel_refuses_current_and_parent_channels() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        let delete = tool(AdminToolKind::DeleteChannel, gateway, store);
        let text = result_text(
            delete
                .call(&thread_cx(), json!({"channel": "general"}))
                .await,
        );
        assert!(text.contains("current channel"), "{text}");
        let text = result_text(delete.call(&thread_cx(), json!({"channel": "80"})).await);
        assert!(
            text.contains("no channel") || text.contains("current"),
            "{text}"
        );
        let mut in_channel = cx();
        in_channel.channel_id = ChannelId::new(50);
        in_channel.perm_channel_id = ChannelId::new(50);
        let text = result_text(delete.call(&in_channel, json!({"channel": "50"})).await);
        assert!(text.contains("current channel"), "{text}");
    }

    #[tokio::test]
    async fn delete_category_summary_notes_uncategorized_children() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        let delete = tool(AdminToolKind::DeleteChannel, gateway.clone(), store.clone());
        let pending = pending_of(delete.call(&cx(), json!({"channel": "Staff"})).await);
        assert!(
            pending.summary.contains("uncategorized"),
            "{}",
            pending.summary
        );
        confirm(gateway.as_ref(), store.as_ref(), &pending).await;
        let channels = gateway.snapshot_channels();
        assert!(channels.iter().all(|channel| channel.id != 40));
        let general = channels.iter().find(|channel| channel.id == 50).unwrap();
        assert_eq!(general.parent_id, None);
    }

    #[tokio::test]
    async fn delete_channel_confirms_then_deletes_scratch() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        let delete = tool(AdminToolKind::DeleteChannel, gateway.clone(), store.clone());
        let pending = pending_of(delete.call(&cx(), json!({"channel": "scratch"})).await);
        assert!(pending.summary.contains("scratch"), "{}", pending.summary);
        confirm(gateway.as_ref(), store.as_ref(), &pending).await;
        assert!(gateway
            .snapshot_channels()
            .iter()
            .all(|channel| channel.id != 51));
    }

    #[tokio::test]
    async fn delete_role_refuses_everyone_managed_and_hierarchy() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        let delete = tool(AdminToolKind::DeleteRole, gateway, store);
        let text = result_text(delete.call(&cx(), json!({"role": "@everyone"})).await);
        assert!(text.contains("@everyone"), "{text}");
        let text = result_text(delete.call(&cx(), json!({"role": "Bot Role"})).await);
        assert!(text.contains("managed"), "{text}");
        let text = result_text(delete.call(&cx(), json!({"role": "Husk"})).await);
        assert!(
            text.contains("highest role") || text.contains("above"),
            "{text}"
        );
        let text = result_text(delete.call(&cx(), json!({"role": "Admin"})).await);
        assert!(
            text.contains("highest role") || text.contains("above"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn delete_role_confirms_then_deletes_temp() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        let delete = tool(AdminToolKind::DeleteRole, gateway.clone(), store.clone());
        let pending = pending_of(delete.call(&cx(), json!({"role": "Temp"})).await);
        assert!(pending.summary.contains("Temp"), "{}", pending.summary);
        confirm(gateway.as_ref(), store.as_ref(), &pending).await;
        assert!(gateway.snapshot_roles().iter().all(|role| role.id != 15));
        let reason = gateway.last_reason().expect("audit reason");
        assert!(reason.contains("(7)"), "{reason}");
    }

    fn weak_fixture(
        invoker_perms: Permissions,
        bot_perms: Permissions,
    ) -> (Arc<MemoryGuildAdmin>, Arc<IntegrationStore>) {
        let guild = GuildSnapshot {
            id: 1,
            owner_id: 99,
            roles: vec![
                role(
                    1,
                    "@everyone",
                    0,
                    Permissions::VIEW_CHANNEL | Permissions::SEND_MESSAGES,
                ),
                role(10, "Mod", 5, invoker_perms | Permissions::VIEW_CHANNEL),
                role(12, "Husk", 6, bot_perms | Permissions::VIEW_CHANNEL),
            ],
        };
        let members = vec![
            MemberSnapshot {
                id: 7,
                username: "ada".into(),
                nick: None,
                roles: vec![10],
            },
            MemberSnapshot {
                id: 2,
                username: "husk".into(),
                nick: None,
                roles: vec![12],
            },
        ];
        let channels = vec![
            ChannelSnapshot {
                id: 50,
                guild_id: 1,
                name: "general".into(),
                kind: ChannelKind::Text,
                parent_id: None,
                position: 0,
                topic: None,
                overwrites: vec![],
            },
            ChannelSnapshot {
                id: 51,
                guild_id: 1,
                name: "scratch".into(),
                kind: ChannelKind::Text,
                parent_id: None,
                position: 1,
                topic: None,
                overwrites: vec![],
            },
        ];
        let threads = vec![ThreadSnapshot {
            id: 81,
            guild_id: 1,
            name: "old-thread".into(),
            parent_id: Some(50),
            archived: false,
            locked: false,
            private: false,
        }];
        (
            Arc::new(MemoryGuildAdmin::new(guild, members, channels).with_threads(threads)),
            IntegrationStore::memory(),
        )
    }

    #[tokio::test]
    async fn missing_manage_bits_refuse_deletes_on_fresh_http_check() {
        let (gateway, store) = weak_fixture(
            Permissions::MANAGE_CHANNELS | Permissions::MANAGE_ROLES,
            Permissions::MANAGE_CHANNELS | Permissions::MANAGE_ROLES | Permissions::MANAGE_THREADS,
        );
        store.set_discord_admin(1, true).await.unwrap();
        let delete = tool(AdminToolKind::DeleteThread, gateway, store);
        let mut cx = cx();
        cx.invoker_perms = Permissions::all();
        cx.bot_perms = Permissions::all();
        let text = result_text(delete.call(&cx, json!({"thread": "old-thread"})).await);
        assert!(text.contains("Manage Threads"), "{text}");

        let (gateway, store) = weak_fixture(
            Permissions::MANAGE_THREADS | Permissions::MANAGE_ROLES,
            Permissions::MANAGE_THREADS | Permissions::MANAGE_ROLES | Permissions::MANAGE_CHANNELS,
        );
        store.set_discord_admin(1, true).await.unwrap();
        let delete = tool(AdminToolKind::DeleteChannel, gateway, store);
        let text = result_text(delete.call(&cx, json!({"channel": "scratch"})).await);
        assert!(text.contains("Manage Channels"), "{text}");

        let (gateway, store) = weak_fixture(
            Permissions::MANAGE_THREADS | Permissions::MANAGE_CHANNELS,
            Permissions::MANAGE_THREADS | Permissions::MANAGE_CHANNELS | Permissions::MANAGE_ROLES,
        );
        store.set_discord_admin(1, true).await.unwrap();
        let delete = tool(AdminToolKind::DeleteRole, gateway, store);
        let text = result_text(delete.call(&cx, json!({"role": "Mod"})).await);
        assert!(text.contains("Manage Roles"), "{text}");

        let (gateway, store) = weak_fixture(
            Permissions::MANAGE_THREADS | Permissions::MANAGE_CHANNELS | Permissions::MANAGE_ROLES,
            Permissions::MANAGE_CHANNELS | Permissions::MANAGE_ROLES,
        );
        store.set_discord_admin(1, true).await.unwrap();
        let delete = tool(AdminToolKind::DeleteThread, gateway, store);
        let text = result_text(delete.call(&cx, json!({"thread": "old-thread"})).await);
        assert!(text.contains("Manage Threads"), "{text}");
        assert!(text.contains("bot"), "{text}");
    }

    #[tokio::test]
    async fn confirm_rechecks_current_thread_guard() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        let pending = AdminPending {
            invoker_id: 7,
            guild_id: 1,
            channel_id: 81,
            perm_channel_id: 50,
            summary: "Delete thread `old-thread`.".into(),
            action: AdminAction::DeleteThread { thread_id: 81 },
        };
        let limit = MemoryWriteLimit::new(20);
        let err = execute_confirmed(gateway.as_ref(), store.as_ref(), &limit, &pending, 2, 1)
            .await
            .unwrap_err();
        assert!(err.into_tool_text().contains("current thread"));
        assert!(gateway
            .snapshot_threads()
            .iter()
            .any(|thread| thread.id == 81));
    }
}

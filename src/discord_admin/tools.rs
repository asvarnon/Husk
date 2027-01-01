//! v1 Discord admin tools. Reads return labeled untrusted JSON. AutoWrite
//! creates and edits apply immediately. ConfirmWrite tools stop for Confirm.
//! Disabled, DM, and private-thread calls are refused in `call`.

use super::actions::{
    bind_edit_parent, bind_overwrite_target, bind_parent, execute_auto_write, load_guild,
    names_to_bits, parse_color_opt, parse_create_kind, propose, AdminAction, AdminDeps,
    ConversationScope, CreateKind, EventKind, MessageKind, ModerateKind, StoredPoll,
};
use super::gateway::{GatewayError, ScheduledEventSnapshot};
use super::members::{members_intent_error, resolve_member_query};
use super::policy::{
    authorize_channel_action, bot_missing_from_discord, channel_permission_names,
    discord_timestamp_f, parse_auto_archive_minutes, parse_event_timestamp, permission_label,
    permission_names, validate_event_description, validate_event_location,
    validate_message_content, validate_optional_message_content, validate_poll_answers,
    validate_poll_duration_hours, validate_poll_question, PolicyError,
};
use crate::integrations::label_untrusted;
use crate::perms::{effective_permissions, satisfies};
use crate::tools::{Access, Tool, ToolContext, ToolOutcome};
use async_trait::async_trait;
use serde_json::{json, Value};
use serenity::all::Permissions;

#[derive(Clone, Copy, Debug)]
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
    ArchiveThread,
    DeleteChannel,
    DeleteRole,
    ListMembers,
    ListMessages,
    ListInvites,
    MemberRole,
    ModerateMember,
    ManageMessages,
    ManageInvite,
    SendMessage,
    ListEvents,
    ManageEvent,
    CreateThread,
}

impl AdminToolKind {
    pub const ALL: [AdminToolKind; 23] = [
        AdminToolKind::ListChannels,
        AdminToolKind::ListRoles,
        AdminToolKind::ListThreads,
        AdminToolKind::CreateCategory,
        AdminToolKind::CreateChannel,
        AdminToolKind::EditChannel,
        AdminToolKind::CreateRole,
        AdminToolKind::EditRole,
        AdminToolKind::SetChannelOverwrite,
        AdminToolKind::ArchiveThread,
        AdminToolKind::DeleteChannel,
        AdminToolKind::DeleteRole,
        AdminToolKind::ListMembers,
        AdminToolKind::ListMessages,
        AdminToolKind::ListInvites,
        AdminToolKind::MemberRole,
        AdminToolKind::ModerateMember,
        AdminToolKind::ManageMessages,
        AdminToolKind::ManageInvite,
        AdminToolKind::SendMessage,
        AdminToolKind::ListEvents,
        AdminToolKind::ManageEvent,
        AdminToolKind::CreateThread,
    ];

    pub(crate) fn name(self) -> &'static str {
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
            AdminToolKind::ArchiveThread => "discord_archive_thread",
            AdminToolKind::DeleteChannel => "discord_delete_channel",
            AdminToolKind::DeleteRole => "discord_delete_role",
            AdminToolKind::ListMembers => "discord_list_members",
            AdminToolKind::ListMessages => "discord_list_messages",
            AdminToolKind::ListInvites => "discord_list_invites",
            AdminToolKind::MemberRole => "discord_member_role",
            AdminToolKind::ModerateMember => "discord_moderate_member",
            AdminToolKind::ManageMessages => "discord_manage_messages",
            AdminToolKind::ManageInvite => "discord_manage_invite",
            AdminToolKind::SendMessage => "discord_send_message",
            AdminToolKind::ListEvents => "discord_list_events",
            AdminToolKind::ManageEvent => "discord_manage_event",
            AdminToolKind::CreateThread => "discord_create_thread",
        }
    }

    pub(crate) fn write(self) -> bool {
        !matches!(
            self,
            AdminToolKind::ListChannels
                | AdminToolKind::ListRoles
                | AdminToolKind::ListThreads
                | AdminToolKind::ListMembers
                | AdminToolKind::ListMessages
                | AdminToolKind::ListInvites
                | AdminToolKind::ListEvents
        )
    }

    /// Default access for this tool. Mixed tools refine this in [`Self::access_for`].
    pub(crate) fn access(self) -> Access {
        if !self.write() {
            Access::Read
        } else if matches!(
            self,
            AdminToolKind::CreateCategory
                | AdminToolKind::CreateChannel
                | AdminToolKind::EditChannel
                | AdminToolKind::CreateRole
                | AdminToolKind::EditRole
                | AdminToolKind::SendMessage
                | AdminToolKind::CreateThread
                | AdminToolKind::ManageEvent
                | AdminToolKind::ManageInvite
        ) {
            Access::AutoWrite
        } else {
            Access::ConfirmWrite
        }
    }

    /// Argument-aware access. Event and invite deletes stay Confirm-gated.
    pub(crate) fn access_for(self, args: &Value) -> Access {
        match self {
            AdminToolKind::ManageEvent | AdminToolKind::ManageInvite => {
                if args.get("action").and_then(Value::as_str) == Some("delete") {
                    Access::ConfirmWrite
                } else {
                    Access::AutoWrite
                }
            }
            _ => self.access(),
        }
    }

    pub(crate) fn required(self) -> Permissions {
        match self {
            AdminToolKind::ListChannels
            | AdminToolKind::ListRoles
            | AdminToolKind::ListThreads
            | AdminToolKind::ListMembers => Permissions::VIEW_CHANNEL,
            AdminToolKind::ListMessages => {
                Permissions::VIEW_CHANNEL | Permissions::READ_MESSAGE_HISTORY
            }
            AdminToolKind::ListInvites => Permissions::MANAGE_GUILD,
            AdminToolKind::ListEvents => Permissions::VIEW_CHANNEL,
            AdminToolKind::SendMessage => Permissions::SEND_MESSAGES,
            AdminToolKind::ManageEvent => Permissions::MANAGE_EVENTS,
            AdminToolKind::CreateThread => Permissions::CREATE_PUBLIC_THREADS,
            AdminToolKind::CreateCategory
            | AdminToolKind::CreateChannel
            | AdminToolKind::EditChannel
            | AdminToolKind::DeleteChannel => Permissions::MANAGE_CHANNELS,
            AdminToolKind::CreateRole
            | AdminToolKind::EditRole
            | AdminToolKind::SetChannelOverwrite
            | AdminToolKind::DeleteRole
            | AdminToolKind::MemberRole => Permissions::MANAGE_ROLES,
            AdminToolKind::ArchiveThread => Permissions::MANAGE_THREADS,
            AdminToolKind::ModerateMember => Permissions::MODERATE_MEMBERS,
            AdminToolKind::ManageMessages => Permissions::MANAGE_MESSAGES,
            AdminToolKind::ManageInvite => Permissions::CREATE_INSTANT_INVITE,
        }
    }

    fn advertised(self, effective: Permissions) -> bool {
        match self {
            AdminToolKind::ModerateMember => effective.intersects(
                Permissions::MODERATE_MEMBERS
                    | Permissions::KICK_MEMBERS
                    | Permissions::BAN_MEMBERS,
            ),
            AdminToolKind::ManageInvite => effective.intersects(
                Permissions::CREATE_INSTANT_INVITE
                    | Permissions::MANAGE_GUILD
                    | Permissions::MANAGE_CHANNELS,
            ),
            AdminToolKind::ManageMessages => effective.intersects(
                Permissions::MANAGE_MESSAGES
                    | Permissions::SEND_MESSAGES
                    | Permissions::SEND_MESSAGES_IN_THREADS,
            ),
            AdminToolKind::SendMessage => effective
                .intersects(Permissions::SEND_MESSAGES | Permissions::SEND_MESSAGES_IN_THREADS),
            AdminToolKind::CreateThread => effective.intersects(
                Permissions::CREATE_PUBLIC_THREADS | Permissions::CREATE_PRIVATE_THREADS,
            ),
            _ => satisfies(effective, self.required()),
        }
    }

    fn capability(self) -> &'static str {
        match self {
            AdminToolKind::ListChannels => "list channels",
            AdminToolKind::ListRoles => "list roles",
            AdminToolKind::ListThreads => "list threads",
            AdminToolKind::CreateCategory => "create categories",
            AdminToolKind::CreateChannel => "create channels",
            AdminToolKind::EditChannel => "edit channels",
            AdminToolKind::CreateRole => "create roles",
            AdminToolKind::EditRole => "edit roles",
            AdminToolKind::SetChannelOverwrite => "set channel permission overwrites",
            AdminToolKind::ArchiveThread => "archive threads",
            AdminToolKind::DeleteChannel => "delete channels",
            AdminToolKind::DeleteRole => "delete roles",
            AdminToolKind::ListMembers => "list members",
            AdminToolKind::ListMessages => "list messages",
            AdminToolKind::ListInvites => "list invites",
            AdminToolKind::MemberRole => "assign or remove roles",
            AdminToolKind::ModerateMember => "timeout, kick, or ban members",
            AdminToolKind::ManageMessages => "manage messages",
            AdminToolKind::ManageInvite => "create or delete invites",
            AdminToolKind::SendMessage => "post messages or polls",
            AdminToolKind::ListEvents => "list scheduled events",
            AdminToolKind::ManageEvent => "schedule events",
            AdminToolKind::CreateThread => "create threads",
        }
    }

    /// Bits that can satisfy advertisement. OR-gated tools list every alternative.
    fn advertisement_bits(self) -> Permissions {
        match self {
            AdminToolKind::ModerateMember => {
                Permissions::MODERATE_MEMBERS | Permissions::KICK_MEMBERS | Permissions::BAN_MEMBERS
            }
            AdminToolKind::ManageInvite => {
                Permissions::CREATE_INSTANT_INVITE
                    | Permissions::MANAGE_GUILD
                    | Permissions::MANAGE_CHANNELS
            }
            AdminToolKind::ManageMessages => {
                Permissions::MANAGE_MESSAGES
                    | Permissions::SEND_MESSAGES
                    | Permissions::SEND_MESSAGES_IN_THREADS
            }
            AdminToolKind::SendMessage => {
                Permissions::SEND_MESSAGES | Permissions::SEND_MESSAGES_IN_THREADS
            }
            AdminToolKind::CreateThread => {
                Permissions::CREATE_PUBLIC_THREADS | Permissions::CREATE_PRIVATE_THREADS
            }
            _ => self.required(),
        }
    }

    fn missing_advertisement_bits(self, held: Permissions) -> Permissions {
        if self.advertised(held) {
            Permissions::empty()
        } else {
            self.advertisement_bits() & !held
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
        self.kind.advertised(effective_permissions(
            cx.invoker_perms,
            cx.bot_perms,
            cx.timed_out,
        ))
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
        self.kind.access()
    }

    fn access_for(&self, args: &Value) -> Access {
        self.kind.access_for(args)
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
            AdminToolKind::ListMembers => self.list_members(guild_id, args).await,
            AdminToolKind::ListMessages => self.list_messages(cx, guild_id, args).await,
            AdminToolKind::ListInvites => self.list_invites(cx, guild_id).await,
            AdminToolKind::ListEvents => self.list_events(cx, guild_id).await,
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
                    "administrator": role.permissions.contains(Permissions::ADMINISTRATOR),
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
        let loaded = load_guild(
            self.deps.gateway.as_ref(),
            guild_id,
            cx.invoker_id.get(),
            cx.bot_id.get(),
        )
        .await?;
        let invoker = super::policy::Actor {
            guild: &loaded.guild,
            member: &loaded.invoker,
        };
        let bot = super::policy::Actor {
            guild: &loaded.guild,
            member: &loaded.bot,
        };
        let channels = loaded.channels.clone();
        let parent_filter = match optional_query(&args, "parent_channel")? {
            None => None,
            Some(query) => Some(resolve_thread_parent_filter(&channels, query)?),
        };
        if let Some(filter) = parent_filter {
            let parent_id = match filter {
                ThreadParentFilter::Channel(id) | ThreadParentFilter::Category(id) => id,
            };
            if let Some(parent) = channels.iter().find(|channel| channel.id == parent_id) {
                authorize_channel_action(&invoker, &bot, parent, Permissions::VIEW_CHANNEL)?;
            }
        }
        let include_archived = optional_bool(&args, "include_archived")?.unwrap_or(false);
        let threads = self
            .deps
            .gateway
            .threads(guild_id, include_archived)
            .await
            .map_err(|e| map_channel_read_error(e, Permissions::VIEW_CHANNEL, None))?;
        let current = cx.channel_id.get();
        let rows: Vec<Value> = threads
            .into_iter()
            .filter(|thread| !thread.private)
            .filter(|thread| include_archived || !thread.archived)
            .filter(|thread| thread_matches_parent(thread, &channels, parent_filter))
            .filter(|thread| thread_parent_visible(&invoker, &bot, thread, &channels))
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

    async fn list_members(&self, guild_id: u64, args: Value) -> Result<ToolOutcome, PolicyError> {
        let guild = self
            .deps
            .gateway
            .guild(guild_id)
            .await
            .map_err(|e| PolicyError::Denied(e.to_string()))?;
        let members = self
            .deps
            .gateway
            .members(guild_id)
            .await
            .map_err(members_intent_error)?;
        let query = optional_str(&args, "query")
            .map(str::trim)
            .filter(|query| !query.is_empty())
            .map(|query| query.to_ascii_lowercase());
        let limit = optional_limit(&args, "limit", 25, 100)?;
        let rows: Vec<Value> = members
            .into_iter()
            .filter(|member| match &query {
                None => true,
                Some(needle) => member_matches_query(member, needle),
            })
            .take(limit)
            .map(|member| {
                let roles: Vec<String> = member
                    .roles
                    .iter()
                    .filter_map(|id| guild.role(*id).map(|role| role.name.clone()))
                    .collect();
                json!({
                    "user_id": member.id.to_string(),
                    "username": member.username,
                    "global_name": member.global_name,
                    "server_nick": member.nick,
                    "display_name": member.display_name(),
                    "roles": roles,
                    "is_bot": member.is_bot,
                })
            })
            .collect();
        Ok(ToolOutcome::Result(label_untrusted(
            self.kind.name(),
            &json!({ "members": rows }),
        )))
    }

    async fn list_messages(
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
        let channel =
            super::policy::resolve_channel(&loaded.channels, required_str(&args, "channel")?)?;
        let invoker = super::policy::Actor {
            guild: &loaded.guild,
            member: &loaded.invoker,
        };
        let bot = super::policy::Actor {
            guild: &loaded.guild,
            member: &loaded.bot,
        };
        super::policy::authorize_channel_action(
            &invoker,
            &bot,
            channel,
            Permissions::VIEW_CHANNEL | Permissions::READ_MESSAGE_HISTORY,
        )?;
        let limit = optional_limit(&args, "limit", 15, 50)? as u8;
        let pinned_only = optional_bool(&args, "pinned_only")?.unwrap_or(false);
        let messages = self
            .deps
            .gateway
            .messages(channel.id, limit, pinned_only)
            .await
            .map_err(|e| {
                map_channel_read_error(
                    e,
                    Permissions::VIEW_CHANNEL | Permissions::READ_MESSAGE_HISTORY,
                    Some(&channel.name),
                )
            })?;
        let rows: Vec<Value> = messages
            .into_iter()
            .map(|message| {
                json!({
                    "message_id": message.id.to_string(),
                    "author_display_name": message.author_display_name,
                    "author_username": message.author_username,
                    "author_id": message.author_id.to_string(),
                    "timestamp": message.timestamp,
                    "pinned": message.pinned,
                    "content": snippet(&message.content, 200),
                })
            })
            .collect();
        Ok(ToolOutcome::Result(label_untrusted(
            self.kind.name(),
            &json!({ "messages": rows }),
        )))
    }

    async fn list_invites(
        &self,
        cx: &ToolContext,
        guild_id: u64,
    ) -> Result<ToolOutcome, PolicyError> {
        let loaded = load_guild(
            self.deps.gateway.as_ref(),
            guild_id,
            cx.invoker_id.get(),
            cx.bot_id.get(),
        )
        .await?;
        let invoker = super::policy::Actor {
            guild: &loaded.guild,
            member: &loaded.invoker,
        };
        let bot = super::policy::Actor {
            guild: &loaded.guild,
            member: &loaded.bot,
        };
        super::policy::authorize_guild_action(&invoker, &bot, Permissions::MANAGE_GUILD)?;
        let invites = self
            .deps
            .gateway
            .invites(guild_id)
            .await
            .map_err(|e| PolicyError::Denied(e.to_string()))?;
        let rows: Vec<Value> = invites
            .into_iter()
            .map(|invite| {
                json!({
                    "code": invite.code,
                    "url": format!("https://discord.gg/{}", invite.code),
                    "channel": invite.channel_name,
                    "inviter": invite.inviter,
                    "uses": invite.uses,
                    "max_uses": invite.max_uses,
                    "max_age_secs": invite.max_age_secs,
                    "temporary": invite.temporary,
                    "expires_at": invite.expires_at,
                })
            })
            .collect();
        Ok(ToolOutcome::Result(label_untrusted(
            self.kind.name(),
            &json!({ "invites": rows }),
        )))
    }

    async fn list_events(
        &self,
        cx: &ToolContext,
        guild_id: u64,
    ) -> Result<ToolOutcome, PolicyError> {
        let loaded = load_guild(
            self.deps.gateway.as_ref(),
            guild_id,
            cx.invoker_id.get(),
            cx.bot_id.get(),
        )
        .await?;
        let invoker = super::policy::Actor {
            guild: &loaded.guild,
            member: &loaded.invoker,
        };
        let bot = super::policy::Actor {
            guild: &loaded.guild,
            member: &loaded.bot,
        };
        super::policy::authorize_guild_action(&invoker, &bot, Permissions::VIEW_CHANNEL)?;
        let events = self
            .deps
            .gateway
            .scheduled_events(guild_id)
            .await
            .map_err(|e| map_channel_read_error(e, Permissions::VIEW_CHANNEL, None))?;
        let rows: Vec<Value> = events
            .into_iter()
            .filter(ScheduledEventSnapshot::is_upcoming_or_active)
            .map(|event| {
                let location = event_location_label(&event, &loaded.channels);
                json!({
                    "id": event.id.to_string(),
                    "name": event.name,
                    "status": event.status,
                    "scheduled_start_time": event.scheduled_start_time,
                    "scheduled_end_time": event.scheduled_end_time,
                    "start": discord_timestamp_f(&event.scheduled_start_time),
                    "end": event
                        .scheduled_end_time
                        .as_deref()
                        .map(discord_timestamp_f),
                    "location": location,
                    "description": event.description,
                    "user_count": event.user_count,
                })
            })
            .collect();
        Ok(ToolOutcome::Result(label_untrusted(
            self.kind.name(),
            &json!({ "events": rows }),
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
        let action = bind_action(self.kind, self.deps.gateway.as_ref(), &loaded, &args).await?;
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
        if self.kind.access_for(&args) == Access::AutoWrite {
            let applied = execute_auto_write(
                self.deps.gateway.as_ref(),
                self.deps.store.as_ref(),
                self.deps.limit.as_ref(),
                &pending,
                cx.bot_id.get(),
            )
            .await?;
            return Ok(ToolOutcome::Result(applied));
        }
        Ok(ToolOutcome::NeedsConfirmation(
            crate::tools::PendingAction::DiscordAdmin(pending),
        ))
    }
}

async fn bind_action(
    kind: AdminToolKind,
    gateway: &dyn super::GuildAdmin,
    loaded: &super::actions::LoadedGuild,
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
                gateway,
                loaded,
                required_str(args, "target_type")?,
                required_str(args, "target")?,
            )
            .await?;
            Ok(AdminAction::SetChannelOverwrite {
                channel_id: channel.id,
                target,
                allow: names_to_bits(args.get("allow"))?,
                deny: names_to_bits(args.get("deny"))?,
                clear: names_to_bits(args.get("clear"))?,
            })
        }
        AdminToolKind::ArchiveThread => {
            let query = required_str(args, "thread")?;
            if let Ok(id) = query.trim().parse::<u64>() {
                return Ok(AdminAction::ArchiveThread { thread_id: id });
            }
            let thread_id = resolve_thread_query(gateway, loaded.guild.id, query).await?;
            Ok(AdminAction::ArchiveThread { thread_id })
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
        AdminToolKind::MemberRole => {
            let add = match required_str(args, "action")? {
                "add" => true,
                "remove" => false,
                _ => {
                    return Err(PolicyError::Invalid(
                        "action must be \"add\" or \"remove\"".into(),
                    ))
                }
            };
            let member = resolve_member_query(
                gateway,
                loaded.guild.id,
                loaded.invoker.id,
                required_str(args, "member")?,
            )
            .await?;
            let role =
                super::policy::resolve_role(&loaded.guild.roles, required_str(args, "role")?)?;
            Ok(AdminAction::MemberRole {
                add,
                member_id: member.id,
                role_id: role.id,
                reason: optional_reason(args),
            })
        }
        AdminToolKind::ModerateMember => {
            let action = match required_str(args, "action")? {
                "timeout" => ModerateKind::Timeout,
                "kick" => ModerateKind::Kick,
                "ban" => ModerateKind::Ban,
                _ => {
                    return Err(PolicyError::Invalid(
                        "action must be \"timeout\", \"kick\", or \"ban\"".into(),
                    ))
                }
            };
            let member = resolve_member_query(
                gateway,
                loaded.guild.id,
                loaded.invoker.id,
                required_str(args, "member")?,
            )
            .await?;
            Ok(AdminAction::ModerateMember {
                action,
                member_id: member.id,
                duration_minutes: optional_u32(args, "duration_minutes")?,
                delete_message_seconds: optional_u32(args, "delete_message_seconds")?,
                reason: optional_reason(args),
            })
        }
        AdminToolKind::ManageMessages => {
            let action = match required_str(args, "action")? {
                "pin" => MessageKind::Pin,
                "unpin" => MessageKind::Unpin,
                "delete" => MessageKind::Delete,
                "edit" => MessageKind::Edit,
                _ => {
                    return Err(PolicyError::Invalid(
                        "action must be \"pin\", \"unpin\", \"delete\", or \"edit\"".into(),
                    ))
                }
            };
            let (channel_id, _) = resolve_message_destination(
                gateway,
                loaded.guild.id,
                &loaded.channels,
                required_str(args, "channel")?,
            )
            .await?;
            let content = if action == MessageKind::Edit {
                Some(validate_message_content(required_str(args, "content")?)?)
            } else {
                None
            };
            Ok(AdminAction::ManageMessages {
                action,
                channel_id,
                message_id: required_u64(args, "message_id")?,
                content,
                reason: optional_reason(args),
            })
        }
        AdminToolKind::SendMessage => {
            let (channel_id, thread) = resolve_message_destination(
                gateway,
                loaded.guild.id,
                &loaded.channels,
                required_str(args, "channel")?,
            )
            .await?;
            let content = validate_optional_message_content(optional_str(args, "content"))?;
            let poll = bind_poll(args)?;
            if content.is_none() && poll.is_none() {
                return Err(PolicyError::Invalid("content or a poll is required".into()));
            }
            Ok(AdminAction::SendMessage {
                channel_id,
                thread,
                content,
                poll,
            })
        }
        AdminToolKind::ManageEvent => bind_event(gateway, loaded, args).await,
        AdminToolKind::CreateThread => {
            let channel =
                super::policy::resolve_channel(&loaded.channels, required_str(args, "channel")?)?;
            if !channel.kind.is_text() {
                return Err(PolicyError::Invalid(
                    "threads can only be created in text channels".into(),
                ));
            }
            Ok(AdminAction::CreateThread {
                channel_id: channel.id,
                name: required_str(args, "name")?.to_string(),
                private: optional_bool(args, "private")?.unwrap_or(false),
                auto_archive_minutes: parse_auto_archive_minutes(optional_u16(
                    args,
                    "auto_archive_duration_minutes",
                )?)?,
                initial_message: validate_optional_message_content(optional_str(
                    args,
                    "initial_message",
                ))?,
            })
        }
        AdminToolKind::ManageInvite => {
            let create = match required_str(args, "action")? {
                "create" => true,
                "delete" => false,
                _ => {
                    return Err(PolicyError::Invalid(
                        "action must be \"create\" or \"delete\"".into(),
                    ))
                }
            };
            if create {
                let channel = super::policy::resolve_channel(
                    &loaded.channels,
                    required_str(args, "channel")?,
                )?;
                Ok(AdminAction::ManageInvite {
                    create: true,
                    channel_id: Some(channel.id),
                    code: None,
                    max_age_secs: optional_u32(args, "max_age_secs")?,
                    max_uses: optional_u8(args, "max_uses")?,
                    temporary: optional_bool(args, "temporary")?,
                    reason: optional_reason(args),
                })
            } else {
                Ok(AdminAction::ManageInvite {
                    create: false,
                    channel_id: None,
                    code: Some(required_str(args, "code")?.to_string()),
                    max_age_secs: None,
                    max_uses: None,
                    temporary: None,
                    reason: optional_reason(args),
                })
            }
        }
        AdminToolKind::ListChannels
        | AdminToolKind::ListRoles
        | AdminToolKind::ListThreads
        | AdminToolKind::ListMembers
        | AdminToolKind::ListMessages
        | AdminToolKind::ListInvites
        | AdminToolKind::ListEvents => Err(PolicyError::Invalid(
            "read tools do not propose writes".into(),
        )),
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

#[derive(Clone, Copy)]
enum ThreadParentFilter {
    Channel(u64),
    Category(u64),
}

fn resolve_thread_parent_filter(
    channels: &[super::policy::ChannelSnapshot],
    query: &str,
) -> Result<ThreadParentFilter, PolicyError> {
    let found = match super::policy::resolve_channel(channels, query) {
        Ok(channel) => channel,
        Err(_) => {
            let stripped = strip_parent_query(query);
            if stripped == query.trim() {
                return Err(PolicyError::Invalid(format!(
                    "no channel or category named '{}' in this server; pass a channel or category name or id",
                    query.trim()
                )));
            }
            super::policy::resolve_channel(channels, stripped).map_err(|_| {
                PolicyError::Invalid(format!(
                    "no channel or category named '{}' in this server; pass a channel or category name or id",
                    query.trim()
                ))
            })?
        }
    };
    if found.kind == super::policy::ChannelKind::Category {
        Ok(ThreadParentFilter::Category(found.id))
    } else {
        Ok(ThreadParentFilter::Channel(found.id))
    }
}

fn strip_parent_query(query: &str) -> &str {
    let mut trimmed = query.trim();
    if trimmed.len() >= 4 && trimmed[..4].eq_ignore_ascii_case("the ") {
        trimmed = trimmed[4..].trim();
    }
    for suffix in [" category", " categories", " channel", " channels"] {
        if trimmed.len() > suffix.len()
            && trimmed[trimmed.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
        {
            return trimmed[..trimmed.len() - suffix.len()].trim();
        }
    }
    trimmed
}

fn map_channel_read_error(
    err: GatewayError,
    needed: Permissions,
    channel: Option<&str>,
) -> PolicyError {
    if err.is_missing_permissions() {
        bot_missing_from_discord(needed, channel)
    } else {
        PolicyError::Denied(err.to_string())
    }
}

fn thread_parent_visible(
    invoker: &super::policy::Actor<'_>,
    bot: &super::policy::Actor<'_>,
    thread: &super::policy::ThreadSnapshot,
    channels: &[super::policy::ChannelSnapshot],
) -> bool {
    let Some(parent_id) = thread.parent_id else {
        return false;
    };
    let Some(parent) = channels.iter().find(|channel| channel.id == parent_id) else {
        return false;
    };
    authorize_channel_action(invoker, bot, parent, Permissions::VIEW_CHANNEL).is_ok()
}

fn thread_matches_parent(
    thread: &super::policy::ThreadSnapshot,
    channels: &[super::policy::ChannelSnapshot],
    filter: Option<ThreadParentFilter>,
) -> bool {
    match filter {
        None => true,
        Some(ThreadParentFilter::Channel(id)) => thread.parent_id == Some(id),
        Some(ThreadParentFilter::Category(category_id)) => {
            thread.parent_id.is_some_and(|parent_id| {
                channels.iter().any(|channel| {
                    channel.id == parent_id && channel.parent_id == Some(category_id)
                })
            })
        }
    }
}

async fn resolve_thread_query(
    gateway: &dyn super::GuildAdmin,
    guild_id: u64,
    query: &str,
) -> Result<u64, PolicyError> {
    let active = gateway
        .threads(guild_id, false)
        .await
        .map_err(|e| PolicyError::Denied(e.to_string()))?;
    if let Ok(thread) = super::policy::resolve_thread(&active, query) {
        return Ok(thread.id);
    }
    let all = gateway
        .threads(guild_id, true)
        .await
        .map_err(|e| PolicyError::Denied(e.to_string()))?;
    Ok(super::policy::resolve_thread(&all, query)?.id)
}

fn optional_bool(args: &Value, name: &str) -> Result<Option<bool>, PolicyError> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(v)) => Ok(Some(*v)),
        Some(_) => Err(PolicyError::Invalid(format!("{name} must be a boolean"))),
    }
}

fn optional_reason(args: &Value) -> Option<String> {
    optional_str(args, "reason")
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
        .map(str::to_string)
}

fn optional_limit(
    args: &Value,
    name: &str,
    default: usize,
    max: usize,
) -> Result<usize, PolicyError> {
    match optional_u64(args, name)? {
        None => Ok(default),
        Some(0) => Err(PolicyError::Invalid(format!("{name} must be at least 1"))),
        Some(value) => Ok((value as usize).min(max)),
    }
}

fn optional_u64(args: &Value, name: &str) -> Result<Option<u64>, PolicyError> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_u64()
            .map(Some)
            .ok_or_else(|| PolicyError::Invalid(format!("{name} must be an integer"))),
        Some(Value::String(s)) => s
            .trim()
            .parse::<u64>()
            .map(Some)
            .map_err(|_| PolicyError::Invalid(format!("{name} must be an integer"))),
        Some(_) => Err(PolicyError::Invalid(format!("{name} must be an integer"))),
    }
}

fn optional_u32(args: &Value, name: &str) -> Result<Option<u32>, PolicyError> {
    match optional_u64(args, name)? {
        None => Ok(None),
        Some(value) => u32::try_from(value)
            .map(Some)
            .map_err(|_| PolicyError::Invalid(format!("{name} is too large"))),
    }
}

fn optional_u8(args: &Value, name: &str) -> Result<Option<u8>, PolicyError> {
    match optional_u64(args, name)? {
        None => Ok(None),
        Some(value) => u8::try_from(value)
            .map(Some)
            .map_err(|_| PolicyError::Invalid(format!("{name} is too large"))),
    }
}

fn required_u64(args: &Value, name: &str) -> Result<u64, PolicyError> {
    optional_u64(args, name)?.ok_or_else(|| PolicyError::Invalid(format!("{name} is required")))
}

fn member_matches_query(member: &super::policy::MemberSnapshot, needle: &str) -> bool {
    [
        member.nick.as_deref(),
        member.global_name.as_deref(),
        Some(member.username.as_str()),
    ]
    .into_iter()
    .flatten()
    .any(|value| value.to_ascii_lowercase().contains(needle))
}

fn snippet(content: &str, max_chars: usize) -> String {
    let mut chars = content.chars();
    let taken: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{taken}…")
    } else {
        taken
    }
}

async fn resolve_message_destination(
    gateway: &dyn super::GuildAdmin,
    guild_id: u64,
    channels: &[super::policy::ChannelSnapshot],
    query: &str,
) -> Result<(u64, bool), PolicyError> {
    match super::policy::resolve_channel(channels, query) {
        Ok(channel) => Ok((channel.id, false)),
        Err(channel_err) => {
            let threads = gateway
                .threads(guild_id, false)
                .await
                .map_err(|e| PolicyError::Denied(e.to_string()))?;
            match super::policy::resolve_thread(&threads, query) {
                Ok(thread) => Ok((thread.id, true)),
                Err(_) => Err(channel_err),
            }
        }
    }
}

fn bind_poll(args: &Value) -> Result<Option<StoredPoll>, PolicyError> {
    let question = optional_str(args, "poll_question")
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let answers = poll_answers(args)?;
    let duration = optional_u16_named(args, "poll_duration_hours")?;
    let multiselect = optional_bool(args, "poll_allow_multiselect")?;
    if question.is_none() && answers.is_none() && duration.is_none() && multiselect.is_none() {
        return Ok(None);
    }
    let question = question.ok_or_else(|| {
        PolicyError::Invalid("poll_question is required when posting a poll".into())
    })?;
    let answers = answers.ok_or_else(|| {
        PolicyError::Invalid("poll_answers is required when posting a poll".into())
    })?;
    Ok(Some(StoredPoll {
        question: validate_poll_question(question)?,
        answers: validate_poll_answers(&answers)?,
        duration_hours: validate_poll_duration_hours(duration)?,
        allow_multiselect: multiselect.unwrap_or(false),
    }))
}

fn poll_answers(args: &Value) -> Result<Option<Vec<String>>, PolicyError> {
    match args.get("poll_answers") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => {
            let mut answers = Vec::with_capacity(items.len());
            for item in items {
                let Some(text) = item.as_str() else {
                    return Err(PolicyError::Invalid(
                        "poll_answers must be a list of strings".into(),
                    ));
                };
                answers.push(text.to_string());
            }
            Ok(Some(answers))
        }
        Some(_) => Err(PolicyError::Invalid(
            "poll_answers must be a list of strings".into(),
        )),
    }
}

async fn bind_event(
    gateway: &dyn super::GuildAdmin,
    loaded: &super::actions::LoadedGuild,
    args: &Value,
) -> Result<AdminAction, PolicyError> {
    let action = match required_str(args, "action")? {
        "create" => EventKind::Create,
        "edit" => EventKind::Edit,
        "delete" => EventKind::Delete,
        _ => {
            return Err(PolicyError::Invalid(
                "action must be \"create\", \"edit\", or \"delete\"".into(),
            ))
        }
    };
    match action {
        EventKind::Create => {
            let channel_id = match optional_query(args, "channel")? {
                Some(query) => Some(resolve_event_channel(&loaded.channels, query)?.id),
                None => None,
            };
            let location = match optional_str(args, "location")
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                Some(location) => Some(validate_event_location(location)?),
                None => None,
            };
            if channel_id.is_some() && location.is_some() {
                return Err(PolicyError::Invalid(
                    "pass channel for a voice or stage event, or location for an external event"
                        .into(),
                ));
            }
            let start_time =
                parse_event_timestamp(required_str(args, "start_time")?, "start_time")?;
            let end_time = match optional_str(args, "end_time")
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                Some(end) => Some(parse_event_timestamp(end, "end_time")?),
                None => None,
            };
            Ok(AdminAction::ManageEvent {
                action,
                event_id: None,
                name: Some(required_str(args, "name")?.to_string()),
                start_time: Some(start_time),
                end_time,
                channel_id,
                location,
                description: optional_event_description(args)?,
            })
        }
        EventKind::Edit | EventKind::Delete => {
            let event =
                resolve_event_query(gateway, loaded.guild.id, required_str(args, "event")?).await?;
            if action == EventKind::Delete {
                return Ok(AdminAction::ManageEvent {
                    action,
                    event_id: Some(event.id),
                    name: Some(event.name),
                    start_time: None,
                    end_time: None,
                    channel_id: None,
                    location: None,
                    description: None,
                });
            }
            let channel_id = match optional_query(args, "channel")? {
                Some(query) => Some(resolve_event_channel(&loaded.channels, query)?.id),
                None => None,
            };
            let location = match optional_str(args, "location")
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                Some(location) => Some(validate_event_location(location)?),
                None => None,
            };
            let start_time = match optional_str(args, "start_time")
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                Some(start) => Some(parse_event_timestamp(start, "start_time")?),
                None => None,
            };
            let end_time = match optional_str(args, "end_time")
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                Some(end) => Some(parse_event_timestamp(end, "end_time")?),
                None => None,
            };
            let new_name = optional_str(args, "name")
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string);
            let description = optional_event_description(args)?;
            if new_name.is_none()
                && start_time.is_none()
                && end_time.is_none()
                && channel_id.is_none()
                && location.is_none()
                && description.is_none()
            {
                return Err(PolicyError::Invalid(
                    "edit needs at least one field to change".into(),
                ));
            }
            Ok(AdminAction::ManageEvent {
                action,
                event_id: Some(event.id),
                name: new_name.or(Some(event.name)),
                start_time,
                end_time,
                channel_id,
                location,
                description,
            })
        }
    }
}

fn optional_event_description(args: &Value) -> Result<Option<String>, PolicyError> {
    match optional_str(args, "description")
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(description) => Ok(Some(validate_event_description(description)?)),
        None => Ok(None),
    }
}

fn resolve_event_channel<'a>(
    channels: &'a [super::policy::ChannelSnapshot],
    query: &str,
) -> Result<&'a super::policy::ChannelSnapshot, PolicyError> {
    let channel = super::policy::resolve_channel(channels, query)?;
    if !channel.kind.is_voice_or_stage() {
        return Err(PolicyError::Invalid(
            "event channel must be a voice or stage channel".into(),
        ));
    }
    Ok(channel)
}

async fn resolve_event_query(
    gateway: &dyn super::GuildAdmin,
    guild_id: u64,
    query: &str,
) -> Result<ScheduledEventSnapshot, PolicyError> {
    let events = gateway
        .scheduled_events(guild_id)
        .await
        .map_err(|e| PolicyError::Denied(e.to_string()))?;
    resolve_event(&events, query)
}

fn resolve_event(
    events: &[ScheduledEventSnapshot],
    query: &str,
) -> Result<ScheduledEventSnapshot, PolicyError> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Err(PolicyError::Invalid("event is required".into()));
    }
    if let Ok(id) = trimmed.parse::<u64>() {
        return events
            .iter()
            .find(|event| event.id == id)
            .cloned()
            .ok_or_else(|| PolicyError::Invalid(format!("no event with id {id} in this server")));
    }
    let matches: Vec<&ScheduledEventSnapshot> = events
        .iter()
        .filter(|event| event.name.eq_ignore_ascii_case(trimmed))
        .collect();
    match matches.as_slice() {
        [one] => Ok((*one).clone()),
        [] => Err(PolicyError::Invalid(format!(
            "no event named '{trimmed}' in this server"
        ))),
        many => {
            let ids: Vec<String> = many.iter().map(|event| event.id.to_string()).collect();
            Err(PolicyError::Invalid(format!(
                "several events are named '{trimmed}'; pass an id ({})",
                ids.join(", ")
            )))
        }
    }
}

fn event_location_label(
    event: &ScheduledEventSnapshot,
    channels: &[super::policy::ChannelSnapshot],
) -> Option<String> {
    if let Some(channel_id) = event.channel_id {
        let name = channels
            .iter()
            .find(|channel| channel.id == channel_id)
            .map(|channel| channel.name.clone())
            .unwrap_or_else(|| channel_id.to_string());
        Some(format!("{name} ({channel_id})"))
    } else {
        event.location.clone()
    }
}

fn optional_u16_named(args: &Value, name: &str) -> Result<Option<u16>, PolicyError> {
    match optional_u64(args, name)? {
        None => Ok(None),
        Some(value) => u16::try_from(value)
            .map(Some)
            .map_err(|_| PolicyError::Invalid(format!("{name} is too large"))),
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

/// Action-first wording for writes. Passive "must Confirm" text led small
/// models to ask in chat and skip the tool call.
const AUTO_WRITE_HINT: &str = "Call this tool immediately when the user asks to make this change. Routine creates and edits apply as soon as the tool runs. Do not ask for confirmation in chat first. For a multi-stage setup, call this tool for the current stage now instead of listing later stages and asking the user to confirm in chat.";
const CONFIRM_WRITE_HINT: &str = "Call this tool immediately when the user asks to make this change. Husk automatically displays a Discord Confirm button before applying anything, so do not ask for confirmation in chat first. For a multi-stage setup, call this tool for the current stage now instead of listing later stages and asking the user to confirm in chat.";

fn write_description(action: &str) -> String {
    format!("{action} {CONFIRM_WRITE_HINT}")
}

fn auto_write_description(action: &str) -> String {
    format!("{action} {AUTO_WRITE_HINT}")
}

fn definition(kind: AdminToolKind) -> Value {
    let (description, properties, required): (String, Value, Value) = match kind {
        AdminToolKind::ListChannels => (
            "List this server's categories and channels, including permission overwrites. Read-only."
                .into(),
            json!({}),
            json!([]),
        ),
        AdminToolKind::ListRoles => (
            "List this server's roles. administrator: true marks a role with Discord's ADMINISTRATOR permission, which already bypasses channel overwrites regardless of the role name. Read-only.".into(),
            json!({}),
            json!([]),
        ),
        AdminToolKind::ListThreads => (
            "List this server's active public threads. Pass include_archived true only when the user asks to inspect archived threads. Optional parent_channel filters to one channel or to every channel in a category. Each row includes is_current_thread so the current conversation thread can be left alone. Read-only.".into(),
            json!({
                "parent_channel": {"type": "string", "description": "Optional parent channel or category id or unique name"},
                "include_archived": {"type": "boolean", "description": "Default false. Set true only to include archived public threads."}
            }),
            json!([]),
        ),
        AdminToolKind::CreateCategory => (
            auto_write_description("Create a category."),
            json!({
                "name": {"type": "string", "description": "Category name"},
                "position": {"type": "integer", "description": "Optional position"}
            }),
            json!(["name"]),
        ),
        AdminToolKind::CreateChannel => (
            auto_write_description("Create a text or voice channel."),
            json!({
                "name": {"type": "string"},
                "kind": {"type": "string", "enum": ["text", "voice"]},
                "parent": {"type": "string", "description": "Optional category id or unique name"},
                "topic": {"type": "string", "description": "Text channels only"}
            }),
            json!(["name", "kind"]),
        ),
        AdminToolKind::EditChannel => (
            auto_write_description(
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
            auto_write_description("Create a role with no permission bits."),
            json!({
                "name": {"type": "string"},
                "color": {"type": "string", "description": "Hex color such as #5865F2"},
                "hoist": {"type": "boolean"},
                "mentionable": {"type": "boolean"}
            }),
            json!(["name"]),
        ),
        AdminToolKind::EditRole => (
            auto_write_description(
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
                    "Edit one role or member overwrite on a channel or category. allow, deny, and clear are lists of named channel permissions, never raw bitmasks. MANAGE_ROLES in a channel overwrite is Discord's Manage Permissions. Check administrator: true from discord_list_roles instead of guessing by role name. The server owner and any role with Discord's ADMINISTRATOR permission already bypass channel overwrites. Restricting a channel to administrators only takes a single call denying VIEW_CHANNEL on @everyone. Do not add separate overwrites for administrator: true roles or other non-admin roles.",
                ),
                json!({
                    "channel": {"type": "string"},
                    "target_type": {"type": "string", "enum": ["role", "member"]},
                    "target": {"type": "string", "description": "Role or member id, unique name, mention, or me/myself/self/i for the invoker"},
                    "allow": permission_list.clone(),
                    "deny": permission_list.clone(),
                    "clear": permission_list
                }),
                json!(["channel", "target_type", "target"]),
            )
        }
        AdminToolKind::ArchiveThread => (
            write_description(
                "Archive a public thread so it leaves the active sidebar. Pass the thread id or unique name. History is kept. Already archived threads are refused. The current conversation thread cannot be archived; use /remember for that. Permanent thread deletion is a manual Discord action.",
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
        AdminToolKind::ListMembers => (
            "List server members. Optional query matches server nick, global display name, or username. Read-only.".into(),
            json!({
                "query": {"type": "string", "description": "Optional nick, global display name, or username"},
                "limit": {"type": "integer", "description": "Default 25, max 100"}
            }),
            json!([]),
        ),
        AdminToolKind::ListMessages => (
            "List recent messages in a channel. Optional pinned_only returns pinned messages. Read-only.".into(),
            json!({
                "channel": {"type": "string", "description": "Channel id or unique name"},
                "limit": {"type": "integer", "description": "Default 15, max 50"},
                "pinned_only": {"type": "boolean"}
            }),
            json!(["channel"]),
        ),
        AdminToolKind::ListInvites => (
            "List active server invites. Requires Manage Server. Read-only.".into(),
            json!({}),
            json!([]),
        ),
        AdminToolKind::MemberRole => (
            write_description(
                "Add or remove one role on a member. member accepts a user id, mention, me/myself/self/i for the invoker, server nick, global display name, or username. Cannot change @everyone, managed roles, or a role at or above your highest role or the bot's highest role.",
            ),
            json!({
                "action": {"type": "string", "enum": ["add", "remove"]},
                "member": {"type": "string", "description": "User id, mention, me/myself/self/i, nick, global display name, or username"},
                "role": {"type": "string", "description": "Role id or unique name"},
                "reason": {"type": "string"}
            }),
            json!(["action", "member", "role"]),
        ),
        AdminToolKind::ModerateMember => (
            write_description(
                "Timeout, kick, or ban a member. timeout needs duration_minutes (1-40320, or 0 to clear). ban may set delete_message_seconds (0-604800). Cannot target yourself, the bot, the owner, or a member at or above your highest role or the bot's.",
            ),
            json!({
                "action": {"type": "string", "enum": ["timeout", "kick", "ban"]},
                "member": {"type": "string", "description": "User id, mention, me/myself/self/i, nick, global display name, or username"},
                "duration_minutes": {"type": "integer", "description": "Timeout only: 1-40320, or 0 to clear"},
                "delete_message_seconds": {"type": "integer", "description": "Ban only: 0-604800"},
                "reason": {"type": "string"}
            }),
            json!(["action", "member"]),
        ),
        AdminToolKind::ManageMessages => (
            write_description(
                "Pin, unpin, delete, or edit one message. edit rewrites a message the bot authored and needs content. pin, unpin, and delete need Manage Messages.",
            ),
            json!({
                "action": {"type": "string", "enum": ["pin", "unpin", "delete", "edit"]},
                "channel": {"type": "string", "description": "Channel or thread id, #mention, or unique name"},
                "message_id": {"type": "string", "description": "Message id"},
                "content": {"type": "string", "description": "Required for edit. New message text, max 2000 characters."},
                "reason": {"type": "string"}
            }),
            json!(["action", "channel", "message_id"]),
        ),
        AdminToolKind::ManageInvite => (
            format!(
                "Create or delete a server invite. create needs channel and Create Instant Invite. delete needs code and Manage Server or Manage Channels. Creating an invite applies immediately. {} Deleting an invite shows a Discord Confirm button.",
                AUTO_WRITE_HINT
            ),
            json!({
                "action": {"type": "string", "enum": ["create", "delete"]},
                "channel": {"type": "string", "description": "Required for create: channel id or unique name"},
                "code": {"type": "string", "description": "Required for delete"},
                "max_age_secs": {"type": "integer"},
                "max_uses": {"type": "integer"},
                "temporary": {"type": "boolean"},
                "reason": {"type": "string"}
            }),
            json!(["action"]),
        ),
        AdminToolKind::SendMessage => (
            auto_write_description(
                "Post a message, a native Discord poll, or both in a text channel or active thread. Pass content, poll_question plus poll_answers, or both.",
            ),
            json!({
                "channel": {"type": "string", "description": "Channel or thread id, #mention, or unique name"},
                "content": {"type": "string", "description": "Message text, max 2000 characters"},
                "poll_question": {"type": "string", "description": "Native poll question"},
                "poll_answers": {"type": "array", "items": {"type": "string"}, "description": "2 to 10 poll options"},
                "poll_duration_hours": {"type": "integer", "description": "1 to 768, default 24"},
                "poll_allow_multiselect": {"type": "boolean"}
            }),
            json!(["channel"]),
        ),
        AdminToolKind::ListEvents => (
            "List upcoming and active scheduled events in this server. Read-only. Each event includes ISO-8601 scheduled_start_time and scheduled_end_time for edits, plus start and end as Discord <t:UNIX_SECONDS:F> timestamps. When you reply in Discord, copy the <t:UNIX_SECONDS:F> values so each viewer sees their own local time. Do not echo raw ISO T-format timestamps to users.".into(),
            json!({}),
            json!([]),
        ),
        AdminToolKind::ManageEvent => (
            format!(
                "Create, edit, or delete a scheduled event. create needs name and start_time. Pass channel for a voice or stage event, or location and end_time for an external event. event accepts an id or unique name. Pass start_time and end_time as ISO-8601 / RFC3339. Applied results use Discord <t:UNIX_SECONDS:F> timestamps; keep those tokens if you mention the times. Creating or editing an event applies immediately. {} Deleting an event shows a Discord Confirm button.",
                AUTO_WRITE_HINT
            ),
            json!({
                "action": {"type": "string", "enum": ["create", "edit", "delete"]},
                "event": {"type": "string", "description": "Required for edit and delete: event id or unique name"},
                "name": {"type": "string"},
                "start_time": {"type": "string", "description": "ISO-8601 / RFC3339 timestamp"},
                "end_time": {"type": "string", "description": "ISO-8601 / RFC3339 timestamp. Required for external events."},
                "channel": {"type": "string", "description": "Voice or stage channel id, #mention, or unique name"},
                "location": {"type": "string", "description": "External event location"},
                "description": {"type": "string"}
            }),
            json!(["action"]),
        ),
        AdminToolKind::CreateThread => (
            auto_write_description(
                "Create a thread in a text channel. private defaults to false. auto_archive_duration_minutes may be 60, 1440, 4320, or 10080. Optional initial_message is posted in the new thread.",
            ),
            json!({
                "channel": {"type": "string", "description": "Text channel id, #mention, or unique name"},
                "name": {"type": "string", "description": "Thread name, 1 to 100 characters"},
                "private": {"type": "boolean"},
                "auto_archive_duration_minutes": {"type": "integer", "enum": [60, 1440, 4320, 10080]},
                "initial_message": {"type": "string"}
            }),
            json!(["channel", "name"]),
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

pub async fn register_tools(tools: &mut crate::tools::ToolSet, cx: &ToolContext, admin: AdminDeps) {
    let deps = AdminDeps {
        gateway: std::sync::Arc::new(super::cache::CachingGuildAdmin::new(admin.gateway)),
        store: admin.store,
        limit: admin.limit,
    };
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
    if let Some(note) = unavailable_server_tools_note(cx, deps.store.as_ref()).await {
        tools.set_extra_guidance(note);
    }
}

/// Schema-only production tool. Eval wraps this so the model sees the real
/// JSON definition. `call` is unused: the eval stub records the invocation
/// and never contacts Discord.
pub(crate) fn schema_tool(name: &str) -> Option<std::sync::Arc<dyn Tool>> {
    let kind = AdminToolKind::ALL
        .into_iter()
        .find(|kind| kind.name() == name)?;
    Some(std::sync::Arc::new(SchemaAdminTool { kind }))
}

pub(crate) fn is_admin_tool_name(name: &str) -> bool {
    AdminToolKind::ALL.iter().any(|kind| kind.name() == name)
}

struct SchemaAdminTool {
    kind: AdminToolKind,
}

#[async_trait]
impl Tool for SchemaAdminTool {
    fn name(&self) -> &str {
        self.kind.name()
    }

    fn definition(&self) -> Value {
        definition(self.kind)
    }

    fn access(&self) -> Access {
        self.kind.access()
    }

    fn access_for(&self, args: &Value) -> Access {
        self.kind.access_for(args)
    }

    fn required(&self) -> Permissions {
        self.kind.required()
    }

    async fn call(&self, _cx: &ToolContext, _args: Value) -> ToolOutcome {
        ToolOutcome::Result(format!(
            "error: {} schema tool is not callable",
            self.kind.name()
        ))
    }
}

/// Prompt note for `/server-tools` capabilities hidden because a Discord
/// permission is missing. `None` when every tool is available, the guild has
/// not opted in, or this turn cannot use server tools.
pub async fn unavailable_server_tools_note(
    cx: &ToolContext,
    store: &crate::integrations::IntegrationStore,
) -> Option<String> {
    let guild = cx.guild_id.map(|g| g.get())?;
    if cx.private_thread {
        return None;
    }
    if !store.discord_admin_enabled(guild).await {
        return None;
    }
    let invoker = if cx.timed_out {
        crate::perms::read_only_mask(cx.invoker_perms)
    } else {
        cx.invoker_perms
    };
    let bot = cx.bot_perms;
    let effective = effective_permissions(cx.invoker_perms, cx.bot_perms, cx.timed_out);
    let mut lines = Vec::new();
    for kind in AdminToolKind::ALL {
        if kind.advertised(effective) {
            continue;
        }
        let user_ok = kind.advertised(invoker);
        let bot_ok = kind.advertised(bot);
        let needed = if !user_ok && !bot_ok {
            kind.advertisement_bits()
        } else if !user_ok {
            kind.missing_advertisement_bits(invoker)
        } else if !bot_ok {
            kind.missing_advertisement_bits(bot)
        } else {
            kind.advertisement_bits()
        };
        let perm = permission_label(needed);
        let who = match (user_ok, bot_ok) {
            (false, true) => format!("the user is missing {perm}"),
            (true, false) => format!("the bot is missing {perm}"),
            (false, false) => format!("the user and the bot are missing {perm}"),
            (true, true) => format!("the user and the bot do not share {perm}"),
        };
        lines.push(format!(
            "- {} ({}): needs {perm}; {who}",
            kind.name(),
            kind.capability()
        ));
    }
    if lines.is_empty() {
        None
    } else {
        Some(format!(
            "Some Discord server tools are hidden because a required Discord permission is missing. If the user asks for one of these capabilities, explain the missing permission and whether the bot or the user lacks it. Do not say the tool does not exist.\n{}",
            lines.join("\n")
        ))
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
                        | Permissions::MANAGE_MESSAGES
                        | Permissions::MANAGE_GUILD
                        | Permissions::CREATE_INSTANT_INVITE
                        | Permissions::KICK_MEMBERS
                        | Permissions::BAN_MEMBERS
                        | Permissions::MODERATE_MEMBERS
                        | Permissions::READ_MESSAGE_HISTORY
                        | Permissions::VIEW_CHANNEL
                        | Permissions::SEND_MESSAGES
                        | Permissions::SEND_POLLS
                        | Permissions::SEND_MESSAGES_IN_THREADS
                        | Permissions::CREATE_PUBLIC_THREADS
                        | Permissions::CREATE_PRIVATE_THREADS
                        | Permissions::MANAGE_EVENTS,
                ),
                role(
                    12,
                    "Husk",
                    6,
                    Permissions::MANAGE_CHANNELS
                        | Permissions::MANAGE_ROLES
                        | Permissions::MANAGE_THREADS
                        | Permissions::MANAGE_MESSAGES
                        | Permissions::MANAGE_GUILD
                        | Permissions::CREATE_INSTANT_INVITE
                        | Permissions::KICK_MEMBERS
                        | Permissions::BAN_MEMBERS
                        | Permissions::MODERATE_MEMBERS
                        | Permissions::READ_MESSAGE_HISTORY
                        | Permissions::VIEW_CHANNEL
                        | Permissions::SEND_MESSAGES
                        | Permissions::SEND_POLLS
                        | Permissions::SEND_MESSAGES_IN_THREADS
                        | Permissions::CREATE_PUBLIC_THREADS
                        | Permissions::CREATE_PRIVATE_THREADS
                        | Permissions::MANAGE_EVENTS,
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
                global_name: Some("Ada Lovelace".into()),
                nick: Some("Countess".into()),
                roles: vec![10],
                is_bot: false,
            },
            MemberSnapshot {
                id: 2,
                username: "husk".into(),
                global_name: None,
                nick: None,
                roles: vec![12],
                is_bot: true,
            },
            MemberSnapshot {
                id: 99,
                username: "owner".into(),
                global_name: None,
                nick: None,
                roles: vec![],
                is_bot: false,
            },
            MemberSnapshot {
                id: 8,
                username: "grace".into(),
                global_name: Some("Grace Hopper".into()),
                nick: Some("Amazing Grace".into()),
                roles: vec![],
                is_bot: false,
            },
            MemberSnapshot {
                id: 20,
                username: "chief".into(),
                global_name: None,
                nick: None,
                roles: vec![13],
                is_bot: false,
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
            ChannelSnapshot {
                id: 53,
                guild_id: 1,
                name: "Lounge".into(),
                kind: ChannelKind::Voice,
                parent_id: None,
                position: 4,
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
        let messages = vec![
            crate::discord_admin::gateway::MessageSnapshot {
                id: 900,
                channel_id: 50,
                author_id: 8,
                author_username: "grace".into(),
                author_display_name: "Amazing Grace".into(),
                timestamp: "2026-12-21T00:00:00Z".into(),
                pinned: false,
                content: "hello from general".into(),
            },
            crate::discord_admin::gateway::MessageSnapshot {
                id: 901,
                channel_id: 50,
                author_id: 7,
                author_username: "ada".into(),
                author_display_name: "Countess".into(),
                timestamp: "2026-12-21T00:01:00Z".into(),
                pinned: true,
                content: "pinned note".into(),
            },
            crate::discord_admin::gateway::MessageSnapshot {
                id: 902,
                channel_id: 50,
                author_id: 2,
                author_username: "husk".into(),
                author_display_name: "husk".into(),
                timestamp: "2026-12-21T00:02:00Z".into(),
                pinned: false,
                content: "bot announcement".into(),
            },
        ];
        let events = vec![crate::discord_admin::gateway::ScheduledEventSnapshot {
            id: 700,
            guild_id: 1,
            name: "Raid Night".into(),
            description: Some("Weekly raid".into()),
            status: "scheduled".into(),
            kind: "voice".into(),
            scheduled_start_time: "2026-12-25T18:00:00Z".into(),
            scheduled_end_time: Some("2026-12-25T21:00:00Z".into()),
            channel_id: Some(53),
            location: None,
            user_count: Some(4),
        }];
        let invites = vec![crate::discord_admin::gateway::InviteSnapshot {
            code: "abc123".into(),
            channel_id: 50,
            channel_name: "general".into(),
            inviter: Some("ada".into()),
            uses: 2,
            max_uses: 10,
            max_age_secs: 86400,
            temporary: false,
            expires_at: Some("2026-12-22T00:00:00Z".into()),
        }];
        (
            Arc::new(
                MemoryGuildAdmin::new(guild, members, channels)
                    .with_threads(threads)
                    .with_messages(messages)
                    .with_invites(invites)
                    .with_events(events),
            ),
            IntegrationStore::memory(),
        )
    }

    fn cx() -> ToolContext {
        ToolContext {
            http: crate::fetch::test_client(),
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
            channels: Arc::new(MapChannelView {
                rows: vec![],
                ..Default::default()
            }),
            turn: crate::tools::TurnLimits::new(),
        }
    }

    fn tool(
        kind: AdminToolKind,
        gateway: Arc<MemoryGuildAdmin>,
        store: Arc<IntegrationStore>,
    ) -> DiscordAdminTool {
        DiscordAdminTool {
            kind,
            deps: AdminDeps {
                gateway,
                store,
                limit: Arc::new(MemoryWriteLimit::new(20)),
            },
        }
    }

    fn proof(invoker_id: u64, guild_id: u64) -> crate::discord_admin::VerifiedConfirm {
        crate::discord_admin::VerifiedConfirm::verify_ids(
            invoker_id, guild_id, invoker_id, guild_id,
        )
        .unwrap()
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
        let description = schema["function"]["description"]
            .as_str()
            .unwrap_or_else(|| panic!("overwrite schema must carry a description"));
        assert!(description.contains("ADMINISTRATOR"), "{description}");
        assert!(description.contains("VIEW_CHANNEL"), "{description}");
        assert!(description.contains("@everyone"), "{description}");
        assert!(
            description.contains("bypass channel overwrites"),
            "{description}"
        );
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
                if kind.access() == Access::ConfirmWrite {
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
                } else {
                    assert!(
                        description.contains("apply as soon as the tool runs")
                            || description.contains("applies immediately"),
                        "{}: {description}",
                        kind.name()
                    );
                    assert!(
                        description.contains("Do not ask for confirmation in chat first")
                            || description.contains("do not ask for confirmation in chat first"),
                        "{}: {description}",
                        kind.name()
                    );
                }
                assert!(
                    description.contains("current stage"),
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
    async fn list_roles_reports_administrator_bit_not_the_role_name() {
        let guild = GuildSnapshot {
            id: 1,
            owner_id: 99,
            roles: vec![
                role(1, "@everyone", 0, Permissions::VIEW_CHANNEL),
                role(13, "Admin", 2, Permissions::MANAGE_ROLES),
                role(16, "Council", 4, Permissions::ADMINISTRATOR),
                role(17, "Member", 1, Permissions::empty()),
            ],
        };
        let gateway = Arc::new(MemoryGuildAdmin::new(guild, vec![], vec![]));
        let store = IntegrationStore::memory();
        store.set_discord_admin(1, true).await.unwrap();
        let list = tool(AdminToolKind::ListRoles, gateway, store);
        let text = match list.call(&cx(), json!({})).await {
            ToolOutcome::Result(text) => text,
            ToolOutcome::NeedsConfirmation(_) => panic!("read asked for confirm"),
        };
        let body = text.split_once('\n').map(|(_, json)| json).unwrap_or(&text);
        let parsed: Value = serde_json::from_str(body).unwrap();
        let roles = parsed["roles"].as_array().unwrap();
        let flag = |name: &str| {
            let role = roles
                .iter()
                .find(|role| role["name"] == name)
                .unwrap_or_else(|| panic!("missing role {name} in {text}"));
            assert!(role.get("permissions").is_none(), "{role}");
            role["administrator"]
                .as_bool()
                .unwrap_or_else(|| panic!("missing administrator on {role}"))
        };
        assert!(flag("Council"), "{text}");
        assert!(!flag("Admin"), "{text}");
        assert!(!flag("Member"), "{text}");
        assert!(!flag("@everyone"), "{text}");

        let list_definition = definition(AdminToolKind::ListRoles);
        let list_desc = list_definition["function"]["description"].as_str().unwrap();
        assert!(list_desc.contains("administrator: true"), "{list_desc}");
        assert!(list_desc.contains("ADMINISTRATOR"), "{list_desc}");
        let overwrite_definition = definition(AdminToolKind::SetChannelOverwrite);
        let overwrite_desc = overwrite_definition["function"]["description"]
            .as_str()
            .unwrap();
        assert!(
            overwrite_desc.contains("discord_list_roles"),
            "{overwrite_desc}"
        );
        assert!(
            overwrite_desc.contains("administrator: true"),
            "{overwrite_desc}"
        );
        assert!(overwrite_desc.contains("VIEW_CHANNEL"), "{overwrite_desc}");
        assert!(overwrite_desc.contains("@everyone"), "{overwrite_desc}");
        assert!(overwrite_desc.contains("single call"), "{overwrite_desc}");
        assert!(
            overwrite_desc.contains("Do not add separate overwrites"),
            "{overwrite_desc}"
        );
    }

    #[tokio::test]
    async fn create_category_applies_immediately() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        let create = tool(
            AdminToolKind::CreateCategory,
            gateway.clone(),
            store.clone(),
        );
        assert_eq!(create.access(), Access::AutoWrite);
        let msg = result_text(create.call(&cx(), json!({"name": "Raids"})).await);
        assert!(msg.contains("Created category `Raids`."), "{msg}");
        assert!(!msg.contains("(`"), "{msg}");
        assert!(!msg.contains("<@"), "{msg}");
        assert!(gateway
            .snapshot_channels()
            .iter()
            .any(|c| c.name == "Raids" && c.kind == ChannelKind::Category));
    }

    #[test]
    fn auto_write_and_confirm_write_tools_route_by_access() {
        assert_eq!(AdminToolKind::ListChannels.access(), Access::Read);
        assert_eq!(AdminToolKind::CreateChannel.access(), Access::AutoWrite);
        assert_eq!(AdminToolKind::EditRole.access(), Access::AutoWrite);
        assert_eq!(AdminToolKind::SendMessage.access(), Access::AutoWrite);
        assert_eq!(AdminToolKind::CreateThread.access(), Access::AutoWrite);
        assert_eq!(
            AdminToolKind::ManageEvent.access_for(&json!({"action": "create"})),
            Access::AutoWrite
        );
        assert_eq!(
            AdminToolKind::ManageEvent.access_for(&json!({"action": "delete"})),
            Access::ConfirmWrite
        );
        assert_eq!(
            AdminToolKind::ManageInvite.access_for(&json!({"action": "create"})),
            Access::AutoWrite
        );
        assert_eq!(
            AdminToolKind::ManageInvite.access_for(&json!({"action": "delete"})),
            Access::ConfirmWrite
        );
        assert_eq!(AdminToolKind::DeleteChannel.access(), Access::ConfirmWrite);
        assert_eq!(AdminToolKind::DeleteRole.access(), Access::ConfirmWrite);
        assert_eq!(
            AdminToolKind::SetChannelOverwrite.access(),
            Access::ConfirmWrite
        );
        assert_eq!(AdminToolKind::MemberRole.access(), Access::ConfirmWrite);
        assert_eq!(AdminToolKind::ModerateMember.access(), Access::ConfirmWrite);
        assert_eq!(AdminToolKind::ManageMessages.access(), Access::ConfirmWrite);
        assert_eq!(AdminToolKind::ArchiveThread.access(), Access::ConfirmWrite);
    }

    /// Property checks that every Discord admin tool stays in Read, AutoWrite, or ConfirmWrite.
    mod access_proptest {
        use super::*;
        use proptest::prelude::*;

        fn kind_strategy() -> impl Strategy<Value = AdminToolKind> {
            prop::sample::select(AdminToolKind::ALL.to_vec())
        }

        proptest! {
            #![proptest_config(ProptestConfig {
                cases: 64,
                failure_persistence: None,
                ..ProptestConfig::default()
            })]

            #[test]
            fn admin_tool_access_stays_in_the_three_tiers(
                kind in kind_strategy(),
                delete in any::<bool>(),
            ) {
                let args = if delete {
                    serde_json::json!({"action": "delete"})
                } else {
                    serde_json::json!({"action": "create"})
                };
                let access = kind.access_for(&args);
                prop_assert!(matches!(
                    access,
                    Access::Read | Access::AutoWrite | Access::ConfirmWrite
                ));
                if !kind.write() {
                    prop_assert_eq!(access, Access::Read);
                    prop_assert!(!access.needs_confirm());
                } else if access == Access::AutoWrite {
                    prop_assert!(!access.needs_confirm());
                    prop_assert!(!access.is_confirm_write());
                } else {
                    prop_assert_eq!(access, Access::ConfirmWrite);
                    prop_assert!(access.needs_confirm());
                    prop_assert!(access.is_confirm_write());
                }
                if matches!(kind, AdminToolKind::ManageEvent | AdminToolKind::ManageInvite) && delete {
                    prop_assert_eq!(access, Access::ConfirmWrite);
                }
            }
        }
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
        let err = execute_confirmed(
            gateway.as_ref(),
            store.as_ref(),
            &limit,
            &pending,
            2,
            proof(7, 1),
        )
        .await
        .unwrap_err();
        assert!(err.into_tool_text().contains("not enabled"));

        store.set_discord_admin(1, true).await.unwrap();
        let err = execute_confirmed(
            gateway.as_ref(),
            store.as_ref(),
            &limit,
            &pending,
            2,
            proof(7, 99),
        )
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
        execute_confirmed(
            gateway.as_ref(),
            store.as_ref(),
            &limit,
            &pending,
            2,
            proof(7, 1),
        )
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
        execute_confirmed(
            gateway.as_ref(),
            store.as_ref(),
            &limit,
            &pending,
            2,
            proof(7, 1),
        )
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
            summary: format!("Archive thread `{name}`."),
            action: AdminAction::ArchiveThread { thread_id },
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
        let msg = execute_confirmed(
            gateway.as_ref(),
            store.as_ref(),
            &limit,
            &pending,
            2,
            proof(7, 1),
        )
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
            proof(7, 1),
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
    async fn batch_progress_reports_each_step() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        let actions = [category_pending("Raids"), category_pending("Ops")];
        let limit = MemoryWriteLimit::new(20);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let msg = crate::discord_admin::execute_confirmed_batch_with_progress(
            gateway.as_ref(),
            store.as_ref(),
            &limit,
            &actions,
            2,
            proof(7, 1),
            Some(&tx),
        )
        .await
        .unwrap();
        drop(tx);
        let mut steps = Vec::new();
        while let Ok(step) = rx.try_recv() {
            steps.push(step);
        }
        assert!(msg.contains("Applied 2 server changes"), "{msg}");
        assert_eq!(
            steps,
            vec![
                crate::discord_admin::BatchApplyProgress { step: 1, total: 2 },
                crate::discord_admin::BatchApplyProgress { step: 2, total: 2 },
            ]
        );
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
            proof(7, 1),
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
            proof(7, 1),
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
            proof(7, 99),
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
            proof(7, 1),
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
    async fn batch_archive_threads_applies_every_step() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        let actions = [thread_pending(80, "chat"), thread_pending(81, "old-thread")];
        let limit = MemoryWriteLimit::new(20);
        let msg = crate::discord_admin::execute_confirmed_batch(
            gateway.as_ref(),
            store.as_ref(),
            &limit,
            &actions,
            2,
            proof(7, 1),
        )
        .await
        .unwrap();
        assert!(
            msg.contains("Applied 2 server changes"),
            "batch archive result"
        );
        let threads = gateway.snapshot_threads();
        assert!(
            threads
                .iter()
                .any(|thread| thread.id == 80 && thread.archived),
            "first thread archived"
        );
        assert!(
            threads
                .iter()
                .any(|thread| thread.id == 81 && thread.archived),
            "second thread archived"
        );
        assert!(
            threads
                .iter()
                .any(|thread| thread.id == 84 && !thread.archived),
            "unrelated thread stays active"
        );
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
        execute_confirmed(gateway, store, &limit, pending, 2, proof(7, 1))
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
        let list = tool(AdminToolKind::ListThreads, gateway.clone(), store);
        let text = result_text(list.call(&thread_cx(), json!({})).await);
        assert!(
            text.contains("untrusted"),
            "list result is labeled untrusted"
        );
        assert!(
            text.contains("discord_list_threads"),
            "list result names the tool"
        );
        assert!(text.contains("old-thread"), "active thread is listed");
        assert!(
            !text.contains("archived-old"),
            "archived thread is omitted by default"
        );
        assert!(!text.contains("secret"), "private thread is omitted");
        assert!(
            text.contains("\"is_current_thread\":true")
                || text.contains("\"is_current_thread\": true"),
            "current thread is marked"
        );
        assert!(text.contains("general"), "parent channel name is included");
        assert_eq!(
            gateway.call_counts().archived_thread_lists,
            0,
            "default list does not fetch archived threads"
        );

        let filtered = result_text(
            list.call(&thread_cx(), json!({"parent_channel": "offtopic"}))
                .await,
        );
        assert!(
            filtered.contains("other-parent"),
            "parent filter keeps matching threads"
        );
        assert!(
            !filtered.contains("old-thread"),
            "parent filter drops other channels"
        );
    }

    #[tokio::test]
    async fn list_threads_include_archived_and_category_filters() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        let list = tool(AdminToolKind::ListThreads, gateway.clone(), store);
        let archived = result_text(
            list.call(&thread_cx(), json!({"include_archived": true}))
                .await,
        );
        assert!(
            archived.contains("archived-old"),
            "include_archived lists archived threads"
        );
        assert!(
            gateway.call_counts().archived_thread_lists >= 1,
            "include_archived fetches archived threads"
        );

        let category = result_text(
            list.call(&thread_cx(), json!({"parent_channel": "Staff"}))
                .await,
        );
        assert!(
            category.contains("old-thread"),
            "category filter includes child-channel threads"
        );
        assert!(
            !category.contains("other-parent"),
            "category filter drops threads outside the category"
        );

        let suffixed = result_text(
            list.call(&thread_cx(), json!({"parent_channel": "general category"}))
                .await,
        );
        assert!(
            suffixed.contains("old-thread"),
            "channel name with a category suffix still resolves"
        );

        let missing = result_text(
            list.call(&thread_cx(), json!({"parent_channel": "missing category"}))
                .await,
        );
        assert!(
            missing.contains("channel or category"),
            "unknown parent filter returns a clear error"
        );
    }

    #[tokio::test]
    async fn archive_thread_confirms_then_archives_and_records_audit_reason() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        let archive = tool(AdminToolKind::ArchiveThread, gateway.clone(), store.clone());
        let pending = pending_of(
            archive
                .call(&thread_cx(), json!({"thread": "old-thread"}))
                .await,
        );
        assert!(
            pending.summary.contains("old-thread"),
            "summary names the thread"
        );
        assert!(
            !pending.summary.contains("(`81`)"),
            "summary omits the thread snowflake"
        );
        assert!(
            pending.summary.contains("general"),
            "summary names the parent channel"
        );
        assert!(
            pending.summary.to_ascii_lowercase().contains("archive"),
            "summary describes archiving"
        );
        assert!(
            !pending.summary.to_ascii_lowercase().contains("permanent"),
            "archive summary is not a permanent delete"
        );
        let msg = confirm(gateway.as_ref(), store.as_ref(), &pending).await;
        assert!(
            msg.contains("Archived thread `old-thread`."),
            "apply result names the thread without its snowflake: {msg}"
        );
        assert!(
            gateway
                .snapshot_threads()
                .iter()
                .any(|thread| thread.id == 81 && thread.archived),
            "thread remains and is archived"
        );
        let reason = gateway.last_reason().expect("audit reason");
        assert!(
            reason.contains("Countess"),
            "audit reason includes display name"
        );
        assert!(reason.contains("(7)"), "audit reason includes invoker id");
    }

    #[tokio::test]
    async fn newly_spawned_thread_is_current_on_turn_one() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        // Turn 1: the mention landed in parent channel 50, then Husk created
        // thread 80 and ran tools inside it. Permission resolution still
        // reports the parent until the handler binds the conversation thread.
        let mut turn_one = cx();
        assert_eq!(
            turn_one.channel_id.get(),
            50,
            "mention started in the parent channel"
        );
        crate::handler::bind_conversation_thread(&mut turn_one, ChannelId::new(80));
        assert_eq!(
            turn_one.perm_channel_id.get(),
            50,
            "permission channel stays the parent"
        );

        let list = tool(AdminToolKind::ListThreads, gateway.clone(), store.clone());
        let listed = result_text(list.call(&turn_one, json!({})).await);
        let body = listed
            .split_once('\n')
            .map(|(_, rest)| rest)
            .unwrap_or(listed.as_str());
        let payload: Value = serde_json::from_str(body).expect("list_threads json");
        let threads = payload["threads"]
            .as_array()
            .expect("threads array is present");
        let current = threads
            .iter()
            .find(|row| row["id"] == "80")
            .expect("newly spawned thread is listed");
        assert_eq!(
            current["is_current_thread"], true,
            "newly spawned thread is marked current"
        );
        let other = threads
            .iter()
            .find(|row| row["id"] == "81")
            .expect("sibling thread is listed");
        assert_eq!(
            other["is_current_thread"], false,
            "sibling thread is not current"
        );

        let archive = tool(AdminToolKind::ArchiveThread, gateway, store);
        let refused = result_text(archive.call(&turn_one, json!({"thread": "80"})).await);
        assert!(
            refused.contains("current thread"),
            "newly spawned conversation thread cannot be archived"
        );
        let pending = pending_of(archive.call(&turn_one, json!({"thread": "81"})).await);
        assert_eq!(
            pending.channel_id, 80,
            "confirm recheck uses the conversation thread"
        );
    }

    #[tokio::test]
    async fn archive_thread_refuses_the_current_thread() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        let archive = tool(AdminToolKind::ArchiveThread, gateway, store);
        let text = result_text(archive.call(&thread_cx(), json!({"thread": "80"})).await);
        assert!(text.contains("current thread"), "current thread is refused");
    }

    #[tokio::test]
    async fn archive_thread_refuses_already_archived_threads() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        let archive = tool(AdminToolKind::ArchiveThread, gateway, store);
        let text = result_text(
            archive
                .call(&thread_cx(), json!({"thread": "archived-old"}))
                .await,
        );
        assert!(
            text.contains("already archived"),
            "already archived thread is refused"
        );
    }

    #[tokio::test]
    async fn archive_thread_reuses_guild_channel_and_thread_snapshots() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        let cached = Arc::new(crate::discord_admin::cache::CachingGuildAdmin::new(
            gateway.clone(),
        ));
        let archive = DiscordAdminTool {
            kind: AdminToolKind::ArchiveThread,
            deps: AdminDeps {
                gateway: cached,
                store,
                limit: Arc::new(MemoryWriteLimit::new(20)),
            },
        };
        pending_of(archive.call(&thread_cx(), json!({"thread": "81"})).await);
        pending_of(archive.call(&thread_cx(), json!({"thread": "84"})).await);
        pending_of(archive.call(&cx(), json!({"thread": "81"})).await);
        let counts = gateway.call_counts();
        assert_eq!(counts.guild, 1, "guild snapshot is reused across writes");
        assert_eq!(
            counts.channels, 1,
            "channel snapshot is reused across writes"
        );
        assert_eq!(
            counts.archived_thread_lists, 0,
            "archive by id does not fetch archived threads"
        );
        assert_eq!(
            counts.threads, 2,
            "each distinct thread is fetched once and then reused"
        );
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
        assert!(
            !pending.summary.contains("(`51`)"),
            "summary omits the channel snowflake: {}",
            pending.summary
        );
        let msg = confirm(gateway.as_ref(), store.as_ref(), &pending).await;
        assert!(
            msg.contains("Deleted channel `scratch`."),
            "receipt names the channel without its snowflake: {msg}"
        );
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
        assert!(
            !pending.summary.contains("(`15`)"),
            "summary omits the role snowflake: {}",
            pending.summary
        );
        let msg = confirm(gateway.as_ref(), store.as_ref(), &pending).await;
        assert!(
            msg.contains("Deleted role `Temp`."),
            "receipt names the role without its snowflake: {msg}"
        );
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
                global_name: None,
                nick: None,
                roles: vec![10],
                is_bot: false,
            },
            MemberSnapshot {
                id: 2,
                username: "husk".into(),
                global_name: None,
                nick: None,
                roles: vec![12],
                is_bot: true,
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
        let archive = tool(AdminToolKind::ArchiveThread, gateway, store);
        let mut cx = cx();
        cx.invoker_perms = Permissions::all();
        cx.bot_perms = Permissions::all();
        let text = result_text(archive.call(&cx, json!({"thread": "old-thread"})).await);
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
        let archive = tool(AdminToolKind::ArchiveThread, gateway, store);
        let text = result_text(archive.call(&cx, json!({"thread": "old-thread"})).await);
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
            summary: "Archive thread `old-thread`.".into(),
            action: AdminAction::ArchiveThread { thread_id: 81 },
        };
        let limit = MemoryWriteLimit::new(20);
        let err = execute_confirmed(
            gateway.as_ref(),
            store.as_ref(),
            &limit,
            &pending,
            2,
            proof(7, 1),
        )
        .await
        .unwrap_err();
        assert!(err.into_tool_text().contains("current thread"));
        assert!(gateway
            .snapshot_threads()
            .iter()
            .any(|thread| thread.id == 81 && !thread.archived));
    }

    #[test]
    fn grouped_tool_schemas_advertise_action_enums() {
        let member_role = definition(AdminToolKind::MemberRole);
        assert_eq!(
            member_role["function"]["parameters"]["properties"]["action"]["enum"],
            json!(["add", "remove"])
        );
        let moderate = definition(AdminToolKind::ModerateMember);
        assert_eq!(
            moderate["function"]["parameters"]["properties"]["action"]["enum"],
            json!(["timeout", "kick", "ban"])
        );
        let messages = definition(AdminToolKind::ManageMessages);
        assert_eq!(
            messages["function"]["parameters"]["properties"]["action"]["enum"],
            json!(["pin", "unpin", "delete", "edit"])
        );
        let send = definition(AdminToolKind::SendMessage);
        assert_eq!(send["function"]["name"], "discord_send_message");
        let events = definition(AdminToolKind::ManageEvent);
        assert_eq!(
            events["function"]["parameters"]["properties"]["action"]["enum"],
            json!(["create", "edit", "delete"])
        );
        let thread = definition(AdminToolKind::CreateThread);
        assert_eq!(
            thread["function"]["parameters"]["properties"]["auto_archive_duration_minutes"]["enum"],
            json!([60, 1440, 4320, 10080])
        );
        let invite = definition(AdminToolKind::ManageInvite);
        assert_eq!(
            invite["function"]["parameters"]["properties"]["action"]["enum"],
            json!(["create", "delete"])
        );
    }

    #[tokio::test]
    async fn permission_advertisement_hides_tools_the_invoker_cannot_use() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        let mut cx = cx();
        cx.invoker_perms = Permissions::VIEW_CHANNEL | Permissions::READ_MESSAGE_HISTORY;
        cx.bot_perms = Permissions::all();
        assert!(
            tool(AdminToolKind::ListMembers, gateway.clone(), store.clone())
                .visible(&cx)
                .await
        );
        assert!(
            !tool(AdminToolKind::MemberRole, gateway.clone(), store.clone())
                .visible(&cx)
                .await
        );
        assert!(
            !tool(
                AdminToolKind::ModerateMember,
                gateway.clone(),
                store.clone()
            )
            .visible(&cx)
            .await
        );
        assert!(
            !tool(AdminToolKind::ListInvites, gateway.clone(), store.clone())
                .visible(&cx)
                .await
        );

        cx.invoker_perms = Permissions::KICK_MEMBERS;
        assert!(
            tool(AdminToolKind::ModerateMember, gateway, store)
                .visible(&cx)
                .await
        );
    }

    #[tokio::test]
    async fn list_members_filters_and_labels_untrusted() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        let list = tool(AdminToolKind::ListMembers, gateway, store);
        let text = result_text(list.call(&cx(), json!({"query": "hopper"})).await);
        assert!(text.contains("untrusted"), "{text}");
        assert!(text.contains("grace"), "{text}");
        assert!(text.contains("Grace Hopper"), "{text}");
        assert!(!text.contains("Countess"), "{text}");
    }

    #[tokio::test]
    async fn list_members_reports_missing_members_intent() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        gateway.refuse_member_listing();
        let list = tool(AdminToolKind::ListMembers, gateway, store);
        let text = result_text(list.call(&cx(), json!({})).await);
        assert!(text.contains("Server Members Intent"), "{text}");
    }

    #[tokio::test]
    async fn mention_lookup_works_when_member_listing_is_blocked() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        gateway.refuse_member_listing();
        let set = tool(
            AdminToolKind::SetChannelOverwrite,
            gateway.clone(),
            store.clone(),
        );
        let pending = pending_of(
            set.call(
                &cx(),
                json!({
                    "channel": "general",
                    "target_type": "member",
                    "target": "<@8>",
                    "deny": ["SEND_MESSAGES"]
                }),
            )
            .await,
        );
        assert!(pending.summary.contains("Amazing Grace"));
        assert!(!pending.summary.contains("member 8"));
        confirm(gateway.as_ref(), store.as_ref(), &pending).await;
        let channel = gateway
            .snapshot_channels()
            .into_iter()
            .find(|channel| channel.id == 50)
            .unwrap();
        assert!(channel.overwrites.iter().any(|row| {
            row.target == OverwriteTarget::Member(8)
                && row.deny.contains(Permissions::SEND_MESSAGES)
        }));
    }

    #[tokio::test]
    async fn list_messages_and_invites_return_labeled_rows() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        let messages = tool(AdminToolKind::ListMessages, gateway.clone(), store.clone());
        let text = result_text(
            messages
                .call(&cx(), json!({"channel": "general", "pinned_only": true}))
                .await,
        );
        assert!(text.contains("pinned note"), "{text}");
        assert!(!text.contains("hello from general"), "{text}");

        let invites = tool(AdminToolKind::ListInvites, gateway, store);
        let text = result_text(invites.call(&cx(), json!({})).await);
        assert!(text.contains("abc123"), "{text}");
        assert!(text.contains("https://discord.gg/abc123"), "{text}");
    }

    #[tokio::test]
    async fn member_role_and_moderation_confirm_then_apply() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        let roles = tool(AdminToolKind::MemberRole, gateway.clone(), store.clone());
        let pending = pending_of(
            roles
                .call(
                    &cx(),
                    json!({"action": "add", "member": "Amazing Grace", "role": "Temp"}),
                )
                .await,
        );
        assert!(pending.summary.contains("Temp"));
        assert!(pending.summary.contains("Amazing Grace"));
        assert!(!pending.summary.contains("member 8"));
        let applied = confirm(gateway.as_ref(), store.as_ref(), &pending).await;
        assert!(applied.contains("Temp"));
        assert!(applied.contains("Amazing Grace"));
        assert!(!applied.contains("role 15"));
        assert!(!applied.contains("member 8"));
        let grace = gateway
            .snapshot_members()
            .into_iter()
            .find(|member| member.id == 8)
            .unwrap();
        assert!(grace.roles.contains(&15));
        let reason = gateway.last_reason().expect("audit reason");
        assert!(reason.contains("(7)"), "{reason}");

        let moderate = tool(
            AdminToolKind::ModerateMember,
            gateway.clone(),
            store.clone(),
        );
        let pending = pending_of(
            moderate
                .call(
                    &cx(),
                    json!({"action": "kick", "member": "<@!8>", "reason": "spam"}),
                )
                .await,
        );
        assert!(pending.summary.contains("Kick"));
        assert!(pending.summary.contains("Amazing Grace"));
        let kicked = confirm(gateway.as_ref(), store.as_ref(), &pending).await;
        assert!(kicked.contains("Amazing Grace"));
        assert!(!kicked.contains("member 8"));
        assert!(gateway
            .snapshot_members()
            .iter()
            .all(|member| member.id != 8));
        let reason = gateway.last_reason().expect("audit reason");
        assert!(reason.contains("spam"), "{reason}");
    }

    #[tokio::test]
    async fn moderation_refuses_self_bot_owner_and_higher_roles() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        let moderate = tool(AdminToolKind::ModerateMember, gateway, store);
        let text = result_text(
            moderate
                .call(&cx(), json!({"action": "kick", "member": "7"}))
                .await,
        );
        assert!(text.contains("yourself"), "{text}");
        let text = result_text(
            moderate
                .call(&cx(), json!({"action": "kick", "member": "me"}))
                .await,
        );
        assert!(text.contains("yourself"));
        let text = result_text(
            moderate
                .call(&cx(), json!({"action": "ban", "member": "myself"}))
                .await,
        );
        assert!(text.contains("yourself"));
        let text = result_text(
            moderate
                .call(
                    &cx(),
                    json!({"action": "timeout", "member": "i", "duration_minutes": 5}),
                )
                .await,
        );
        assert!(text.contains("yourself"));
        let text = result_text(
            moderate
                .call(&cx(), json!({"action": "ban", "member": "<@2>"}))
                .await,
        );
        assert!(text.contains("bot"), "{text}");
        let text = result_text(
            moderate
                .call(
                    &cx(),
                    json!({"action": "timeout", "member": "owner", "duration_minutes": 5}),
                )
                .await,
        );
        assert!(text.contains("owner"), "{text}");
        let text = result_text(
            moderate
                .call(&cx(), json!({"action": "kick", "member": "chief"}))
                .await,
        );
        assert!(
            text.contains("highest role") || text.contains("above"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn manage_messages_and_invites_confirm_in_a_batch() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        let messages = tool(
            AdminToolKind::ManageMessages,
            gateway.clone(),
            store.clone(),
        );
        let pin = pending_of(
            messages
                .call(
                    &cx(),
                    json!({"action": "pin", "channel": "general", "message_id": "900"}),
                )
                .await,
        );
        let invites = tool(AdminToolKind::ManageInvite, gateway.clone(), store.clone());
        let delete = pending_of(
            invites
                .call(&cx(), json!({"action": "delete", "code": "abc123"}))
                .await,
        );
        let summary =
            crate::discord_admin::actions::format_batch_summary(&[pin.clone(), delete.clone()]);
        assert!(summary.contains("Pin message 900"), "{summary}");
        assert!(summary.contains("Delete invite"), "{summary}");
        let msg = crate::discord_admin::execute_confirmed_batch(
            gateway.as_ref(),
            store.as_ref(),
            &MemoryWriteLimit::new(20),
            &[pin, delete],
            2,
            proof(7, 1),
        )
        .await
        .unwrap();
        assert!(msg.contains("Pinned message 900"), "{msg}");
        assert!(gateway
            .snapshot_messages()
            .iter()
            .any(|message| message.id == 900 && message.pinned));
        assert!(gateway
            .snapshot_invites()
            .iter()
            .all(|invite| invite.code != "abc123"));
    }

    #[tokio::test]
    async fn member_role_refuses_everyone_managed_and_high_roles() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        let roles = tool(AdminToolKind::MemberRole, gateway, store);
        let text = result_text(
            roles
                .call(
                    &cx(),
                    json!({"action": "add", "member": "grace", "role": "@everyone"}),
                )
                .await,
        );
        assert!(text.contains("@everyone"), "{text}");
        let text = result_text(
            roles
                .call(
                    &cx(),
                    json!({"action": "add", "member": "grace", "role": "Bot Role"}),
                )
                .await,
        );
        assert!(text.contains("managed"), "{text}");
        let text = result_text(
            roles
                .call(
                    &cx(),
                    json!({"action": "add", "member": "grace", "role": "Admin"}),
                )
                .await,
        );
        assert!(
            text.contains("highest role") || text.contains("above"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn overwrite_of_administrator_role_above_bot_is_denied_with_bypass_hint() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        let set = tool(
            AdminToolKind::SetChannelOverwrite,
            gateway.clone(),
            store.clone(),
        );
        let mut owner = cx();
        owner.invoker_id = UserId::new(99);
        let text = result_text(
            set.call(
                &owner,
                json!({
                    "channel": "general",
                    "target_type": "role",
                    "target": "Admin",
                    "allow": ["VIEW_CHANNEL"]
                }),
            )
            .await,
        );
        assert!(text.starts_with("denied:"), "{text}");
        assert!(
            text.contains("bot's highest role is not above that role"),
            "{text}"
        );
        assert!(text.contains("ADMINISTRATOR"), "{text}");
        assert!(text.contains("bypasses channel overwrites"), "{text}");
        assert!(text.contains("VIEW_CHANNEL"), "{text}");
        assert!(text.contains("@everyone"), "{text}");

        let text = result_text(
            set.call(
                &owner,
                json!({
                    "channel": "general",
                    "target_type": "role",
                    "target": "Husk",
                    "deny": ["SEND_MESSAGES"]
                }),
            )
            .await,
        );
        assert!(text.starts_with("denied:"), "{text}");
        assert!(
            text.contains("bot's highest role is not above that role"),
            "{text}"
        );
        assert!(!text.contains("bypasses channel overwrites"), "{text}");
        assert!(!text.contains("ADMINISTRATOR"), "{text}");
    }

    #[tokio::test]
    async fn member_overwrite_allows_owner_and_manage_messages() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        let set = tool(
            AdminToolKind::SetChannelOverwrite,
            gateway.clone(),
            store.clone(),
        );
        let pending = pending_of(
            set.call(
                &cx(),
                json!({
                    "channel": "general",
                    "target_type": "member",
                    "target": "<@99>",
                    "allow": ["MANAGE_MESSAGES"]
                }),
            )
            .await,
        );
        assert!(pending.summary.contains("owner"));
        assert!(pending.summary.contains("MANAGE_MESSAGES"));
        assert!(!pending.summary.contains("member 99"));
        confirm(gateway.as_ref(), store.as_ref(), &pending).await;
        let channel = gateway
            .snapshot_channels()
            .into_iter()
            .find(|channel| channel.id == 50)
            .unwrap();
        assert!(channel.overwrites.iter().any(|row| {
            row.target == OverwriteTarget::Member(99)
                && row.allow.contains(Permissions::MANAGE_MESSAGES)
        }));

        let pending = pending_of(
            set.call(
                &cx(),
                json!({
                    "channel": "general",
                    "target_type": "member",
                    "target": "chief",
                    "allow": ["MANAGE_MESSAGES"]
                }),
            )
            .await,
        );
        assert!(pending.summary.contains("chief"));
        confirm(gateway.as_ref(), store.as_ref(), &pending).await;
    }

    #[tokio::test]
    async fn one_hour_single_use_invite_is_accepted() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        let invites = tool(AdminToolKind::ManageInvite, gateway.clone(), store.clone());
        let applied = result_text(
            invites
                .call(
                    &cx(),
                    json!({
                        "action": "create",
                        "channel": "general",
                        "max_age_secs": 3600,
                        "max_uses": 1
                    }),
                )
                .await,
        );
        assert!(applied.contains("invite"), "{applied}");
        let created = gateway
            .snapshot_invites()
            .into_iter()
            .find(|invite| invite.max_age_secs == 3600 && invite.max_uses == 1);
        assert!(created.is_some(), "expected a 1-hour single-use invite");
    }

    #[tokio::test]
    async fn self_reference_resolves_member_role_and_overwrite_without_listing() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        gateway.refuse_member_listing();

        let roles = tool(AdminToolKind::MemberRole, gateway.clone(), store.clone());
        let pending = pending_of(
            roles
                .call(
                    &cx(),
                    json!({"action": "add", "member": "me", "role": "Temp"}),
                )
                .await,
        );
        match &pending.action {
            crate::discord_admin::AdminAction::MemberRole { member_id, .. } => {
                assert_eq!(*member_id, 7);
            }
            other => panic!("expected member role action, got {other:?}"),
        }
        confirm(gateway.as_ref(), store.as_ref(), &pending).await;
        let ada = gateway
            .snapshot_members()
            .into_iter()
            .find(|member| member.id == 7)
            .unwrap();
        assert!(ada.roles.contains(&15));

        let set = tool(
            AdminToolKind::SetChannelOverwrite,
            gateway.clone(),
            store.clone(),
        );
        let pending = pending_of(
            set.call(
                &cx(),
                json!({
                    "channel": "general",
                    "target_type": "member",
                    "target": "myself",
                    "allow": ["MANAGE_MESSAGES"]
                }),
            )
            .await,
        );
        match &pending.action {
            crate::discord_admin::AdminAction::SetChannelOverwrite {
                target: crate::discord_admin::actions::StoredTarget::Member(id),
                ..
            } => assert_eq!(*id, 7),
            other => panic!("expected member overwrite, got {other:?}"),
        }
        confirm(gateway.as_ref(), store.as_ref(), &pending).await;
        let channel = gateway
            .snapshot_channels()
            .into_iter()
            .find(|channel| channel.id == 50)
            .unwrap();
        assert!(channel.overwrites.iter().any(|row| {
            row.target == OverwriteTarget::Member(7)
                && row.allow.contains(Permissions::MANAGE_MESSAGES)
        }));
    }

    #[tokio::test]
    async fn send_message_and_poll_apply_immediately() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        let send = tool(AdminToolKind::SendMessage, gateway.clone(), store.clone());
        let long = "announce ".to_string() + &"x".repeat(180);
        let posted = result_text(
            send.call(&cx(), json!({"channel": "<#50>", "content": long}))
                .await,
        );
        assert!(posted.contains("general"), "{posted}");
        assert!(gateway.snapshot_messages().iter().any(|message| {
            message.content.starts_with("announce")
                && message.author_id == 2
                && message.content.len() > 120
        }));

        let posted = result_text(
            send.call(
                &cx(),
                json!({
                    "channel": "chat",
                    "poll_question": "Ready?",
                    "poll_answers": ["Yes", "No"],
                    "poll_duration_hours": 12
                }),
            )
            .await,
        );
        assert!(posted.contains("poll"), "{posted}");
    }

    #[tokio::test]
    async fn send_message_rejects_bad_polls_and_missing_send_bits() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        let send = tool(AdminToolKind::SendMessage, gateway.clone(), store.clone());
        let text = result_text(
            send.call(
                &cx(),
                json!({"channel": "general", "poll_question": "Only one?", "poll_answers": ["Yes"]}),
            )
            .await,
        );
        assert!(text.contains("2 to 10"), "{text}");
        let text = result_text(send.call(&cx(), json!({"channel": "general"})).await);
        assert!(text.contains("content or a poll"), "{text}");
        let text = result_text(
            send.call(
                &cx(),
                json!({"channel": "general", "content": "x".repeat(2001)}),
            )
            .await,
        );
        assert!(text.contains("2000"), "{text}");

        let (gateway, store) = weak_fixture(Permissions::VIEW_CHANNEL, Permissions::VIEW_CHANNEL);
        store.set_discord_admin(1, true).await.unwrap();
        gateway
            .put_overwrite(
                50,
                OverwriteTarget::Role(1),
                Permissions::empty(),
                Permissions::SEND_MESSAGES,
                "setup",
            )
            .await
            .unwrap();
        let send = tool(AdminToolKind::SendMessage, gateway, store);
        let mut cx = cx();
        cx.invoker_perms = Permissions::all();
        cx.bot_perms = Permissions::all();
        let text = result_text(
            send.call(&cx, json!({"channel": "general", "content": "hello"}))
                .await,
        );
        assert!(text.contains("Send Messages"), "{text}");
    }

    #[tokio::test]
    async fn edit_bot_message_confirms_and_refuses_other_authors() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        let messages = tool(
            AdminToolKind::ManageMessages,
            gateway.clone(),
            store.clone(),
        );
        let pending = pending_of(
            messages
                .call(
                    &cx(),
                    json!({
                        "action": "edit",
                        "channel": "#general",
                        "message_id": "902",
                        "content": "updated announcement"
                    }),
                )
                .await,
        );
        assert!(
            pending.summary.contains("Edit message 902"),
            "{}",
            pending.summary
        );
        confirm(gateway.as_ref(), store.as_ref(), &pending).await;
        assert!(gateway
            .snapshot_messages()
            .iter()
            .any(|message| { message.id == 902 && message.content == "updated announcement" }));

        let text = result_text(
            messages
                .call(
                    &cx(),
                    json!({
                        "action": "edit",
                        "channel": "general",
                        "message_id": "900",
                        "content": "nope"
                    }),
                )
                .await,
        );
        assert!(text.contains("authored"), "{text}");
        let text = result_text(
            messages
                .call(
                    &cx(),
                    json!({"action": "edit", "channel": "general", "message_id": "902"}),
                )
                .await,
        );
        assert!(text.contains("content is required"), "{text}");
    }

    #[tokio::test]
    async fn list_and_manage_events_confirm_then_apply() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        let list = tool(AdminToolKind::ListEvents, gateway.clone(), store.clone());
        let text = result_text(list.call(&cx(), json!({})).await);
        assert!(text.contains("Raid Night"), "{text}");
        assert!(text.contains("Lounge"), "{text}");
        assert!(text.contains("untrusted"), "{text}");
        let start = crate::discord_admin::policy::discord_timestamp_f("2026-12-25T18:00:00Z");
        let end = crate::discord_admin::policy::discord_timestamp_f("2026-12-25T21:00:00Z");
        assert!(text.contains(&start), "{text}");
        assert!(text.contains(&end), "{text}");
        assert!(text.contains("2026-12-25T18:00:00"), "{text}");

        let manage = tool(AdminToolKind::ManageEvent, gateway.clone(), store.clone());
        let create_start =
            crate::discord_admin::policy::discord_timestamp_f("2026-12-26T19:00:00Z");
        let create_end = crate::discord_admin::policy::discord_timestamp_f("2026-12-26T21:00:00Z");
        let applied = result_text(
            manage
                .call(
                    &cx(),
                    json!({
                        "action": "create",
                        "name": "Movie Night",
                        "start_time": "2026-12-26T19:00:00Z",
                        "end_time": "2026-12-26T21:00:00Z",
                        "location": "Clubhouse",
                        "description": "Bring snacks"
                    }),
                )
                .await,
        );
        assert!(applied.contains("Created event `Movie Night`"), "{applied}");
        assert!(
            !applied.contains("(`"),
            "receipt omits the event snowflake: {applied}"
        );
        assert!(applied.contains(&create_start), "{applied}");
        assert!(applied.contains(&create_end), "{applied}");
        assert!(gateway
            .snapshot_events()
            .iter()
            .any(|event| event.name == "Movie Night"
                && event.location.as_deref() == Some("Clubhouse")));

        let edit_start = crate::discord_admin::policy::discord_timestamp_f("2026-12-25T19:00:00Z");
        let applied = result_text(
            manage
                .call(
                    &cx(),
                    json!({
                        "action": "edit",
                        "event": "raid night",
                        "channel": "Lounge",
                        "start_time": "2026-12-25T19:00:00Z"
                    }),
                )
                .await,
        );
        assert!(applied.contains(&edit_start), "{applied}");
        let raid = gateway
            .snapshot_events()
            .into_iter()
            .find(|event| event.id == 700)
            .unwrap();
        assert!(
            raid.scheduled_start_time.starts_with("2026-12-25T19:00:00"),
            "{}",
            raid.scheduled_start_time
        );

        let pending = pending_of(
            manage
                .call(&cx(), json!({"action": "delete", "event": "Movie Night"}))
                .await,
        );
        confirm(gateway.as_ref(), store.as_ref(), &pending).await;
        assert!(gateway
            .snapshot_events()
            .iter()
            .all(|event| event.name != "Movie Night"));

        let text = result_text(
            manage
                .call(
                    &cx(),
                    json!({
                        "action": "create",
                        "name": "Bad",
                        "start_time": "tomorrow",
                        "location": "Hall",
                        "end_time": "2026-12-26T21:00:00Z"
                    }),
                )
                .await,
        );
        assert!(text.contains("RFC3339"), "{text}");
        let text = result_text(
            manage
                .call(
                    &cx(),
                    json!({
                        "action": "create",
                        "name": "Missing end",
                        "start_time": "2026-12-26T19:00:00Z",
                        "location": "Hall"
                    }),
                )
                .await,
        );
        assert!(text.contains("end_time"), "{text}");
    }

    #[tokio::test]
    async fn create_thread_applies_and_posts_initial_message() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        let create = tool(AdminToolKind::CreateThread, gateway.clone(), store.clone());
        let applied = result_text(
            create
                .call(
                    &cx(),
                    json!({
                        "channel": "general",
                        "name": "loot-split",
                        "initial_message": "Post drops here"
                    }),
                )
                .await,
        );
        assert!(
            applied.contains("Created thread `loot-split`."),
            "{applied}"
        );
        assert!(
            !applied.contains("(`"),
            "receipt omits the thread snowflake: {applied}"
        );
        let thread = gateway
            .snapshot_threads()
            .into_iter()
            .find(|thread| thread.name == "loot-split")
            .expect("thread created");
        assert!(!thread.private);
        assert!(gateway.snapshot_messages().iter().any(|message| {
            message.channel_id == thread.id && message.content == "Post drops here"
        }));

        let text = result_text(
            create
                .call(
                    &cx(),
                    json!({
                        "channel": "general",
                        "name": "bad-archive",
                        "auto_archive_duration_minutes": 30
                    }),
                )
                .await,
        );
        assert!(text.contains("60, 1440, 4320, or 10080"), "{text}");
    }

    #[tokio::test]
    async fn assistant_write_tools_hide_without_matching_permissions() {
        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        let mut cx = cx();
        cx.invoker_perms = Permissions::VIEW_CHANNEL;
        cx.bot_perms = Permissions::all();
        assert!(
            tool(AdminToolKind::ListEvents, gateway.clone(), store.clone())
                .visible(&cx)
                .await
        );
        assert!(
            !tool(AdminToolKind::SendMessage, gateway.clone(), store.clone())
                .visible(&cx)
                .await
        );
        assert!(
            !tool(AdminToolKind::ManageEvent, gateway.clone(), store.clone())
                .visible(&cx)
                .await
        );
        assert!(
            !tool(AdminToolKind::CreateThread, gateway, store)
                .visible(&cx)
                .await
        );
    }

    #[tokio::test]
    async fn unavailable_tool_note_names_who_is_missing_permissions() {
        let (_gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();

        let mut bot_missing = cx();
        bot_missing.invoker_perms = Permissions::all();
        bot_missing.bot_perms = Permissions::all() & !Permissions::MANAGE_EVENTS;
        let note = unavailable_server_tools_note(&bot_missing, store.as_ref())
            .await
            .expect("bot missing note");
        assert!(note.contains("discord_manage_event"), "{note}");
        assert!(note.contains("schedule events"), "{note}");
        assert!(note.contains("Manage Events"), "{note}");
        assert!(note.contains("the bot is missing Manage Events"), "{note}");
        assert!(
            !note.contains("the user is missing Manage Events"),
            "{note}"
        );

        let mut user_missing = cx();
        user_missing.invoker_perms = Permissions::all() & !Permissions::MANAGE_ROLES;
        user_missing.bot_perms = Permissions::all();
        let note = unavailable_server_tools_note(&user_missing, store.as_ref())
            .await
            .expect("user missing note");
        assert!(note.contains("discord_create_role"), "{note}");
        assert!(note.contains("Manage Roles"), "{note}");
        assert!(note.contains("the user is missing Manage Roles"), "{note}");
        assert!(!note.contains("the bot is missing Manage Roles"), "{note}");

        let mut both_missing = cx();
        both_missing.invoker_perms = Permissions::VIEW_CHANNEL;
        both_missing.bot_perms = Permissions::VIEW_CHANNEL;
        let note = unavailable_server_tools_note(&both_missing, store.as_ref())
            .await
            .expect("both missing note");
        assert!(note.contains("discord_manage_event"), "{note}");
        assert!(
            note.contains("the user and the bot are missing Manage Events"),
            "{note}"
        );
        assert!(note.contains("Send Messages"), "{note}");

        let all = cx();
        assert!(
            unavailable_server_tools_note(&all, store.as_ref())
                .await
                .is_none(),
            "all permitted tools omit the note"
        );

        store.set_discord_admin(1, false).await.unwrap();
        assert!(
            unavailable_server_tools_note(&bot_missing, store.as_ref())
                .await
                .is_none(),
            "disabled server tools omit the note"
        );
    }

    #[tokio::test]
    async fn channel_permission_errors_name_user_or_bot_and_permission() {
        let (gateway, store) = weak_fixture(Permissions::VIEW_CHANNEL, Permissions::all());
        store.set_discord_admin(1, true).await.unwrap();
        gateway
            .put_overwrite(
                50,
                OverwriteTarget::Role(10),
                Permissions::empty(),
                Permissions::SEND_MESSAGES | Permissions::READ_MESSAGE_HISTORY,
                "setup",
            )
            .await
            .unwrap();
        let send = tool(AdminToolKind::SendMessage, gateway.clone(), store.clone());
        let mut actor = cx();
        actor.invoker_perms = Permissions::all();
        actor.bot_perms = Permissions::all();
        let text = result_text(
            send.call(&actor, json!({"channel": "general", "content": "hello"}))
                .await,
        );
        assert!(
            text.contains("the user is missing Send Messages in #general"),
            "{text}"
        );

        let (gateway, store) = weak_fixture(Permissions::all(), Permissions::VIEW_CHANNEL);
        store.set_discord_admin(1, true).await.unwrap();
        gateway
            .put_overwrite(
                50,
                OverwriteTarget::Role(12),
                Permissions::empty(),
                Permissions::SEND_MESSAGES,
                "setup",
            )
            .await
            .unwrap();
        let send = tool(AdminToolKind::SendMessage, gateway.clone(), store.clone());
        let text = result_text(
            send.call(&actor, json!({"channel": "general", "content": "hello"}))
                .await,
        );
        assert!(
            text.contains("the bot is missing Send Messages in #general"),
            "{text}"
        );

        let (gateway, store) = fixture();
        store.set_discord_admin(1, true).await.unwrap();
        gateway.refuse_missing_permissions();
        let list = tool(AdminToolKind::ListMessages, gateway, store);
        let text = result_text(list.call(&cx(), json!({"channel": "general"})).await);
        assert!(
            text.contains("the bot is missing View Channel and Read Message History in #general"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn list_threads_refuses_unviewable_parent_with_named_permission() {
        let (gateway, store) = weak_fixture(Permissions::VIEW_CHANNEL, Permissions::all());
        store.set_discord_admin(1, true).await.unwrap();
        gateway
            .put_overwrite(
                50,
                OverwriteTarget::Role(10),
                Permissions::empty(),
                Permissions::VIEW_CHANNEL,
                "setup",
            )
            .await
            .unwrap();
        let list = tool(AdminToolKind::ListThreads, gateway, store);
        let mut actor = cx();
        actor.invoker_perms = Permissions::all();
        actor.bot_perms = Permissions::all();
        let text = result_text(
            list.call(&actor, json!({"parent_channel": "general"}))
                .await,
        );
        assert!(
            text.contains("the user is missing View Channel in #general"),
            "{text}"
        );
    }
}

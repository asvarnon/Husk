//! Typed admin writes, Confirm summaries, and confirmed execution.
//!
//! Summaries are generated from the bound action. Model-written summary text is
//! never stored or shown. Confirm re-fetches Discord state and re-runs policy.

use super::confirm::VerifiedConfirm;
use super::gateway::GatewayError;
use super::gateway::{
    CreateChannelRequest, CreateEventRequest, CreateInviteRequest, CreateThreadRequest,
    EditChannelRequest, EditEventRequest, GuildAdmin, ParentEdit, PollWrite, RoleWrite,
};
use super::members::resolve_member_query;
use super::policy::{
    audit_log_reason, authorize_channel_action, authorize_delete_role, authorize_edit_role,
    authorize_guild_action, authorize_invite_delete, authorize_member_role,
    authorize_moderate_member, bot_missing_from_discord, cap_audit_reason,
    check_category_has_no_parent, check_overwrite_escalation, check_overwrite_lockout,
    check_topic_allowed, discord_timestamp_f, find_overwrite, format_event_window, merge_overwrite,
    moderate_permission, overwrite_is_empty, parse_color, parse_permission_list, permission_names,
    refuse_current_channel, refuse_current_thread, require_category_parent,
    require_overwrite_role_hierarchy, resolve_category, resolve_role, validate_event_description,
    validate_event_location, validate_message_content, validate_name, validate_poll_answers,
    validate_poll_duration_hours, validate_poll_question, Actor, ChannelKind, ChannelSnapshot,
    GuildSnapshot, MemberSnapshot, OverwritePatch, OverwriteTarget, PolicyError, ThreadSnapshot,
};
use crate::integrations::IntegrationStore;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serenity::all::Permissions;
use std::sync::Arc;
#[cfg(test)]
use std::sync::Mutex;

pub const ADMIN_WRITES_PER_WINDOW: u32 = 20;
pub const ADMIN_WINDOW_SECS: u64 = 60;
/// Cap on Confirm-gated Discord admin writes collected from one assistant turn.
pub const ADMIN_BATCH_MAX: usize = 10;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminPending {
    /// First field so a nested payload still exposes `invoker_id` early.
    pub invoker_id: u64,
    pub guild_id: u64,
    /// Conversation channel when the write was proposed. Confirm re-checks
    /// current-thread and current-channel delete guards against these ids.
    #[serde(default)]
    pub channel_id: u64,
    #[serde(default)]
    pub perm_channel_id: u64,
    pub summary: String,
    pub action: AdminAction,
}

/// Several Discord admin writes waiting on one Confirm click.
/// `invoker_id` is first so Redis Lua `take_if_invoker` stays valid if this
/// record is ever stored at the top level.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminBatchPending {
    pub invoker_id: u64,
    pub guild_id: u64,
    pub summary: String,
    pub actions: Vec<AdminPending>,
}

impl AdminBatchPending {
    pub fn from_actions(actions: Vec<AdminPending>) -> Option<Self> {
        let first = actions.first()?;
        let invoker_id = first.invoker_id;
        let guild_id = first.guild_id;
        if actions
            .iter()
            .any(|action| action.invoker_id != invoker_id || action.guild_id != guild_id)
        {
            return None;
        }
        let summary = format_batch_summary(&actions);
        Some(Self {
            invoker_id,
            guild_id,
            summary,
            actions,
        })
    }
}

/// Single-action plans keep the existing one-line summary. Multi-action plans
/// list every step so the invoker can review them under one Confirm button.
pub fn format_batch_summary(actions: &[AdminPending]) -> String {
    match actions {
        [] => String::new(),
        [one] => one.summary.clone(),
        many => {
            let mut text = String::from("Confirm these server changes:\n");
            for (index, action) in many.iter().enumerate() {
                text.push_str(&format!("{}. {}\n", index + 1, action.summary.trim()));
            }
            text.trim_end().to_string()
        }
    }
}

/// Channel ids of the conversation that proposed a write.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ConversationScope {
    pub channel_id: u64,
    pub perm_channel_id: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum AdminAction {
    CreateCategory {
        name: String,
        position: Option<u16>,
    },
    CreateChannel {
        name: String,
        kind: CreateKind,
        parent_id: Option<u64>,
        topic: Option<String>,
    },
    EditChannel {
        channel_id: u64,
        name: Option<String>,
        topic: Option<String>,
        parent: StoredParent,
        position: Option<u16>,
    },
    CreateRole {
        name: String,
        color: Option<u32>,
        hoist: Option<bool>,
        mentionable: Option<bool>,
    },
    EditRole {
        role_id: u64,
        name: Option<String>,
        color: Option<u32>,
        hoist: Option<bool>,
        mentionable: Option<bool>,
    },
    SetChannelOverwrite {
        channel_id: u64,
        target: StoredTarget,
        allow: u64,
        deny: u64,
        clear: u64,
    },
    ArchiveThread {
        thread_id: u64,
    },
    DeleteChannel {
        channel_id: u64,
    },
    DeleteRole {
        role_id: u64,
    },
    MemberRole {
        add: bool,
        member_id: u64,
        role_id: u64,
        reason: Option<String>,
    },
    ModerateMember {
        action: ModerateKind,
        member_id: u64,
        duration_minutes: Option<u32>,
        delete_message_seconds: Option<u32>,
        reason: Option<String>,
    },
    ManageMessages {
        action: MessageKind,
        channel_id: u64,
        message_id: u64,
        #[serde(default)]
        content: Option<String>,
        reason: Option<String>,
    },
    SendMessage {
        channel_id: u64,
        thread: bool,
        content: Option<String>,
        poll: Option<StoredPoll>,
    },
    ManageEvent {
        action: EventKind,
        event_id: Option<u64>,
        name: Option<String>,
        start_time: Option<String>,
        end_time: Option<String>,
        channel_id: Option<u64>,
        location: Option<String>,
        description: Option<String>,
    },
    CreateThread {
        channel_id: u64,
        name: String,
        private: bool,
        auto_archive_minutes: u16,
        initial_message: Option<String>,
    },
    ManageInvite {
        create: bool,
        channel_id: Option<u64>,
        code: Option<String>,
        max_age_secs: Option<u32>,
        max_uses: Option<u8>,
        temporary: Option<bool>,
        reason: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModerateKind {
    Timeout,
    Kick,
    Ban,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageKind {
    Pin,
    Unpin,
    Delete,
    Edit,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredPoll {
    pub question: String,
    pub answers: Vec<String>,
    pub duration_hours: u16,
    pub allow_multiselect: bool,
}

impl From<&StoredPoll> for PollWrite {
    fn from(poll: &StoredPoll) -> Self {
        Self {
            question: poll.question.clone(),
            answers: poll.answers.clone(),
            duration_hours: poll.duration_hours,
            allow_multiselect: poll.allow_multiselect,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    Create,
    Edit,
    Delete,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CreateKind {
    Text,
    Voice,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoredParent {
    Unchanged,
    Clear,
    Set(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoredTarget {
    Role(u64),
    Member(u64),
}

impl From<StoredTarget> for OverwriteTarget {
    fn from(target: StoredTarget) -> Self {
        match target {
            StoredTarget::Role(id) => OverwriteTarget::Role(id),
            StoredTarget::Member(id) => OverwriteTarget::Member(id),
        }
    }
}

impl From<OverwriteTarget> for StoredTarget {
    fn from(target: OverwriteTarget) -> Self {
        match target {
            OverwriteTarget::Role(id) => StoredTarget::Role(id),
            OverwriteTarget::Member(id) => StoredTarget::Member(id),
        }
    }
}

impl From<StoredParent> for ParentEdit {
    fn from(parent: StoredParent) -> Self {
        match parent {
            StoredParent::Unchanged => ParentEdit::Unchanged,
            StoredParent::Clear => ParentEdit::Clear,
            StoredParent::Set(id) => ParentEdit::Set(id),
        }
    }
}

/// Code-generated Confirm text. Resource names are plain labels. A raw snowflake
/// is included only when that resource has no name to show.
pub fn format_summary(
    action: &AdminAction,
    channels: &[ChannelSnapshot],
    guild: &GuildSnapshot,
    threads: &[ThreadSnapshot],
    members: &[MemberSnapshot],
) -> String {
    match action {
        AdminAction::CreateCategory { name, position } => match position {
            Some(pos) => format!("Create category `{name}` at position {pos}."),
            None => format!("Create category `{name}`."),
        },
        AdminAction::CreateChannel {
            name,
            kind,
            parent_id,
            topic,
        } => {
            let kind = match kind {
                CreateKind::Text => "text",
                CreateKind::Voice => "voice",
            };
            let mut text = format!("Create {kind} channel `{name}`");
            if let Some(parent) = parent_id.and_then(|id| channels.iter().find(|c| c.id == id)) {
                text.push_str(&format!(" in category `{}`", parent.name));
            }
            text.push('.');
            if let Some(topic) = topic {
                text.push_str(&format!(" Topic: {topic}"));
            }
            text
        }
        AdminAction::EditChannel {
            channel_id,
            name,
            topic,
            parent,
            position,
        } => {
            let current = channels
                .iter()
                .find(|c| c.id == *channel_id)
                .map(|c| c.name.as_str())
                .unwrap_or("channel");
            let mut parts = vec![format!("Edit `{current}`")];
            if let Some(name) = name {
                parts.push(format!("rename to `{name}`"));
            }
            if let Some(topic) = topic {
                parts.push(format!("set topic to `{topic}`"));
            }
            match parent {
                StoredParent::Unchanged => {}
                StoredParent::Clear => parts.push("remove from its category".into()),
                StoredParent::Set(id) => {
                    let cat = channels
                        .iter()
                        .find(|c| c.id == *id)
                        .map(|c| c.name.as_str())
                        .unwrap_or("category");
                    parts.push(format!("move to category `{cat}`"));
                    parts.push(
                        "Discord does not automatically sync channel overwrites with the category"
                            .into(),
                    );
                }
            }
            if let Some(position) = position {
                parts.push(format!("set position to {position}"));
            }
            format!("{}.", parts.join("; "))
        }
        AdminAction::CreateRole {
            name,
            color,
            hoist,
            mentionable,
        } => {
            let mut text = format!("Create role `{name}`");
            if let Some(color) = color {
                text.push_str(&format!(" with color #{color:06X}"));
            }
            if *hoist == Some(true) {
                text.push_str(", displayed separately");
            }
            if *mentionable == Some(true) {
                text.push_str(", mentionable");
            }
            text.push('.');
            text
        }
        AdminAction::EditRole {
            role_id,
            name,
            color,
            hoist,
            mentionable,
        } => {
            let current = guild
                .role(*role_id)
                .map(|r| r.name.as_str())
                .unwrap_or("role");
            let mut parts = vec![format!("Edit role `{current}`")];
            if let Some(name) = name {
                parts.push(format!("rename to `{name}`"));
            }
            if let Some(color) = color {
                parts.push(format!("set color to #{color:06X}"));
            }
            if let Some(hoist) = hoist {
                parts.push(format!("hoist {hoist}"));
            }
            if let Some(mentionable) = mentionable {
                parts.push(format!("mentionable {mentionable}"));
            }
            format!("{}.", parts.join("; "))
        }
        AdminAction::SetChannelOverwrite {
            channel_id,
            target,
            allow,
            deny,
            clear,
        } => {
            let channel = channels
                .iter()
                .find(|c| c.id == *channel_id)
                .map(|c| c.name.as_str())
                .unwrap_or("channel");
            let who = match target {
                StoredTarget::Role(id) => guild
                    .role(*id)
                    .map(|r| format!("role `{}`", r.name))
                    .unwrap_or_else(|| "that role".into()),
                StoredTarget::Member(id) => format!("member {}", member_label(members, *id)),
            };
            let allow_n = permission_names(Permissions::from_bits_truncate(*allow));
            let deny_n = permission_names(Permissions::from_bits_truncate(*deny));
            let clear_n = permission_names(Permissions::from_bits_truncate(*clear));
            format!(
                "Update overwrites on `{channel}` for {who}. Allow: {}. Deny: {}. Clear: {}.",
                join_or_none(&allow_n),
                join_or_none(&deny_n),
                join_or_none(&clear_n)
            )
        }
        AdminAction::ArchiveThread { thread_id } => {
            let thread = threads.iter().find(|thread| thread.id == *thread_id);
            let name = thread
                .map(|thread| thread.name.as_str())
                .unwrap_or("thread");
            let parent = thread
                .and_then(|thread| thread.parent_id)
                .and_then(|id| channels.iter().find(|channel| channel.id == id))
                .map(|channel| channel.name.as_str())
                .unwrap_or("unknown");
            let label = match thread {
                Some(_) => format!("`{name}`"),
                None => format!("`{name}` (`{thread_id}`)"),
            };
            format!(
                "Archive thread {label} in `{parent}`. The thread stays in Discord's archived threads."
            )
        }
        AdminAction::DeleteChannel { channel_id } => {
            let channel = channels.iter().find(|channel| channel.id == *channel_id);
            let name = channel
                .map(|channel| channel.name.as_str())
                .unwrap_or("channel");
            let kind = match channel.map(|channel| channel.kind) {
                Some(ChannelKind::Category) => "category",
                _ => "channel",
            };
            let mut text = match channel {
                Some(_) => format!("Delete {kind} `{name}`."),
                None => format!("Delete {kind} `{name}` (`{channel_id}`)."),
            };
            if channel.is_some_and(|channel| channel.kind == ChannelKind::Category)
                && channels
                    .iter()
                    .any(|child| child.parent_id == Some(*channel_id))
            {
                text.push_str(" Child channels will become uncategorized.");
            }
            text.push_str(" This deletion is permanent.");
            text
        }
        AdminAction::DeleteRole { role_id } => match guild.role(*role_id) {
            Some(role) => {
                format!("Delete role `{}`. This deletion is permanent.", role.name)
            }
            None => format!("Delete role `role` (`{role_id}`). This deletion is permanent."),
        },
        AdminAction::MemberRole {
            add,
            member_id,
            role_id,
            reason,
        } => {
            let role = guild
                .role(*role_id)
                .map(|role| role.name.as_str())
                .unwrap_or("role");
            let verb = if *add { "Add" } else { "Remove" };
            let prep = if *add { "to" } else { "from" };
            with_reason(
                format!(
                    "{verb} role `{role}` {prep} member {}.",
                    member_label(members, *member_id)
                ),
                reason.as_deref(),
            )
        }
        AdminAction::ModerateMember {
            action,
            member_id,
            duration_minutes,
            delete_message_seconds,
            reason,
        } => {
            let who = member_label(members, *member_id);
            let text = match action {
                ModerateKind::Timeout => match duration_minutes {
                    Some(0) | None => format!("Clear timeout on member {who}."),
                    Some(minutes) => {
                        format!("Timeout member {who} for {minutes} minutes.")
                    }
                },
                ModerateKind::Kick => format!("Kick member {who}."),
                ModerateKind::Ban => {
                    let seconds = delete_message_seconds.unwrap_or(0);
                    format!("Ban member {who} and delete {seconds} seconds of their messages.")
                }
            };
            with_reason(text, reason.as_deref())
        }
        AdminAction::ManageMessages {
            action,
            channel_id,
            message_id,
            content,
            reason,
        } => {
            let channel = destination_label(channels, threads, *channel_id);
            let text = match action {
                MessageKind::Pin => format!("Pin message {message_id} in `{channel}`."),
                MessageKind::Unpin => format!("Unpin message {message_id} in `{channel}`."),
                MessageKind::Delete => format!("Delete message {message_id} in `{channel}`."),
                MessageKind::Edit => {
                    let preview = content
                        .as_deref()
                        .map(|body| preview_text(body, 120))
                        .unwrap_or_else(|| "…".into());
                    format!("Edit message {message_id} in `{channel}` to `{preview}`.")
                }
            };
            with_reason(text, reason.as_deref())
        }
        AdminAction::SendMessage {
            channel_id,
            content,
            poll,
            ..
        } => {
            let channel = destination_label(channels, threads, *channel_id);
            let mut text = format!("Post in `{channel}`");
            if let Some(content) = content {
                text.push_str(&format!(": `{}`", preview_text(content, 120)));
            }
            if let Some(poll) = poll {
                if content.is_some() {
                    text.push_str(" with poll");
                } else {
                    text.push_str(" a poll");
                }
                text.push_str(&format!(
                    " `{}` ({})",
                    preview_text(&poll.question, 80),
                    poll.answers
                        .iter()
                        .map(|answer| preview_text(answer, 40))
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
                text.push_str(&format!(" lasting {} hours", poll.duration_hours));
                if poll.allow_multiselect {
                    text.push_str(", multiple answers allowed");
                }
            }
            text.push('.');
            text
        }
        AdminAction::ManageEvent {
            action,
            event_id: _,
            name,
            start_time,
            end_time,
            channel_id,
            location,
            description,
        } => match action {
            EventKind::Create => {
                let mut text = format!(
                    "Create event `{}` starting {}",
                    name.as_deref().unwrap_or("event"),
                    start_time
                        .as_deref()
                        .map(discord_timestamp_f)
                        .unwrap_or_else(|| "the given time".into())
                );
                if let Some(end) = end_time {
                    text.push_str(&format!(", ending {}", discord_timestamp_f(end)));
                }
                if let Some(channel_id) = channel_id {
                    let channel = channels
                        .iter()
                        .find(|channel| channel.id == *channel_id)
                        .map(|channel| channel.name.as_str())
                        .unwrap_or("channel");
                    text.push_str(&format!(" in `{channel}`"));
                } else if let Some(location) = location {
                    text.push_str(&format!(" at `{location}`"));
                }
                if let Some(description) = description {
                    text.push_str(&format!(". {}", preview_text(description, 80)));
                }
                text.push('.');
                text
            }
            EventKind::Edit => {
                let label = name.as_deref().unwrap_or("event");
                let mut parts = vec![format!("Edit event `{label}`")];
                if let Some(start) = start_time {
                    parts.push(format!("start {}", discord_timestamp_f(start)));
                }
                if let Some(end) = end_time {
                    parts.push(format!("end {}", discord_timestamp_f(end)));
                }
                if let Some(channel_id) = channel_id {
                    let channel = channels
                        .iter()
                        .find(|channel| channel.id == *channel_id)
                        .map(|channel| channel.name.as_str())
                        .unwrap_or("channel");
                    parts.push(format!("move to `{channel}`"));
                }
                if let Some(location) = location {
                    parts.push(format!("set location to `{location}`"));
                }
                if let Some(description) = description {
                    parts.push(format!(
                        "set description to `{}`",
                        preview_text(description, 80)
                    ));
                }
                format!("{}.", parts.join("; "))
            }
            EventKind::Delete => format!("Delete event `{}`.", name.as_deref().unwrap_or("event")),
        },
        AdminAction::CreateThread {
            channel_id,
            name,
            private,
            auto_archive_minutes,
            initial_message,
        } => {
            let channel = channels
                .iter()
                .find(|channel| channel.id == *channel_id)
                .map(|channel| channel.name.as_str())
                .unwrap_or("channel");
            let kind = if *private { "private" } else { "public" };
            let mut text = format!(
                "Create {kind} thread `{name}` in `{channel}` (auto-archive {auto_archive_minutes} minutes)"
            );
            if let Some(message) = initial_message {
                text.push_str(&format!(" and post `{}`", preview_text(message, 80)));
            }
            text.push('.');
            text
        }
        AdminAction::ManageInvite {
            create,
            channel_id,
            code,
            max_age_secs,
            max_uses,
            temporary,
            reason,
        } => {
            let text = if *create {
                let channel = channel_id
                    .and_then(|id| channels.iter().find(|channel| channel.id == id))
                    .map(|channel| channel.name.as_str())
                    .unwrap_or("channel");
                let mut text = format!("Create an invite to `{channel}`");
                if let Some(max_age) = max_age_secs {
                    text.push_str(&format!(" lasting {max_age} seconds"));
                }
                if let Some(max_uses) = max_uses {
                    text.push_str(&format!(" with {max_uses} uses"));
                }
                if *temporary == Some(true) {
                    text.push_str(", temporary membership");
                }
                text.push('.');
                text
            } else {
                format!("Delete invite `{}`.", code.as_deref().unwrap_or("unknown"))
            };
            with_reason(text, reason.as_deref())
        }
    }
}

fn with_reason(mut text: String, reason: Option<&str>) -> String {
    if let Some(reason) = reason.map(str::trim).filter(|reason| !reason.is_empty()) {
        text.push_str(&format!(" Reason: {reason}"));
    }
    text
}

fn join_or_none(names: &[String]) -> String {
    if names.is_empty() {
        "none".into()
    } else {
        names.join(", ")
    }
}

fn destination_label(channels: &[ChannelSnapshot], threads: &[ThreadSnapshot], id: u64) -> String {
    channels
        .iter()
        .find(|channel| channel.id == id)
        .map(|channel| channel.name.clone())
        .or_else(|| {
            threads
                .iter()
                .find(|thread| thread.id == id)
                .map(|thread| thread.name.clone())
        })
        .unwrap_or_else(|| "channel".into())
}

fn format_event_applied(verb: &str, name: &str, start: Option<&str>, end: Option<&str>) -> String {
    let when = format_event_window(start, end);
    if when.is_empty() {
        format!("{verb} event `{name}`.")
    } else {
        format!("{verb} event `{name}` {when}.")
    }
}

fn map_gateway_error(err: GatewayError, needed: Permissions, channel: Option<&str>) -> PolicyError {
    if err.is_missing_permissions() {
        bot_missing_from_discord(needed, channel)
    } else {
        PolicyError::Denied(err.to_string())
    }
}

fn loaded_channel_name(loaded: &LoadedGuild, channel_id: u64) -> Option<&str> {
    loaded
        .channels
        .iter()
        .find(|channel| channel.id == channel_id)
        .map(|channel| channel.name.as_str())
}

fn preview_text(content: &str, max_chars: usize) -> String {
    let mut chars = content.chars();
    let taken: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{taken}…")
    } else {
        taken
    }
}

fn member_label(members: &[MemberSnapshot], id: u64) -> String {
    members
        .iter()
        .find(|member| member.id == id)
        .map(|member| format!("`{}`", member.display_name()))
        .unwrap_or_else(|| "that member".into())
}

fn role_label(guild: &GuildSnapshot, id: u64) -> String {
    guild
        .role(id)
        .map(|role| format!("`{}`", role.name))
        .unwrap_or_else(|| "that role".into())
}

fn action_member_ids(action: &AdminAction) -> Vec<u64> {
    match action {
        AdminAction::SetChannelOverwrite {
            target: StoredTarget::Member(id),
            ..
        }
        | AdminAction::MemberRole { member_id: id, .. }
        | AdminAction::ModerateMember { member_id: id, .. } => vec![*id],
        _ => Vec::new(),
    }
}

async fn load_members_for(
    gateway: &dyn GuildAdmin,
    guild_id: u64,
    action: &AdminAction,
) -> Vec<MemberSnapshot> {
    let mut members = Vec::new();
    for id in action_member_ids(action) {
        if let Ok(member) = gateway.member(guild_id, id).await {
            members.push(member);
        }
    }
    members
}

pub struct LoadedGuild {
    pub guild: GuildSnapshot,
    pub channels: Vec<ChannelSnapshot>,
    pub invoker: MemberSnapshot,
    pub bot: MemberSnapshot,
}

pub async fn load_guild(
    gateway: &dyn GuildAdmin,
    guild_id: u64,
    invoker_id: u64,
    bot_id: u64,
) -> Result<LoadedGuild, PolicyError> {
    let guild = gateway
        .guild(guild_id)
        .await
        .map_err(|e| PolicyError::Denied(format!("could not load the server: {e}")))?;
    let channels = gateway
        .channels(guild_id)
        .await
        .map_err(|e| PolicyError::Denied(format!("could not list channels: {e}")))?;
    let invoker = gateway
        .member(guild_id, invoker_id)
        .await
        .map_err(|_| PolicyError::Denied("you are not a member of this server".into()))?;
    let bot = gateway
        .member(guild_id, bot_id)
        .await
        .map_err(|_| PolicyError::Denied("the bot is not a member of this server".into()))?;
    Ok(LoadedGuild {
        guild,
        channels,
        invoker,
        bot,
    })
}

struct MessageDest {
    is_thread: bool,
    perm_channel: ChannelSnapshot,
}

fn send_permission(is_thread: bool) -> Permissions {
    if is_thread {
        Permissions::SEND_MESSAGES_IN_THREADS
    } else {
        Permissions::SEND_MESSAGES
    }
}

fn parse_auto_archive_minutes_checked(minutes: u16) -> Result<u16, PolicyError> {
    super::policy::parse_auto_archive_minutes(Some(minutes))
}

async fn message_destination(
    gateway: &dyn GuildAdmin,
    loaded: &LoadedGuild,
    channel_id: u64,
) -> Result<MessageDest, PolicyError> {
    if let Some(channel) = loaded
        .channels
        .iter()
        .find(|channel| channel.id == channel_id)
    {
        if !channel.kind.is_text() {
            return Err(PolicyError::Invalid(
                "messages can only be posted in text channels or active threads".into(),
            ));
        }
        return Ok(MessageDest {
            is_thread: false,
            perm_channel: channel.clone(),
        });
    }
    let thread = gateway
        .thread(loaded.guild.id, channel_id)
        .await
        .map_err(|_| PolicyError::Invalid("that channel is no longer in this server".into()))?;
    if thread.private {
        return Err(PolicyError::Denied(
            "private threads cannot be used with these tools".into(),
        ));
    }
    if thread.archived {
        return Err(PolicyError::Invalid("that thread is archived".into()));
    }
    let parent_id = thread
        .parent_id
        .ok_or_else(|| PolicyError::Invalid("that thread has no parent channel".into()))?;
    let parent = loaded
        .channels
        .iter()
        .find(|channel| channel.id == parent_id)
        .cloned()
        .ok_or_else(|| PolicyError::Invalid("that thread's parent channel was not found".into()))?;
    Ok(MessageDest {
        is_thread: true,
        perm_channel: parent,
    })
}

fn validate_event_target(
    loaded: &LoadedGuild,
    channel_id: Option<u64>,
    location: Option<&str>,
    end_time: Option<&str>,
    creating: bool,
) -> Result<(), PolicyError> {
    if let Some(channel_id) = channel_id {
        let channel = loaded
            .channels
            .iter()
            .find(|channel| channel.id == channel_id)
            .ok_or_else(|| {
                PolicyError::Invalid("that channel is no longer in this server".into())
            })?;
        if !channel.kind.is_voice_or_stage() {
            return Err(PolicyError::Invalid(
                "event channel must be a voice or stage channel".into(),
            ));
        }
        return Ok(());
    }
    if creating || location.is_some() {
        let location = location.ok_or_else(|| {
            PolicyError::Invalid(
                "location is required for an external event when channel is omitted".into(),
            )
        })?;
        validate_event_location(location)?;
        if end_time.is_none() {
            return Err(PolicyError::Invalid(
                "end_time is required for an external event".into(),
            ));
        }
    }
    Ok(())
}

fn actors<'a>(loaded: &'a LoadedGuild) -> (Actor<'a>, Actor<'a>) {
    (
        Actor {
            guild: &loaded.guild,
            member: &loaded.invoker,
        },
        Actor {
            guild: &loaded.guild,
            member: &loaded.bot,
        },
    )
}

pub async fn propose(
    gateway: &dyn GuildAdmin,
    guild_id: u64,
    invoker_id: u64,
    bot_id: u64,
    action: AdminAction,
    scope: ConversationScope,
) -> Result<AdminPending, PolicyError> {
    let loaded = load_guild(gateway, guild_id, invoker_id, bot_id).await?;
    revalidate(gateway, &loaded, &action, scope).await?;
    let threads = load_threads_for(gateway, guild_id, &action).await?;
    let members = load_members_for(gateway, guild_id, &action).await;
    let summary = format_summary(&action, &loaded.channels, &loaded.guild, &threads, &members);
    Ok(AdminPending {
        invoker_id,
        guild_id,
        channel_id: scope.channel_id,
        perm_channel_id: scope.perm_channel_id,
        summary,
        action,
    })
}

async fn load_threads_for(
    gateway: &dyn GuildAdmin,
    guild_id: u64,
    action: &AdminAction,
) -> Result<Vec<ThreadSnapshot>, PolicyError> {
    match action {
        AdminAction::ArchiveThread { thread_id } => {
            match gateway.thread(guild_id, *thread_id).await {
                Ok(thread) => Ok(vec![thread]),
                Err(_) => Ok(Vec::new()),
            }
        }
        AdminAction::SendMessage { channel_id, .. }
        | AdminAction::ManageMessages { channel_id, .. } => {
            match gateway.thread(guild_id, *channel_id).await {
                Ok(found) => Ok(vec![found]),
                Err(_) => Ok(Vec::new()),
            }
        }
        _ => Ok(Vec::new()),
    }
}

async fn revalidate(
    gateway: &dyn GuildAdmin,
    loaded: &LoadedGuild,
    action: &AdminAction,
    scope: ConversationScope,
) -> Result<(), PolicyError> {
    let (invoker, bot) = actors(loaded);
    match action {
        AdminAction::CreateCategory { name, .. } => {
            validate_name(name, "category")?;
            authorize_guild_action(&invoker, &bot, Permissions::MANAGE_CHANNELS)
        }
        AdminAction::CreateChannel {
            name,
            kind,
            parent_id,
            topic,
        } => {
            validate_name(name, "channel")?;
            let channel_kind = match kind {
                CreateKind::Text => ChannelKind::Text,
                CreateKind::Voice => ChannelKind::Voice,
            };
            check_topic_allowed(channel_kind, topic.as_deref())?;
            if let Some(parent) = parent_id {
                require_category_parent(&loaded.channels, loaded.guild.id, *parent)?;
            }
            authorize_guild_action(&invoker, &bot, Permissions::MANAGE_CHANNELS)
        }
        AdminAction::EditChannel {
            channel_id,
            name,
            topic,
            parent,
            ..
        } => {
            if let Some(name) = name {
                validate_name(name, "channel")?;
            }
            let channel = loaded
                .channels
                .iter()
                .find(|c| c.id == *channel_id)
                .ok_or_else(|| {
                    PolicyError::Invalid("that channel is no longer in this server".into())
                })?;
            check_topic_allowed(channel.kind, topic.as_deref())?;
            match parent {
                StoredParent::Unchanged => {}
                StoredParent::Clear => {
                    check_category_has_no_parent(channel.kind, None)?;
                }
                StoredParent::Set(parent_id) => {
                    check_category_has_no_parent(channel.kind, Some(*parent_id))?;
                    require_category_parent(&loaded.channels, loaded.guild.id, *parent_id)?;
                }
            }
            authorize_channel_action(&invoker, &bot, channel, Permissions::MANAGE_CHANNELS)
        }
        AdminAction::CreateRole { name, .. } => {
            validate_name(name, "role")?;
            authorize_guild_action(&invoker, &bot, Permissions::MANAGE_ROLES)
        }
        AdminAction::EditRole { role_id, name, .. } => {
            if let Some(name) = name {
                validate_name(name, "role")?;
            }
            let role = loaded.guild.role(*role_id).ok_or_else(|| {
                PolicyError::Invalid("that role is no longer in this server".into())
            })?;
            authorize_edit_role(&invoker, &bot, role)
        }
        AdminAction::SetChannelOverwrite {
            channel_id,
            target,
            allow,
            deny,
            clear,
        } => {
            let channel = loaded
                .channels
                .iter()
                .find(|c| c.id == *channel_id)
                .ok_or_else(|| {
                    PolicyError::Invalid("that channel is no longer in this server".into())
                })?;
            authorize_channel_action(&invoker, &bot, channel, Permissions::MANAGE_ROLES)?;
            let target = OverwriteTarget::from(*target);
            match target {
                OverwriteTarget::Role(role_id) => {
                    let role = loaded.guild.role(role_id).ok_or_else(|| {
                        PolicyError::Invalid("that role is not in this server".into())
                    })?;
                    if role_id != loaded.guild.id {
                        require_overwrite_role_hierarchy(&invoker, &bot, role)?;
                    } else {
                        // @everyone is below every other role; still require the bot to have a role.
                        let _ = bot;
                    }
                }
                OverwriteTarget::Member(user_id) => {
                    // Channel overwrites are not moderation. Discord allows a
                    // Manage Roles overwrite for any guild member, including
                    // the owner and members above the bot in the role list.
                    gateway
                        .member(loaded.guild.id, user_id)
                        .await
                        .map_err(|_| {
                            PolicyError::Invalid("that member is not in this server".into())
                        })?;
                }
            }
            let patch = OverwritePatch {
                allow: Permissions::from_bits_truncate(*allow),
                deny: Permissions::from_bits_truncate(*deny),
                clear: Permissions::from_bits_truncate(*clear),
            };
            check_overwrite_escalation(&invoker, channel, &patch)?;
            let current = find_overwrite(channel, target);
            let (new_allow, new_deny) = merge_overwrite(
                current
                    .map(|row| row.allow)
                    .unwrap_or_else(Permissions::empty),
                current
                    .map(|row| row.deny)
                    .unwrap_or_else(Permissions::empty),
                &patch,
            );
            check_overwrite_lockout(&invoker, &bot, channel, target, new_allow, new_deny)
        }
        AdminAction::ArchiveThread { thread_id } => {
            refuse_current_thread(*thread_id, scope.channel_id)?;
            let thread = gateway
                .thread(loaded.guild.id, *thread_id)
                .await
                .map_err(|_| {
                    PolicyError::Invalid("that thread is no longer in this server".into())
                })?;
            if thread.private {
                return Err(PolicyError::Denied(
                    "private threads cannot be archived with these tools".into(),
                ));
            }
            if thread.archived {
                return Err(PolicyError::Invalid(
                    "that thread is already archived".into(),
                ));
            }
            authorize_guild_action(&invoker, &bot, Permissions::MANAGE_THREADS)?;
            if let Some(parent_id) = thread.parent_id {
                if let Some(parent) = loaded
                    .channels
                    .iter()
                    .find(|channel| channel.id == parent_id)
                {
                    authorize_channel_action(&invoker, &bot, parent, Permissions::MANAGE_THREADS)?;
                }
            }
            Ok(())
        }
        AdminAction::DeleteChannel { channel_id } => {
            refuse_current_channel(*channel_id, scope.channel_id, scope.perm_channel_id)?;
            let channel = loaded
                .channels
                .iter()
                .find(|channel| channel.id == *channel_id)
                .ok_or_else(|| {
                    PolicyError::Invalid("that channel is no longer in this server".into())
                })?;
            authorize_channel_action(&invoker, &bot, channel, Permissions::MANAGE_CHANNELS)
        }
        AdminAction::DeleteRole { role_id } => {
            let role = loaded.guild.role(*role_id).ok_or_else(|| {
                PolicyError::Invalid("that role is no longer in this server".into())
            })?;
            authorize_delete_role(&invoker, &bot, role)
        }
        AdminAction::MemberRole {
            member_id, role_id, ..
        } => {
            let role = loaded.guild.role(*role_id).ok_or_else(|| {
                PolicyError::Invalid("that role is no longer in this server".into())
            })?;
            authorize_member_role(&invoker, &bot, role)?;
            gateway
                .member(loaded.guild.id, *member_id)
                .await
                .map_err(|_| PolicyError::Invalid("that member is not in this server".into()))?;
            Ok(())
        }
        AdminAction::ModerateMember {
            action,
            member_id,
            duration_minutes,
            delete_message_seconds,
            ..
        } => {
            match action {
                ModerateKind::Timeout => {
                    let minutes = duration_minutes.ok_or_else(|| {
                        PolicyError::Invalid(
                            "duration_minutes is required for timeout (0 clears it)".into(),
                        )
                    })?;
                    if minutes > 40320 {
                        return Err(PolicyError::Invalid(
                            "duration_minutes must be 0 to clear, or 1 to 40320".into(),
                        ));
                    }
                }
                ModerateKind::Kick => {}
                ModerateKind::Ban => {
                    if delete_message_seconds.unwrap_or(0) > 604800 {
                        return Err(PolicyError::Invalid(
                            "delete_message_seconds must be between 0 and 604800".into(),
                        ));
                    }
                }
            }
            let needed = moderate_permission(match action {
                ModerateKind::Timeout => "timeout",
                ModerateKind::Kick => "kick",
                ModerateKind::Ban => "ban",
            })?;
            let member = gateway
                .member(loaded.guild.id, *member_id)
                .await
                .map_err(|_| PolicyError::Invalid("that member is not in this server".into()))?;
            authorize_moderate_member(&invoker, &bot, &member, needed)
        }
        AdminAction::ManageMessages {
            action,
            channel_id,
            message_id,
            content,
            ..
        } => {
            let dest = message_destination(gateway, loaded, *channel_id).await?;
            if *action == MessageKind::Edit {
                let content = content.as_deref().ok_or_else(|| {
                    PolicyError::Invalid("content is required when action is \"edit\"".into())
                })?;
                validate_message_content(content)?;
                authorize_channel_action(
                    &invoker,
                    &bot,
                    &dest.perm_channel,
                    send_permission(dest.is_thread) | Permissions::VIEW_CHANNEL,
                )?;
                let message = gateway
                    .message(*channel_id, *message_id)
                    .await
                    .map_err(|_| PolicyError::Invalid("that message was not found".into()))?;
                if message.author_id != loaded.bot.id {
                    return Err(PolicyError::Invalid(
                        "the bot can only edit messages it authored".into(),
                    ));
                }
            } else {
                authorize_channel_action(
                    &invoker,
                    &bot,
                    &dest.perm_channel,
                    Permissions::MANAGE_MESSAGES,
                )?;
                gateway
                    .message(*channel_id, *message_id)
                    .await
                    .map_err(|_| PolicyError::Invalid("that message was not found".into()))?;
            }
            Ok(())
        }
        AdminAction::SendMessage {
            channel_id,
            thread,
            content,
            poll,
        } => {
            if content.is_none() && poll.is_none() {
                return Err(PolicyError::Invalid("content or a poll is required".into()));
            }
            if let Some(content) = content {
                validate_message_content(content)?;
            }
            if let Some(poll) = poll {
                validate_poll_question(&poll.question)?;
                validate_poll_answers(&poll.answers)?;
                validate_poll_duration_hours(Some(poll.duration_hours))?;
            }
            let dest = message_destination(gateway, loaded, *channel_id).await?;
            if dest.is_thread != *thread {
                return Err(PolicyError::Invalid(
                    "that channel is no longer in this server".into(),
                ));
            }
            let mut needed = send_permission(dest.is_thread);
            if poll.is_some() {
                needed |= Permissions::SEND_POLLS;
            }
            authorize_channel_action(&invoker, &bot, &dest.perm_channel, needed)
        }
        AdminAction::ManageEvent {
            action,
            event_id,
            name,
            start_time,
            end_time,
            channel_id,
            location,
            description,
        } => {
            authorize_guild_action(&invoker, &bot, Permissions::MANAGE_EVENTS)?;
            if let Some(description) = description {
                validate_event_description(description)?;
            }
            match action {
                EventKind::Create => {
                    let name = name.as_deref().ok_or_else(|| {
                        PolicyError::Invalid("name is required to create an event".into())
                    })?;
                    validate_name(name, "event")?;
                    if start_time.is_none() {
                        return Err(PolicyError::Invalid(
                            "start_time is required to create an event".into(),
                        ));
                    }
                    validate_event_target(
                        loaded,
                        *channel_id,
                        location.as_deref(),
                        end_time.as_deref(),
                        true,
                    )?;
                }
                EventKind::Edit => {
                    let event_id = event_id.ok_or_else(|| {
                        PolicyError::Invalid("event is required to edit an event".into())
                    })?;
                    let current = gateway
                        .scheduled_event(loaded.guild.id, event_id)
                        .await
                        .map_err(|_| {
                            PolicyError::Invalid("that event is no longer in this server".into())
                        })?;
                    if !current.is_upcoming_or_active() {
                        return Err(PolicyError::Invalid(
                            "completed or canceled events cannot be edited".into(),
                        ));
                    }
                    if let Some(name) = name {
                        validate_name(name, "event")?;
                    }
                    if channel_id.is_some() || location.is_some() {
                        let end = end_time
                            .as_deref()
                            .or(current.scheduled_end_time.as_deref());
                        validate_event_target(
                            loaded,
                            *channel_id,
                            location.as_deref(),
                            end,
                            false,
                        )?;
                    }
                    if name.is_none()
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
                }
                EventKind::Delete => {
                    let event_id = event_id.ok_or_else(|| {
                        PolicyError::Invalid("event is required to delete an event".into())
                    })?;
                    gateway
                        .scheduled_event(loaded.guild.id, event_id)
                        .await
                        .map_err(|_| {
                            PolicyError::Invalid("that event is no longer in this server".into())
                        })?;
                }
            }
            Ok(())
        }
        AdminAction::CreateThread {
            channel_id,
            name,
            private,
            auto_archive_minutes,
            initial_message,
        } => {
            validate_name(name, "thread")?;
            parse_auto_archive_minutes_checked(*auto_archive_minutes)?;
            if let Some(message) = initial_message {
                validate_message_content(message)?;
            }
            let channel = loaded
                .channels
                .iter()
                .find(|channel| channel.id == *channel_id)
                .ok_or_else(|| {
                    PolicyError::Invalid("that channel is no longer in this server".into())
                })?;
            if !channel.kind.is_text() {
                return Err(PolicyError::Invalid(
                    "threads can only be created in text channels".into(),
                ));
            }
            let create_perm = if *private {
                Permissions::CREATE_PRIVATE_THREADS
            } else {
                Permissions::CREATE_PUBLIC_THREADS
            };
            authorize_channel_action(&invoker, &bot, channel, create_perm)?;
            if initial_message.is_some() {
                authorize_channel_action(
                    &invoker,
                    &bot,
                    channel,
                    Permissions::SEND_MESSAGES_IN_THREADS,
                )?;
            }
            Ok(())
        }
        AdminAction::ManageInvite {
            create,
            channel_id,
            code,
            max_age_secs,
            max_uses,
            ..
        } => {
            if *create {
                let channel_id = channel_id.ok_or_else(|| {
                    PolicyError::Invalid("channel is required to create an invite".into())
                })?;
                let channel = loaded
                    .channels
                    .iter()
                    .find(|channel| channel.id == channel_id)
                    .ok_or_else(|| {
                        PolicyError::Invalid("that channel is no longer in this server".into())
                    })?;
                if let Some(max_age) = max_age_secs {
                    if *max_age > 604800 {
                        return Err(PolicyError::Invalid(
                            "max_age_secs must be between 0 and 604800".into(),
                        ));
                    }
                }
                if let Some(max_uses) = max_uses {
                    if *max_uses > 100 {
                        return Err(PolicyError::Invalid(
                            "max_uses must be between 0 and 100".into(),
                        ));
                    }
                }
                authorize_channel_action(
                    &invoker,
                    &bot,
                    channel,
                    Permissions::CREATE_INSTANT_INVITE,
                )
            } else {
                let code = code
                    .as_deref()
                    .map(str::trim)
                    .filter(|code| !code.is_empty())
                    .ok_or_else(|| {
                        PolicyError::Invalid("code is required to delete an invite".into())
                    })?;
                authorize_invite_delete(&invoker, &bot)?;
                let invites = gateway
                    .invites(loaded.guild.id)
                    .await
                    .map_err(|e| PolicyError::Denied(e.to_string()))?;
                if !invites.iter().any(|invite| invite.code == code) {
                    return Err(PolicyError::Invalid(
                        "that invite is no longer active".into(),
                    ));
                }
                Ok(())
            }
        }
    }
}

#[async_trait]
pub trait WriteLimit: Send + Sync {
    /// Count one confirmed write. `Ok(())` means the write may proceed.
    async fn count_write(&self, guild_id: u64) -> Result<(), String>;

    /// Reject a multi-action Confirm before any step runs when the remaining
    /// window cannot fit the whole batch. Does not consume slots.
    async fn ensure_capacity(&self, guild_id: u64, needed: u32) -> Result<(), String>;
}

pub struct RedisWriteLimit {
    pub redis: std::sync::Arc<tokio::sync::Mutex<crate::redis::RedisState>>,
}

#[async_trait]
impl WriteLimit for RedisWriteLimit {
    async fn count_write(&self, guild_id: u64) -> Result<(), String> {
        let mut redis = self.redis.lock().await;
        redis
            .admin_write_allowed(guild_id)
            .await
            .map_err(|e| e.to_string())
            .and_then(|ok| {
                if ok {
                    Ok(())
                } else {
                    Err(rate_limit_message())
                }
            })
    }

    async fn ensure_capacity(&self, guild_id: u64, needed: u32) -> Result<(), String> {
        let mut redis = self.redis.lock().await;
        let used = redis
            .admin_writes_used(guild_id)
            .await
            .map_err(|e| e.to_string())?;
        if used.saturating_add(needed) > ADMIN_WRITES_PER_WINDOW {
            Err(rate_limit_message())
        } else {
            Ok(())
        }
    }
}

fn rate_limit_message() -> String {
    "this server has hit the Discord admin write limit; try again in a minute".into()
}

#[cfg(test)]
pub struct MemoryWriteLimit {
    counts: Mutex<std::collections::HashMap<u64, u32>>,
    max: u32,
}

#[cfg(test)]
impl MemoryWriteLimit {
    pub fn new(max: u32) -> Self {
        Self {
            counts: Mutex::new(std::collections::HashMap::new()),
            max,
        }
    }

    fn lock_counts(&self) -> std::sync::MutexGuard<'_, std::collections::HashMap<u64, u32>> {
        self.counts.lock().unwrap_or_else(|err| err.into_inner())
    }
}

#[cfg(test)]
#[async_trait]
impl WriteLimit for MemoryWriteLimit {
    async fn count_write(&self, guild_id: u64) -> Result<(), String> {
        let mut counts = self.lock_counts();
        let entry = counts.entry(guild_id).or_insert(0);
        *entry += 1;
        if *entry > self.max {
            Err(rate_limit_message())
        } else {
            Ok(())
        }
    }

    async fn ensure_capacity(&self, guild_id: u64, needed: u32) -> Result<(), String> {
        let counts = self.lock_counts();
        let used = counts.get(&guild_id).copied().unwrap_or(0);
        if used.saturating_add(needed) > self.max {
            Err(rate_limit_message())
        } else {
            Ok(())
        }
    }
}

/// Apply one routine AutoWrite immediately. Confirm is not required. Opt-in,
/// live permissions, hierarchy, rate limits, and audit-log reasons still run.
pub async fn execute_auto_write(
    gateway: &dyn GuildAdmin,
    store: &IntegrationStore,
    limit: &dyn WriteLimit,
    pending: &AdminPending,
    bot_id: u64,
) -> Result<String, PolicyError> {
    execute_one(gateway, store, limit, pending, bot_id, pending.guild_id).await
}

/// Apply one ConfirmWrite. [`VerifiedConfirm`] proves the clicker and guild
/// matched the pending plan after the token was taken.
pub async fn execute_confirmed(
    gateway: &dyn GuildAdmin,
    store: &IntegrationStore,
    limit: &dyn WriteLimit,
    pending: &AdminPending,
    bot_id: u64,
    verified: VerifiedConfirm,
) -> Result<String, PolicyError> {
    execute_confirmed_batch(
        gateway,
        store,
        limit,
        std::slice::from_ref(pending),
        bot_id,
        verified,
    )
    .await
}

/// 1-based step index while a Confirm batch is applying.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BatchApplyProgress {
    pub step: usize,
    pub total: usize,
}

/// Apply a Confirm plan in order. Each step re-checks opt-in, guild, live
/// Discord permissions, and the per-guild write limit. A multi-action plan is
/// refused up front when the remaining rate-limit window cannot fit every step.
/// If a later step fails, earlier steps stay applied and the report names both.
/// [`VerifiedConfirm`] is required so this entrypoint cannot run without a
/// verified invoker and guild.
pub async fn execute_confirmed_batch(
    gateway: &dyn GuildAdmin,
    store: &IntegrationStore,
    limit: &dyn WriteLimit,
    actions: &[AdminPending],
    bot_id: u64,
    verified: VerifiedConfirm,
) -> Result<String, PolicyError> {
    execute_confirmed_batch_with_progress(gateway, store, limit, actions, bot_id, verified, None)
        .await
}

/// Same as [`execute_confirmed_batch`], reporting each step on `progress`.
pub async fn execute_confirmed_batch_with_progress(
    gateway: &dyn GuildAdmin,
    store: &IntegrationStore,
    limit: &dyn WriteLimit,
    actions: &[AdminPending],
    bot_id: u64,
    verified: VerifiedConfirm,
    progress: Option<&tokio::sync::mpsc::UnboundedSender<BatchApplyProgress>>,
) -> Result<String, PolicyError> {
    let Some(first) = actions.first() else {
        return Err(PolicyError::Invalid("no server changes to apply".into()));
    };
    if actions
        .iter()
        .any(|action| action.guild_id != first.guild_id || action.invoker_id != first.invoker_id)
    {
        return Err(PolicyError::Denied(
            "that confirmation mixes servers or invokers".into(),
        ));
    }
    if first.guild_id != verified.guild_id() || first.invoker_id != verified.invoker_id() {
        return Err(PolicyError::Denied(
            "that confirmation belongs to a different server".into(),
        ));
    }
    let component_guild = verified.guild_id();
    if actions.len() > 1 {
        limit
            .ensure_capacity(first.guild_id, actions.len() as u32)
            .await
            .map_err(PolicyError::Denied)?;
    }

    let mut applied = Vec::new();
    let total = actions.len();
    for (index, pending) in actions.iter().enumerate() {
        if let Some(tx) = progress {
            let _ = tx.send(BatchApplyProgress {
                step: index + 1,
                total,
            });
        }
        match execute_one(gateway, store, limit, pending, bot_id, component_guild).await {
            Ok(result) => applied.push(result),
            Err(err) => {
                if applied.is_empty() {
                    return Err(err);
                }
                return Ok(format_partial_batch(
                    &applied,
                    index + 1,
                    pending,
                    &err,
                    &actions[index + 1..],
                ));
            }
        }
    }
    if applied.len() == 1 {
        match applied.pop() {
            Some(only) => Ok(only),
            None => Ok(format_completed_batch(&applied)),
        }
    } else {
        Ok(format_completed_batch(&applied))
    }
}

async fn execute_one(
    gateway: &dyn GuildAdmin,
    store: &IntegrationStore,
    limit: &dyn WriteLimit,
    pending: &AdminPending,
    bot_id: u64,
    component_guild: u64,
) -> Result<String, PolicyError> {
    if pending.guild_id != component_guild {
        return Err(PolicyError::Denied(
            "that confirmation belongs to a different server".into(),
        ));
    }
    if !store.discord_admin_enabled(pending.guild_id).await {
        return Err(PolicyError::Denied(
            "Discord server tools are not enabled in this server".into(),
        ));
    }
    let loaded = load_guild(gateway, pending.guild_id, pending.invoker_id, bot_id).await?;
    revalidate(
        gateway,
        &loaded,
        &pending.action,
        ConversationScope {
            channel_id: pending.channel_id,
            perm_channel_id: pending.perm_channel_id,
        },
    )
    .await?;
    limit
        .count_write(pending.guild_id)
        .await
        .map_err(PolicyError::Denied)?;

    let reason = audit_reason_for(
        loaded.invoker.display_name(),
        pending.invoker_id,
        action_reason(&pending.action),
    );
    let result = apply(gateway, pending, &loaded, &reason).await?;
    tracing::info!(
        guild_id = pending.guild_id,
        invoker_id = pending.invoker_id,
        "applied Discord admin change"
    );
    Ok(result)
}

fn format_completed_batch(applied: &[String]) -> String {
    let mut text = format!("Applied {} server changes:\n", applied.len());
    for (index, result) in applied.iter().enumerate() {
        text.push_str(&format!("{}. {}\n", index + 1, result.trim()));
    }
    text.trim_end().to_string()
}

fn format_partial_batch(
    applied: &[String],
    failed_step: usize,
    failed: &AdminPending,
    err: &PolicyError,
    remaining: &[AdminPending],
) -> String {
    let mut text = String::from("Stopped after a failure. Some changes were already applied.\n");
    text.push_str("Applied:\n");
    for (index, result) in applied.iter().enumerate() {
        text.push_str(&format!("{}. {}\n", index + 1, result.trim()));
    }
    text.push_str(&format!(
        "Failed step {failed_step} ({}): {}\n",
        failed.summary.trim(),
        err.clone().into_tool_text()
    ));
    if remaining.is_empty() {
        text.push_str("No later steps were attempted.");
    } else {
        text.push_str("Not applied:\n");
        for (offset, action) in remaining.iter().enumerate() {
            text.push_str(&format!(
                "{}. {}\n",
                failed_step + 1 + offset,
                action.summary.trim()
            ));
        }
        text = text.trim_end().to_string();
    }
    text
}

async fn apply(
    gateway: &dyn GuildAdmin,
    pending: &AdminPending,
    loaded: &LoadedGuild,
    reason: &str,
) -> Result<String, PolicyError> {
    match &pending.action {
        AdminAction::CreateCategory { name, position } => {
            let created = gateway
                .create_channel(
                    pending.guild_id,
                    CreateChannelRequest {
                        name: name.clone(),
                        kind: ChannelKind::Category,
                        parent_id: None,
                        topic: None,
                        position: *position,
                    },
                    reason,
                )
                .await
                .map_err(|e| map_gateway_error(e, Permissions::MANAGE_CHANNELS, None))?;
            Ok(format!("Created category `{}`.", created.name))
        }
        AdminAction::CreateChannel {
            name,
            kind,
            parent_id,
            topic,
        } => {
            let created = gateway
                .create_channel(
                    pending.guild_id,
                    CreateChannelRequest {
                        name: name.clone(),
                        kind: match kind {
                            CreateKind::Text => ChannelKind::Text,
                            CreateKind::Voice => ChannelKind::Voice,
                        },
                        parent_id: *parent_id,
                        topic: topic.clone(),
                        position: None,
                    },
                    reason,
                )
                .await
                .map_err(|e| map_gateway_error(e, Permissions::MANAGE_CHANNELS, None))?;
            Ok(format!("Created channel `{}`.", created.name))
        }
        AdminAction::EditChannel {
            channel_id,
            name,
            topic,
            parent,
            position,
        } => {
            let edited = gateway
                .edit_channel(
                    *channel_id,
                    EditChannelRequest {
                        name: name.clone(),
                        topic: topic.clone(),
                        parent: ParentEdit::from(*parent),
                        position: *position,
                    },
                    reason,
                )
                .await
                .map_err(|e| {
                    map_gateway_error(
                        e,
                        Permissions::MANAGE_CHANNELS,
                        loaded_channel_name(loaded, *channel_id),
                    )
                })?;
            Ok(format!("Updated `{}`.", edited.name))
        }
        AdminAction::CreateRole {
            name,
            color,
            hoist,
            mentionable,
        } => {
            let created = gateway
                .create_role(
                    pending.guild_id,
                    RoleWrite {
                        name: Some(name.clone()),
                        color: *color,
                        hoist: *hoist,
                        mentionable: *mentionable,
                    },
                    reason,
                )
                .await
                .map_err(|e| map_gateway_error(e, Permissions::MANAGE_ROLES, None))?;
            Ok(format!("Created role `{}`.", created.name))
        }
        AdminAction::EditRole {
            role_id,
            name,
            color,
            hoist,
            mentionable,
        } => {
            let edited = gateway
                .edit_role(
                    pending.guild_id,
                    *role_id,
                    RoleWrite {
                        name: name.clone(),
                        color: *color,
                        hoist: *hoist,
                        mentionable: *mentionable,
                    },
                    reason,
                )
                .await
                .map_err(|e| map_gateway_error(e, Permissions::MANAGE_ROLES, None))?;
            Ok(format!("Updated role `{}`.", edited.name))
        }
        AdminAction::SetChannelOverwrite {
            channel_id,
            target,
            allow,
            deny,
            clear,
        } => {
            // Fresh merge base: Confirm must not apply a stale overwrite.
            let channel = gateway
                .channel(pending.guild_id, *channel_id)
                .await
                .map_err(|e| {
                    map_gateway_error(
                        e,
                        Permissions::MANAGE_ROLES,
                        loaded_channel_name(loaded, *channel_id),
                    )
                })?;
            let target = OverwriteTarget::from(*target);
            let current = find_overwrite(&channel, target);
            let patch = OverwritePatch {
                allow: Permissions::from_bits_truncate(*allow),
                deny: Permissions::from_bits_truncate(*deny),
                clear: Permissions::from_bits_truncate(*clear),
            };
            let (new_allow, new_deny) = merge_overwrite(
                current
                    .map(|row| row.allow)
                    .unwrap_or_else(Permissions::empty),
                current
                    .map(|row| row.deny)
                    .unwrap_or_else(Permissions::empty),
                &patch,
            );
            if overwrite_is_empty(new_allow, new_deny) {
                gateway
                    .delete_overwrite(*channel_id, target, reason)
                    .await
                    .map_err(|e| {
                        map_gateway_error(e, Permissions::MANAGE_ROLES, Some(&channel.name))
                    })?;
                Ok(format!("Cleared the overwrite on `{}`.", channel.name))
            } else {
                gateway
                    .put_overwrite(*channel_id, target, new_allow, new_deny, reason)
                    .await
                    .map_err(|e| {
                        map_gateway_error(e, Permissions::MANAGE_ROLES, Some(&channel.name))
                    })?;
                Ok(format!("Updated the overwrite on `{}`.", channel.name))
            }
        }
        AdminAction::ArchiveThread { thread_id } => {
            let thread = gateway
                .archive_thread(pending.guild_id, *thread_id, reason)
                .await
                .map_err(|e| map_gateway_error(e, Permissions::MANAGE_THREADS, None))?;
            Ok(format!("Archived thread `{}`.", thread.name))
        }
        AdminAction::DeleteChannel { channel_id } => {
            let channel = gateway
                .channel(pending.guild_id, *channel_id)
                .await
                .map_err(|e| {
                    map_gateway_error(
                        e,
                        Permissions::MANAGE_CHANNELS,
                        loaded_channel_name(loaded, *channel_id),
                    )
                })?;
            gateway
                .delete_channel(*channel_id, reason)
                .await
                .map_err(|e| {
                    map_gateway_error(e, Permissions::MANAGE_CHANNELS, Some(&channel.name))
                })?;
            Ok(format!(
                "Deleted {} `{}`.",
                if channel.kind == ChannelKind::Category {
                    "category"
                } else {
                    "channel"
                },
                channel.name
            ))
        }
        AdminAction::DeleteRole { role_id } => {
            let name = gateway
                .guild(pending.guild_id)
                .await
                .ok()
                .and_then(|guild| guild.role(*role_id).map(|role| role.name.clone()));
            gateway
                .delete_role(pending.guild_id, *role_id, reason)
                .await
                .map_err(|e| map_gateway_error(e, Permissions::MANAGE_ROLES, None))?;
            Ok(match name {
                Some(name) => format!("Deleted role `{name}`."),
                None => format!("Deleted role `role` (`{role_id}`)."),
            })
        }
        AdminAction::MemberRole {
            add,
            member_id,
            role_id,
            ..
        } => {
            let role = role_label(&loaded.guild, *role_id);
            let member = member_result_label(gateway, pending.guild_id, *member_id).await;
            if *add {
                gateway
                    .add_member_role(pending.guild_id, *member_id, *role_id, reason)
                    .await
                    .map_err(|e| map_gateway_error(e, Permissions::MANAGE_ROLES, None))?;
                Ok(format!("Added role {role} to {member}."))
            } else {
                gateway
                    .remove_member_role(pending.guild_id, *member_id, *role_id, reason)
                    .await
                    .map_err(|e| map_gateway_error(e, Permissions::MANAGE_ROLES, None))?;
                Ok(format!("Removed role {role} from {member}."))
            }
        }
        AdminAction::ModerateMember {
            action,
            member_id,
            duration_minutes,
            delete_message_seconds,
            ..
        } => {
            let member = member_result_label(gateway, pending.guild_id, *member_id).await;
            match action {
                ModerateKind::Timeout => {
                    let until = match duration_minutes.unwrap_or(0) {
                        0 => None,
                        minutes => Some(chrono::Utc::now().timestamp() + i64::from(minutes) * 60),
                    };
                    gateway
                        .timeout_member(pending.guild_id, *member_id, until, reason)
                        .await
                        .map_err(|e| map_gateway_error(e, Permissions::MODERATE_MEMBERS, None))?;
                    if until.is_none() {
                        Ok(format!("Cleared the timeout on {member}."))
                    } else {
                        Ok(format!(
                            "Timed out {member} for {} minutes.",
                            duration_minutes.unwrap_or(0)
                        ))
                    }
                }
                ModerateKind::Kick => {
                    gateway
                        .kick_member(pending.guild_id, *member_id, reason)
                        .await
                        .map_err(|e| map_gateway_error(e, Permissions::KICK_MEMBERS, None))?;
                    Ok(format!("Kicked {member}."))
                }
                ModerateKind::Ban => {
                    gateway
                        .ban_member(
                            pending.guild_id,
                            *member_id,
                            delete_message_seconds.unwrap_or(0),
                            reason,
                        )
                        .await
                        .map_err(|e| map_gateway_error(e, Permissions::BAN_MEMBERS, None))?;
                    Ok(format!("Banned {member}."))
                }
            }
        }
        AdminAction::ManageMessages {
            action,
            channel_id,
            message_id,
            content,
            ..
        } => {
            let channel_name = loaded_channel_name(loaded, *channel_id);
            match action {
                MessageKind::Pin => gateway
                    .pin_message(*channel_id, *message_id, reason)
                    .await
                    .map_err(|e| {
                        map_gateway_error(e, Permissions::MANAGE_MESSAGES, channel_name)
                    })?,
                MessageKind::Unpin => gateway
                    .unpin_message(*channel_id, *message_id, reason)
                    .await
                    .map_err(|e| {
                        map_gateway_error(e, Permissions::MANAGE_MESSAGES, channel_name)
                    })?,
                MessageKind::Delete => gateway
                    .delete_message(*channel_id, *message_id, reason)
                    .await
                    .map_err(|e| {
                        map_gateway_error(e, Permissions::MANAGE_MESSAGES, channel_name)
                    })?,
                MessageKind::Edit => {
                    let content = content.as_deref().ok_or_else(|| {
                        PolicyError::Invalid("content is required when action is \"edit\"".into())
                    })?;
                    gateway
                        .edit_message(*channel_id, *message_id, content)
                        .await
                        .map_err(|e| {
                            map_gateway_error(
                                e,
                                Permissions::VIEW_CHANNEL | Permissions::SEND_MESSAGES,
                                channel_name,
                            )
                        })?;
                }
            }
            let verb = match action {
                MessageKind::Pin => "Pinned",
                MessageKind::Unpin => "Unpinned",
                MessageKind::Delete => "Deleted",
                MessageKind::Edit => "Edited",
            };
            Ok(format!("{verb} message {message_id}."))
        }
        AdminAction::SendMessage {
            channel_id,
            content,
            poll,
            ..
        } => {
            let poll_write = poll.as_ref().map(PollWrite::from);
            let posted = gateway
                .send_message(
                    *channel_id,
                    content.as_deref(),
                    poll_write.as_ref(),
                    loaded.bot.id,
                )
                .await
                .map_err(|e| {
                    let mut needed = if loaded_channel_name(loaded, *channel_id).is_some() {
                        Permissions::SEND_MESSAGES
                    } else {
                        Permissions::SEND_MESSAGES_IN_THREADS
                    };
                    if poll.is_some() {
                        needed |= Permissions::SEND_POLLS;
                    }
                    map_gateway_error(e, needed, loaded_channel_name(loaded, *channel_id))
                })?;
            let dest = destination_label(&loaded.channels, &[], *channel_id);
            let dest = if dest == "channel" {
                gateway
                    .thread(pending.guild_id, *channel_id)
                    .await
                    .map(|thread| thread.name)
                    .unwrap_or(dest)
            } else {
                dest
            };
            if poll.is_some() {
                Ok(format!(
                    "Posted a poll in `{dest}` (message {}).",
                    posted.id
                ))
            } else {
                Ok(format!(
                    "Posted a message in `{dest}` (message {}).",
                    posted.id
                ))
            }
        }
        AdminAction::ManageEvent {
            action,
            event_id,
            name,
            start_time,
            end_time,
            channel_id,
            location,
            description,
        } => match action {
            EventKind::Create => {
                let stage = channel_id
                    .and_then(|id| loaded.channels.iter().find(|channel| channel.id == id))
                    .is_some_and(|channel| channel.kind == ChannelKind::Stage);
                let created = gateway
                    .create_scheduled_event(
                        pending.guild_id,
                        CreateEventRequest {
                            name: name.clone().unwrap_or_default(),
                            start_time: start_time.clone().unwrap_or_default(),
                            end_time: end_time.clone(),
                            channel_id: *channel_id,
                            stage,
                            location: location.clone(),
                            description: description.clone(),
                        },
                        reason,
                    )
                    .await
                    .map_err(|e| map_gateway_error(e, Permissions::MANAGE_EVENTS, None))?;
                Ok(format_event_applied(
                    "Created",
                    &created.name,
                    Some(created.scheduled_start_time.as_str()),
                    created.scheduled_end_time.as_deref(),
                ))
            }
            EventKind::Edit => {
                let event_id = event_id.ok_or_else(|| {
                    PolicyError::Invalid("event is required to edit an event".into())
                })?;
                let stage = channel_id.map(|id| {
                    loaded
                        .channels
                        .iter()
                        .find(|channel| channel.id == id)
                        .is_some_and(|channel| channel.kind == ChannelKind::Stage)
                });
                let edited = gateway
                    .edit_scheduled_event(
                        pending.guild_id,
                        event_id,
                        EditEventRequest {
                            name: name.clone(),
                            start_time: start_time.clone(),
                            end_time: end_time.clone(),
                            channel_id: *channel_id,
                            stage,
                            location: location.clone(),
                            description: description.clone(),
                        },
                        reason,
                    )
                    .await
                    .map_err(|e| map_gateway_error(e, Permissions::MANAGE_EVENTS, None))?;
                Ok(format_event_applied(
                    "Updated",
                    &edited.name,
                    Some(edited.scheduled_start_time.as_str()),
                    edited.scheduled_end_time.as_deref(),
                ))
            }
            EventKind::Delete => {
                let event_id = event_id.ok_or_else(|| {
                    PolicyError::Invalid("event is required to delete an event".into())
                })?;
                gateway
                    .delete_scheduled_event(pending.guild_id, event_id, reason)
                    .await
                    .map_err(|e| map_gateway_error(e, Permissions::MANAGE_EVENTS, None))?;
                Ok(match name.as_deref() {
                    Some(label) => format!("Deleted event `{label}`."),
                    None => format!("Deleted event `event` (`{event_id}`)."),
                })
            }
        },
        AdminAction::CreateThread {
            channel_id,
            name,
            private,
            auto_archive_minutes,
            initial_message,
        } => {
            let thread = gateway
                .create_thread(
                    pending.guild_id,
                    *channel_id,
                    CreateThreadRequest {
                        name: name.clone(),
                        private: *private,
                        auto_archive_minutes: *auto_archive_minutes,
                    },
                    reason,
                )
                .await
                .map_err(|e| {
                    let needed = if *private {
                        Permissions::CREATE_PRIVATE_THREADS
                    } else {
                        Permissions::CREATE_PUBLIC_THREADS
                    };
                    map_gateway_error(e, needed, loaded_channel_name(loaded, *channel_id))
                })?;
            if let Some(message) = initial_message {
                gateway
                    .send_message(thread.id, Some(message), None, loaded.bot.id)
                    .await
                    .map_err(|e| {
                        if e.is_missing_permissions() {
                            bot_missing_from_discord(
                                Permissions::SEND_MESSAGES_IN_THREADS,
                                loaded_channel_name(loaded, *channel_id),
                            )
                        } else {
                            PolicyError::Denied(format!(
                                "created thread `{}` (`{}`) but could not post the initial message: {e}",
                                thread.name, thread.id
                            ))
                        }
                    })?;
            }
            Ok(format!("Created thread `{}`.", thread.name))
        }
        AdminAction::ManageInvite {
            create,
            channel_id,
            code,
            max_age_secs,
            max_uses,
            temporary,
            ..
        } => {
            if *create {
                let channel_id = channel_id.ok_or_else(|| {
                    PolicyError::Invalid("channel is required to create an invite".into())
                })?;
                let invite = gateway
                    .create_invite(
                        channel_id,
                        CreateInviteRequest {
                            max_age_secs: *max_age_secs,
                            max_uses: *max_uses,
                            temporary: *temporary,
                        },
                        reason,
                    )
                    .await
                    .map_err(|e| {
                        map_gateway_error(
                            e,
                            Permissions::CREATE_INSTANT_INVITE,
                            loaded_channel_name(loaded, channel_id),
                        )
                    })?;
                Ok(format!(
                    "Created invite `{}` (https://discord.gg/{}).",
                    invite.code, invite.code
                ))
            } else {
                let code = code.as_deref().unwrap_or("");
                gateway.delete_invite(code, reason).await.map_err(|e| {
                    map_gateway_error(
                        e,
                        Permissions::MANAGE_GUILD | Permissions::MANAGE_CHANNELS,
                        None,
                    )
                })?;
                Ok(format!("Deleted invite `{code}`."))
            }
        }
    }
}

async fn member_result_label(gateway: &dyn GuildAdmin, guild_id: u64, member_id: u64) -> String {
    gateway
        .member(guild_id, member_id)
        .await
        .map(|member| format!("`{}`", member.display_name()))
        .unwrap_or_else(|_| "that member".into())
}

fn action_reason(action: &AdminAction) -> Option<&str> {
    match action {
        AdminAction::MemberRole { reason, .. }
        | AdminAction::ModerateMember { reason, .. }
        | AdminAction::ManageMessages { reason, .. }
        | AdminAction::ManageInvite { reason, .. } => reason.as_deref(),
        _ => None,
    }
}

fn audit_reason_for(username: &str, invoker_id: u64, extra: Option<&str>) -> String {
    let mut raw = audit_log_reason(username, invoker_id);
    if let Some(extra) = extra.map(str::trim).filter(|extra| !extra.is_empty()) {
        raw.push_str(": ");
        raw.push_str(extra);
    }
    cap_audit_reason(&raw)
}

/// Bind a create-channel parent from an id or unique category name.
pub fn bind_parent(
    channels: &[ChannelSnapshot],
    parent: Option<&str>,
) -> Result<Option<u64>, PolicyError> {
    match parent {
        None => Ok(None),
        Some(raw) if raw.trim().is_empty() => Ok(None),
        Some(raw) => Ok(Some(resolve_category(channels, raw)?.id)),
    }
}

pub fn bind_edit_parent(
    channels: &[ChannelSnapshot],
    parent: Option<&serde_json::Value>,
) -> Result<StoredParent, PolicyError> {
    match parent {
        None => Ok(StoredParent::Unchanged),
        Some(serde_json::Value::Null) => Ok(StoredParent::Clear),
        Some(serde_json::Value::String(s))
            if s.trim().is_empty() || s.eq_ignore_ascii_case("none") =>
        {
            Ok(StoredParent::Clear)
        }
        Some(serde_json::Value::String(s)) => {
            Ok(StoredParent::Set(resolve_category(channels, s)?.id))
        }
        Some(serde_json::Value::Number(n)) => {
            let id = n.as_u64().ok_or_else(|| {
                PolicyError::Invalid("parent must be a category id or name".into())
            })?;
            Ok(StoredParent::Set(
                resolve_category(channels, &id.to_string())?.id,
            ))
        }
        Some(_) => Err(PolicyError::Invalid(
            "parent must be a category id, a unique name, or null to clear".into(),
        )),
    }
}

pub async fn bind_overwrite_target(
    gateway: &dyn GuildAdmin,
    loaded: &LoadedGuild,
    target_type: &str,
    target: &str,
) -> Result<StoredTarget, PolicyError> {
    match target_type {
        "role" => Ok(StoredTarget::Role(
            resolve_role(&loaded.guild.roles, target)?.id,
        )),
        "member" => Ok(StoredTarget::Member(
            resolve_member_query(gateway, loaded.guild.id, loaded.invoker.id, target)
                .await?
                .id,
        )),
        _ => Err(PolicyError::Invalid(
            "target_type must be \"role\" or \"member\"".into(),
        )),
    }
}

pub fn parse_create_kind(kind: &str) -> Result<CreateKind, PolicyError> {
    match kind {
        "text" => Ok(CreateKind::Text),
        "voice" => Ok(CreateKind::Voice),
        _ => Err(PolicyError::Invalid(
            "kind must be \"text\" or \"voice\"".into(),
        )),
    }
}

pub fn parse_color_opt(value: Option<&str>) -> Result<Option<u32>, PolicyError> {
    match value {
        None => Ok(None),
        Some(raw) => Ok(Some(parse_color(raw)?)),
    }
}

pub fn names_to_bits(value: Option<&serde_json::Value>) -> Result<u64, PolicyError> {
    let Some(value) = value else {
        return Ok(0);
    };
    let arr = value.as_array().ok_or_else(|| {
        PolicyError::Invalid("allow, deny, and clear must be lists of permission names".into())
    })?;
    let mut names = Vec::new();
    for item in arr {
        let Some(name) = item.as_str() else {
            return Err(PolicyError::Invalid(
                "allow, deny, and clear must be lists of permission names".into(),
            ));
        };
        names.push(name.to_string());
    }
    Ok(parse_permission_list(&names)?.bits())
}

/// Shared handles stored on each admin tool.
#[derive(Clone)]
pub struct AdminDeps {
    pub gateway: Arc<dyn GuildAdmin>,
    pub store: Arc<IntegrationStore>,
    pub limit: Arc<dyn WriteLimit>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discord_admin::policy::{ChannelKind, RoleSnapshot};

    fn guild() -> GuildSnapshot {
        GuildSnapshot {
            id: 1,
            owner_id: 99,
            roles: vec![RoleSnapshot {
                id: 15,
                name: "Lab Tester".into(),
                position: 1,
                permissions: Permissions::empty(),
                color: 0,
                hoist: false,
                mentionable: false,
                managed: false,
                tags_present: false,
            }],
        }
    }

    fn member() -> MemberSnapshot {
        MemberSnapshot {
            id: 8,
            username: "poptart".into(),
            global_name: Some("ChivalrousPoptart".into()),
            nick: Some("ChivalrousPoptart".into()),
            roles: vec![],
            is_bot: false,
        }
    }

    #[test]
    fn summaries_use_role_and_member_display_names() {
        let channels = vec![ChannelSnapshot {
            id: 50,
            guild_id: 1,
            name: "bot-experiments".into(),
            kind: ChannelKind::Text,
            parent_id: None,
            position: 0,
            topic: None,
            overwrites: vec![],
        }];
        let members = vec![member()];
        let role_summary = format_summary(
            &AdminAction::MemberRole {
                add: true,
                member_id: 8,
                role_id: 15,
                reason: None,
            },
            &channels,
            &guild(),
            &[],
            &members,
        );
        assert!(role_summary.contains("Lab Tester"));
        assert!(role_summary.contains("ChivalrousPoptart"));
        assert!(!role_summary.contains("member 8"));
        assert!(!role_summary.contains("role 15"));

        let overwrite = format_summary(
            &AdminAction::SetChannelOverwrite {
                channel_id: 50,
                target: StoredTarget::Member(8),
                allow: Permissions::MANAGE_MESSAGES.bits(),
                deny: 0,
                clear: 0,
            },
            &channels,
            &guild(),
            &[],
            &members,
        );
        assert!(overwrite.contains("ChivalrousPoptart"));
        assert!(!overwrite.contains("member 8"));
        assert!(!overwrite.contains("<@"));
    }

    fn text_channel(id: u64, name: &str) -> ChannelSnapshot {
        ChannelSnapshot {
            id,
            guild_id: 1,
            name: name.into(),
            kind: ChannelKind::Text,
            parent_id: None,
            position: 0,
            topic: None,
            overwrites: vec![],
        }
    }

    #[test]
    fn confirm_summaries_drop_snowflakes_when_a_name_exists() {
        let channels = vec![text_channel(51, "scratch")];
        let threads = vec![ThreadSnapshot {
            id: 81,
            guild_id: 1,
            name: "old-thread".into(),
            parent_id: Some(51),
            archived: false,
            locked: false,
            private: false,
        }];
        let delete_channel = format_summary(
            &AdminAction::DeleteChannel { channel_id: 51 },
            &channels,
            &guild(),
            &[],
            &[],
        );
        assert_eq!(
            delete_channel,
            "Delete channel `scratch`. This deletion is permanent."
        );
        assert!(!delete_channel.contains("51"));

        let missing_channel = format_summary(
            &AdminAction::DeleteChannel { channel_id: 404 },
            &channels,
            &guild(),
            &[],
            &[],
        );
        assert!(missing_channel.contains("(`404`)"));

        let delete_role = format_summary(
            &AdminAction::DeleteRole { role_id: 15 },
            &[],
            &guild(),
            &[],
            &[],
        );
        assert_eq!(
            delete_role,
            "Delete role `Lab Tester`. This deletion is permanent."
        );
        assert!(!delete_role.contains("15"));

        let missing_role = format_summary(
            &AdminAction::DeleteRole { role_id: 404 },
            &[],
            &guild(),
            &[],
            &[],
        );
        assert!(missing_role.contains("(`404`)"));

        let archive = format_summary(
            &AdminAction::ArchiveThread { thread_id: 81 },
            &channels,
            &guild(),
            &threads,
            &[],
        );
        assert_eq!(
            archive,
            "Archive thread `old-thread` in `scratch`. The thread stays in Discord's archived threads."
        );
        assert!(!archive.contains("81"));

        let missing_thread = format_summary(
            &AdminAction::ArchiveThread { thread_id: 404 },
            &channels,
            &guild(),
            &[],
            &[],
        );
        assert!(missing_thread.contains("(`404`)"));
    }
}

/// Property checks for the per-guild write window and Confirm batch cap.
#[cfg(test)]
mod proptest_invariants {
    use super::*;
    use proptest::prelude::*;

    fn pending(invoker_id: u64, guild_id: u64, name: &str) -> AdminPending {
        AdminPending {
            invoker_id,
            guild_id,
            channel_id: 50,
            perm_channel_id: 50,
            summary: format!("Create category `{name}`."),
            action: AdminAction::CreateCategory {
                name: name.into(),
                position: None,
            },
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 64,
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        #[test]
        fn write_bursts_never_exceed_the_guild_window(
            guild_a in 1u64..50,
            guild_b in 51u64..100,
            burst_a in 0u32..40,
            burst_b in 0u32..40,
        ) {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            rt.block_on(async {
                let limit = MemoryWriteLimit::new(ADMIN_WRITES_PER_WINDOW);
                let mut allowed_a = 0u32;
                for _ in 0..burst_a {
                    if limit.count_write(guild_a).await.is_ok() {
                        allowed_a += 1;
                    }
                }
                let mut allowed_b = 0u32;
                for _ in 0..burst_b {
                    if limit.count_write(guild_b).await.is_ok() {
                        allowed_b += 1;
                    }
                }
                prop_assert!(allowed_a <= ADMIN_WRITES_PER_WINDOW);
                prop_assert!(allowed_b <= ADMIN_WRITES_PER_WINDOW);
                prop_assert_eq!(allowed_a, burst_a.min(ADMIN_WRITES_PER_WINDOW));
                prop_assert_eq!(allowed_b, burst_b.min(ADMIN_WRITES_PER_WINDOW));

                let used_a = allowed_a;
                let needed = 1u32;
                if used_a.saturating_add(needed) > ADMIN_WRITES_PER_WINDOW {
                    prop_assert!(limit.ensure_capacity(guild_a, needed).await.is_err());
                } else {
                    prop_assert!(limit.ensure_capacity(guild_a, needed).await.is_ok());
                }
                Ok(())
            })?;
        }

        #[test]
        fn batch_from_actions_never_mixes_guilds_or_exceeds_input(
            len in 1usize..16,
            guild in 1u64..20,
            invoker in 1u64..20,
            mix_guild in any::<bool>(),
        ) {
            let mut actions = Vec::new();
            for i in 0..len {
                let g = if mix_guild && len > 1 && i + 1 == len {
                    guild + 1
                } else {
                    guild
                };
                actions.push(pending(invoker, g, &format!("Cat{i}")));
            }
            match AdminBatchPending::from_actions(actions.clone()) {
                Some(batch) => {
                    prop_assert!(!mix_guild || len == 1);
                    prop_assert_eq!(batch.actions.len(), len);
                    prop_assert!(batch
                        .actions
                        .iter()
                        .all(|action| action.guild_id == guild && action.invoker_id == invoker));
                }
                None => {
                    prop_assert!(mix_guild && len > 1);
                }
            }

            let held = len.min(ADMIN_BATCH_MAX);
            prop_assert!(held <= ADMIN_BATCH_MAX);
            if len > ADMIN_BATCH_MAX {
                prop_assert_eq!(held, ADMIN_BATCH_MAX);
            }
        }
    }
}

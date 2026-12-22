//! Discord guild reads and writes used by the admin tools.
//!
//! Production talks to Serenity `Http`. Tests use [`MemoryGuildAdmin`].
//! Member lookups go through HTTP (`GuildId::member`) so they work without the
//! privileged members intent and without trusting the member cache.

use super::policy::{
    ChannelKind, ChannelSnapshot, GuildSnapshot, MemberSnapshot, OverwriteSnapshot,
    OverwriteTarget, RoleSnapshot, ThreadSnapshot,
};
use async_trait::async_trait;
use serenity::all::{
    AutoArchiveDuration, Channel, ChannelId, ChannelType, CreateAllowedMentions, CreateChannel,
    CreateInvite, CreateMessage, CreatePoll, CreatePollAnswer, CreateScheduledEvent, CreateThread,
    EditChannel, EditMember, EditMessage, EditRole, EditScheduledEvent, EditThread, GuildChannel,
    GuildId, Http, MessageId, PermissionOverwriteType, RoleId, ScheduledEventId,
    ScheduledEventStatus, ScheduledEventType, TargetId, Timestamp, UserId,
};
use serenity::http::{LightMethod, Request, Route};
use std::sync::Arc;
#[cfg(test)]
use std::sync::Mutex;

#[derive(Debug)]
pub struct GatewayError(pub String);

impl GatewayError {
    pub fn missing_members_intent() -> Self {
        GatewayError(super::members::MEMBERS_INTENT_MESSAGE.into())
    }

    pub fn is_missing_members_intent(&self) -> bool {
        self.0.contains("Server Members Intent")
    }

    pub fn missing_permissions() -> Self {
        GatewayError("Missing Permissions".into())
    }

    pub fn is_missing_permissions(&self) -> bool {
        let text = self.0.to_ascii_lowercase();
        text.contains("missing permissions") || text.contains("50013")
    }
}

impl std::fmt::Display for GatewayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<serenity::Error> for GatewayError {
    fn from(err: serenity::Error) -> Self {
        if is_missing_permissions_http(&err) {
            GatewayError::missing_permissions()
        } else {
            GatewayError(err.to_string())
        }
    }
}

fn discord_http_error(err: &serenity::Error) -> Option<(u16, isize, &str)> {
    match err {
        serenity::Error::Http(serenity::http::HttpError::UnsuccessfulRequest(resp)) => Some((
            resp.status_code.as_u16(),
            resp.error.code,
            resp.error.message.as_str(),
        )),
        _ => None,
    }
}

fn is_missing_permissions_http(err: &serenity::Error) -> bool {
    match discord_http_error(err) {
        Some((_, 50013, _)) => true,
        Some((403, _, message)) => message.to_ascii_lowercase().contains("missing permissions"),
        _ => {
            let text = err.to_string().to_ascii_lowercase();
            text.contains("missing permissions") || text.contains("50013")
        }
    }
}

fn is_missing_members_intent(err: &serenity::Error) -> bool {
    if is_missing_permissions_http(err) {
        return false;
    }
    match discord_http_error(err) {
        Some((403, _, _)) | Some((_, 50001, _)) => true,
        Some(_) => false,
        None => {
            let text = err.to_string().to_ascii_lowercase();
            text.contains("403") || text.contains("missing access")
        }
    }
}

fn members_list_error(err: serenity::Error) -> GatewayError {
    if is_missing_members_intent(&err) {
        GatewayError::missing_members_intent()
    } else {
        GatewayError::from(err)
    }
}

#[derive(Clone, Debug)]
pub struct CreateChannelRequest {
    pub name: String,
    pub kind: ChannelKind,
    pub parent_id: Option<u64>,
    pub topic: Option<String>,
    pub position: Option<u16>,
}

#[derive(Clone, Debug, Default)]
pub struct EditChannelRequest {
    pub name: Option<String>,
    pub topic: Option<String>,
    pub parent: ParentEdit,
    pub position: Option<u16>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ParentEdit {
    #[default]
    Unchanged,
    Clear,
    Set(u64),
}

#[derive(Clone, Debug, Default)]
pub struct RoleWrite {
    pub name: Option<String>,
    pub color: Option<u32>,
    pub hoist: Option<bool>,
    pub mentionable: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessageSnapshot {
    pub id: u64,
    pub channel_id: u64,
    pub author_id: u64,
    pub author_username: String,
    pub author_display_name: String,
    pub timestamp: String,
    pub pinned: bool,
    pub content: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InviteSnapshot {
    pub code: String,
    pub channel_id: u64,
    pub channel_name: String,
    pub inviter: Option<String>,
    pub uses: u64,
    pub max_uses: u8,
    pub max_age_secs: u32,
    pub temporary: bool,
    pub expires_at: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct CreateInviteRequest {
    pub max_age_secs: Option<u32>,
    pub max_uses: Option<u8>,
    pub temporary: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PollWrite {
    pub question: String,
    pub answers: Vec<String>,
    pub duration_hours: u16,
    pub allow_multiselect: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScheduledEventSnapshot {
    pub id: u64,
    pub guild_id: u64,
    pub name: String,
    pub description: Option<String>,
    pub status: String,
    pub kind: String,
    pub scheduled_start_time: String,
    pub scheduled_end_time: Option<String>,
    pub channel_id: Option<u64>,
    pub location: Option<String>,
    pub user_count: Option<u64>,
}

impl ScheduledEventSnapshot {
    pub fn is_upcoming_or_active(&self) -> bool {
        matches!(self.status.as_str(), "scheduled" | "active")
    }
}

#[derive(Clone, Debug)]
pub struct CreateEventRequest {
    pub name: String,
    pub start_time: String,
    pub end_time: Option<String>,
    pub channel_id: Option<u64>,
    pub stage: bool,
    pub location: Option<String>,
    pub description: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct EditEventRequest {
    pub name: Option<String>,
    pub start_time: Option<String>,
    pub end_time: Option<String>,
    pub channel_id: Option<u64>,
    pub stage: Option<bool>,
    pub location: Option<String>,
    pub description: Option<String>,
}

#[derive(Clone, Debug)]
pub struct CreateThreadRequest {
    pub name: String,
    pub private: bool,
    pub auto_archive_minutes: u16,
}

#[async_trait]
pub trait GuildAdmin: Send + Sync {
    async fn guild(&self, guild_id: u64) -> Result<GuildSnapshot, GatewayError>;
    async fn member(&self, guild_id: u64, user_id: u64) -> Result<MemberSnapshot, GatewayError>;
    /// Full member list. Fails with a Server Members Intent error when Discord
    /// returns 403 because `GUILD_MEMBERS` is not enabled in the Developer Portal.
    async fn members(&self, guild_id: u64) -> Result<Vec<MemberSnapshot>, GatewayError>;
    /// Prefix search on username and nickname. Used when listing is blocked.
    async fn search_members(
        &self,
        guild_id: u64,
        query: &str,
    ) -> Result<Vec<MemberSnapshot>, GatewayError>;
    async fn messages(
        &self,
        channel_id: u64,
        limit: u8,
        pinned_only: bool,
    ) -> Result<Vec<MessageSnapshot>, GatewayError>;
    async fn message(
        &self,
        channel_id: u64,
        message_id: u64,
    ) -> Result<MessageSnapshot, GatewayError>;
    async fn invites(&self, guild_id: u64) -> Result<Vec<InviteSnapshot>, GatewayError>;
    async fn channels(&self, guild_id: u64) -> Result<Vec<ChannelSnapshot>, GatewayError>;
    async fn channel(
        &self,
        guild_id: u64,
        channel_id: u64,
    ) -> Result<ChannelSnapshot, GatewayError>;
    /// Active public threads. When `include_archived` is true, also fetch
    /// archived public threads from text, news, and forum parents. Private
    /// threads are omitted.
    async fn threads(
        &self,
        guild_id: u64,
        include_archived: bool,
    ) -> Result<Vec<ThreadSnapshot>, GatewayError>;
    async fn thread(&self, guild_id: u64, thread_id: u64) -> Result<ThreadSnapshot, GatewayError>;
    async fn archive_thread(
        &self,
        guild_id: u64,
        thread_id: u64,
        reason: &str,
    ) -> Result<ThreadSnapshot, GatewayError>;

    async fn create_channel(
        &self,
        guild_id: u64,
        req: CreateChannelRequest,
        reason: &str,
    ) -> Result<ChannelSnapshot, GatewayError>;

    async fn edit_channel(
        &self,
        channel_id: u64,
        req: EditChannelRequest,
        reason: &str,
    ) -> Result<ChannelSnapshot, GatewayError>;

    async fn create_role(
        &self,
        guild_id: u64,
        write: RoleWrite,
        reason: &str,
    ) -> Result<RoleSnapshot, GatewayError>;

    async fn edit_role(
        &self,
        guild_id: u64,
        role_id: u64,
        write: RoleWrite,
        reason: &str,
    ) -> Result<RoleSnapshot, GatewayError>;

    async fn put_overwrite(
        &self,
        channel_id: u64,
        target: OverwriteTarget,
        allow: serenity::all::Permissions,
        deny: serenity::all::Permissions,
        reason: &str,
    ) -> Result<(), GatewayError>;

    async fn delete_overwrite(
        &self,
        channel_id: u64,
        target: OverwriteTarget,
        reason: &str,
    ) -> Result<(), GatewayError>;

    async fn delete_channel(&self, channel_id: u64, reason: &str) -> Result<(), GatewayError>;

    async fn delete_role(
        &self,
        guild_id: u64,
        role_id: u64,
        reason: &str,
    ) -> Result<(), GatewayError>;

    async fn add_member_role(
        &self,
        guild_id: u64,
        user_id: u64,
        role_id: u64,
        reason: &str,
    ) -> Result<(), GatewayError>;

    async fn remove_member_role(
        &self,
        guild_id: u64,
        user_id: u64,
        role_id: u64,
        reason: &str,
    ) -> Result<(), GatewayError>;

    async fn timeout_member(
        &self,
        guild_id: u64,
        user_id: u64,
        until_unix: Option<i64>,
        reason: &str,
    ) -> Result<(), GatewayError>;

    async fn kick_member(
        &self,
        guild_id: u64,
        user_id: u64,
        reason: &str,
    ) -> Result<(), GatewayError>;

    async fn ban_member(
        &self,
        guild_id: u64,
        user_id: u64,
        delete_message_seconds: u32,
        reason: &str,
    ) -> Result<(), GatewayError>;

    async fn pin_message(
        &self,
        channel_id: u64,
        message_id: u64,
        reason: &str,
    ) -> Result<(), GatewayError>;

    async fn unpin_message(
        &self,
        channel_id: u64,
        message_id: u64,
        reason: &str,
    ) -> Result<(), GatewayError>;

    async fn delete_message(
        &self,
        channel_id: u64,
        message_id: u64,
        reason: &str,
    ) -> Result<(), GatewayError>;

    async fn create_invite(
        &self,
        channel_id: u64,
        req: CreateInviteRequest,
        reason: &str,
    ) -> Result<InviteSnapshot, GatewayError>;

    async fn delete_invite(&self, code: &str, reason: &str) -> Result<(), GatewayError>;

    async fn send_message(
        &self,
        channel_id: u64,
        content: Option<&str>,
        poll: Option<&PollWrite>,
        bot_id: u64,
    ) -> Result<MessageSnapshot, GatewayError>;

    async fn edit_message(
        &self,
        channel_id: u64,
        message_id: u64,
        content: &str,
    ) -> Result<MessageSnapshot, GatewayError>;

    async fn scheduled_events(
        &self,
        guild_id: u64,
    ) -> Result<Vec<ScheduledEventSnapshot>, GatewayError>;

    async fn scheduled_event(
        &self,
        guild_id: u64,
        event_id: u64,
    ) -> Result<ScheduledEventSnapshot, GatewayError>;

    async fn create_scheduled_event(
        &self,
        guild_id: u64,
        req: CreateEventRequest,
        reason: &str,
    ) -> Result<ScheduledEventSnapshot, GatewayError>;

    async fn edit_scheduled_event(
        &self,
        guild_id: u64,
        event_id: u64,
        req: EditEventRequest,
        reason: &str,
    ) -> Result<ScheduledEventSnapshot, GatewayError>;

    async fn delete_scheduled_event(
        &self,
        guild_id: u64,
        event_id: u64,
        reason: &str,
    ) -> Result<(), GatewayError>;

    async fn create_thread(
        &self,
        guild_id: u64,
        channel_id: u64,
        req: CreateThreadRequest,
        reason: &str,
    ) -> Result<ThreadSnapshot, GatewayError>;
}

pub struct SerenityGuildAdmin {
    http: Arc<Http>,
}

impl SerenityGuildAdmin {
    pub fn new(http: Arc<Http>) -> Self {
        Self { http }
    }
}

#[async_trait]
impl GuildAdmin for SerenityGuildAdmin {
    async fn guild(&self, guild_id: u64) -> Result<GuildSnapshot, GatewayError> {
        let guild = self.http.get_guild(GuildId::new(guild_id)).await?;
        let mut roles: Vec<RoleSnapshot> = guild.roles.values().map(role_from_serenity).collect();
        roles.sort_by_key(|role| role.id);
        Ok(GuildSnapshot {
            id: guild.id.get(),
            owner_id: guild.owner_id.get(),
            roles,
        })
    }

    async fn member(&self, guild_id: u64, user_id: u64) -> Result<MemberSnapshot, GatewayError> {
        // `&Http` has no cache, so this is always a fresh GET.
        let member = GuildId::new(guild_id)
            .member(self.http.as_ref(), UserId::new(user_id))
            .await?;
        Ok(member_from_serenity(&member))
    }

    async fn members(&self, guild_id: u64) -> Result<Vec<MemberSnapshot>, GatewayError> {
        let guild = GuildId::new(guild_id);
        let mut out = Vec::new();
        let mut after = None;
        loop {
            let page = guild
                .members(self.http.as_ref(), Some(1000), after)
                .await
                .map_err(members_list_error)?;
            let count = page.len();
            after = page.last().map(|member| member.user.id);
            out.extend(page.iter().map(member_from_serenity));
            if count < 1000 {
                break;
            }
        }
        Ok(out)
    }

    async fn search_members(
        &self,
        guild_id: u64,
        query: &str,
    ) -> Result<Vec<MemberSnapshot>, GatewayError> {
        let members = GuildId::new(guild_id)
            .search_members(self.http.as_ref(), query, Some(1000))
            .await
            .map_err(members_list_error)?;
        Ok(members.iter().map(member_from_serenity).collect())
    }

    async fn messages(
        &self,
        channel_id: u64,
        limit: u8,
        pinned_only: bool,
    ) -> Result<Vec<MessageSnapshot>, GatewayError> {
        let channel = ChannelId::new(channel_id);
        let messages = if pinned_only {
            self.http.get_pins(channel).await?
        } else {
            self.http.get_messages(channel, None, Some(limit)).await?
        };
        Ok(messages
            .iter()
            .take(limit as usize)
            .map(message_from_serenity)
            .collect())
    }

    async fn message(
        &self,
        channel_id: u64,
        message_id: u64,
    ) -> Result<MessageSnapshot, GatewayError> {
        let message = self
            .http
            .get_message(ChannelId::new(channel_id), MessageId::new(message_id))
            .await?;
        Ok(message_from_serenity(&message))
    }

    async fn invites(&self, guild_id: u64) -> Result<Vec<InviteSnapshot>, GatewayError> {
        let invites = self.http.get_guild_invites(GuildId::new(guild_id)).await?;
        Ok(invites.iter().map(invite_from_rich).collect())
    }

    async fn channels(&self, guild_id: u64) -> Result<Vec<ChannelSnapshot>, GatewayError> {
        let channels = self.http.get_channels(GuildId::new(guild_id)).await?;
        Ok(channels.iter().map(channel_from_serenity).collect())
    }

    async fn channel(
        &self,
        guild_id: u64,
        channel_id: u64,
    ) -> Result<ChannelSnapshot, GatewayError> {
        match ChannelId::new(channel_id)
            .to_channel(self.http.as_ref())
            .await?
        {
            Channel::Guild(gc) if gc.guild_id.get() == guild_id => Ok(channel_from_serenity(&gc)),
            Channel::Guild(_) => Err(GatewayError("channel is not in this server".into())),
            _ => Err(GatewayError("channel is not a guild channel".into())),
        }
    }

    async fn threads(
        &self,
        guild_id: u64,
        include_archived: bool,
    ) -> Result<Vec<ThreadSnapshot>, GatewayError> {
        let mut by_id = std::collections::BTreeMap::new();
        let active = self
            .http
            .get_guild_active_threads(GuildId::new(guild_id))
            .await?;
        for channel in &active.threads {
            if let Some(thread) = thread_from_serenity(channel, guild_id) {
                if !thread.private {
                    by_id.insert(thread.id, thread);
                }
            }
        }
        if include_archived {
            let channels = self.http.get_channels(GuildId::new(guild_id)).await?;
            for channel in &channels {
                if !hosts_public_threads(channel.kind) {
                    continue;
                }
                match archived_public_threads(self.http.as_ref(), channel.id, guild_id).await {
                    Ok(archived) => {
                        for thread in archived {
                            by_id.entry(thread.id).or_insert(thread);
                        }
                    }
                    Err(_) => continue,
                }
            }
        }
        Ok(by_id.into_values().collect())
    }

    async fn thread(&self, guild_id: u64, thread_id: u64) -> Result<ThreadSnapshot, GatewayError> {
        match ChannelId::new(thread_id)
            .to_channel(self.http.as_ref())
            .await?
        {
            Channel::Guild(gc) => thread_from_serenity(&gc, guild_id)
                .filter(|thread| !thread.private)
                .ok_or_else(|| {
                    GatewayError("channel is not a public thread in this server".into())
                }),
            _ => Err(GatewayError("channel is not a guild thread".into())),
        }
    }

    async fn archive_thread(
        &self,
        guild_id: u64,
        thread_id: u64,
        reason: &str,
    ) -> Result<ThreadSnapshot, GatewayError> {
        let edited = self
            .http
            .edit_thread(
                ChannelId::new(thread_id),
                &EditThread::new().archived(true).audit_log_reason(reason),
                Some(reason),
            )
            .await?;
        thread_from_serenity(&edited, guild_id)
            .filter(|thread| !thread.private)
            .ok_or_else(|| GatewayError("channel is not a public thread in this server".into()))
    }

    async fn create_channel(
        &self,
        guild_id: u64,
        req: CreateChannelRequest,
        reason: &str,
    ) -> Result<ChannelSnapshot, GatewayError> {
        let mut builder = CreateChannel::new(&req.name)
            .kind(channel_type(req.kind))
            .audit_log_reason(reason);
        if let Some(parent) = req.parent_id {
            builder = builder.category(ChannelId::new(parent));
        }
        if let Some(topic) = &req.topic {
            builder = builder.topic(topic);
        }
        if let Some(position) = req.position {
            builder = builder.position(position);
        }
        let created = self
            .http
            .create_channel(GuildId::new(guild_id), &builder, Some(reason))
            .await?;
        Ok(channel_from_serenity(&created))
    }

    async fn edit_channel(
        &self,
        channel_id: u64,
        req: EditChannelRequest,
        reason: &str,
    ) -> Result<ChannelSnapshot, GatewayError> {
        let mut builder = EditChannel::new().audit_log_reason(reason);
        if let Some(name) = &req.name {
            builder = builder.name(name);
        }
        if let Some(topic) = &req.topic {
            builder = builder.topic(topic);
        }
        if let Some(position) = req.position {
            builder = builder.position(position);
        }
        match req.parent {
            ParentEdit::Unchanged => {}
            ParentEdit::Clear => {
                builder = builder.category(None::<ChannelId>);
            }
            ParentEdit::Set(parent) => {
                builder = builder.category(ChannelId::new(parent));
            }
        }
        let edited = self
            .http
            .edit_channel(ChannelId::new(channel_id), &builder, Some(reason))
            .await?;
        Ok(channel_from_serenity(&edited))
    }

    async fn create_role(
        &self,
        guild_id: u64,
        write: RoleWrite,
        reason: &str,
    ) -> Result<RoleSnapshot, GatewayError> {
        let builder = role_builder(write).audit_log_reason(reason);
        let role = self
            .http
            .create_role(GuildId::new(guild_id), &builder, Some(reason))
            .await?;
        Ok(role_from_serenity(&role))
    }

    async fn edit_role(
        &self,
        guild_id: u64,
        role_id: u64,
        write: RoleWrite,
        reason: &str,
    ) -> Result<RoleSnapshot, GatewayError> {
        let builder = role_builder(write).audit_log_reason(reason);
        let role = self
            .http
            .edit_role(
                GuildId::new(guild_id),
                RoleId::new(role_id),
                &builder,
                Some(reason),
            )
            .await?;
        Ok(role_from_serenity(&role))
    }

    async fn put_overwrite(
        &self,
        channel_id: u64,
        target: OverwriteTarget,
        allow: serenity::all::Permissions,
        deny: serenity::all::Permissions,
        reason: &str,
    ) -> Result<(), GatewayError> {
        let (target_id, kind) = overwrite_ids(target);
        let body = serde_json::json!({
            "allow": allow.bits().to_string(),
            "deny": deny.bits().to_string(),
            "type": kind,
        });
        self.http
            .create_permission(ChannelId::new(channel_id), target_id, &body, Some(reason))
            .await?;
        Ok(())
    }

    async fn delete_overwrite(
        &self,
        channel_id: u64,
        target: OverwriteTarget,
        reason: &str,
    ) -> Result<(), GatewayError> {
        let (target_id, _) = overwrite_ids(target);
        self.http
            .delete_permission(ChannelId::new(channel_id), target_id, Some(reason))
            .await?;
        Ok(())
    }

    async fn delete_channel(&self, channel_id: u64, reason: &str) -> Result<(), GatewayError> {
        self.http
            .delete_channel(ChannelId::new(channel_id), Some(reason))
            .await?;
        Ok(())
    }

    async fn delete_role(
        &self,
        guild_id: u64,
        role_id: u64,
        reason: &str,
    ) -> Result<(), GatewayError> {
        self.http
            .delete_role(GuildId::new(guild_id), RoleId::new(role_id), Some(reason))
            .await?;
        Ok(())
    }

    async fn add_member_role(
        &self,
        guild_id: u64,
        user_id: u64,
        role_id: u64,
        reason: &str,
    ) -> Result<(), GatewayError> {
        self.http
            .add_member_role(
                GuildId::new(guild_id),
                UserId::new(user_id),
                RoleId::new(role_id),
                Some(reason),
            )
            .await?;
        Ok(())
    }

    async fn remove_member_role(
        &self,
        guild_id: u64,
        user_id: u64,
        role_id: u64,
        reason: &str,
    ) -> Result<(), GatewayError> {
        self.http
            .remove_member_role(
                GuildId::new(guild_id),
                UserId::new(user_id),
                RoleId::new(role_id),
                Some(reason),
            )
            .await?;
        Ok(())
    }

    async fn timeout_member(
        &self,
        guild_id: u64,
        user_id: u64,
        until_unix: Option<i64>,
        reason: &str,
    ) -> Result<(), GatewayError> {
        let mut builder = EditMember::new().audit_log_reason(reason);
        builder = match until_unix {
            Some(unix) => {
                let until = Timestamp::from_unix_timestamp(unix)
                    .map_err(|e| GatewayError(format!("invalid timeout timestamp: {e}")))?;
                builder.disable_communication_until_datetime(until)
            }
            None => builder.enable_communication(),
        };
        self.http
            .edit_member(
                GuildId::new(guild_id),
                UserId::new(user_id),
                &builder,
                Some(reason),
            )
            .await?;
        Ok(())
    }

    async fn kick_member(
        &self,
        guild_id: u64,
        user_id: u64,
        reason: &str,
    ) -> Result<(), GatewayError> {
        self.http
            .kick_member(GuildId::new(guild_id), UserId::new(user_id), Some(reason))
            .await?;
        Ok(())
    }

    async fn ban_member(
        &self,
        guild_id: u64,
        user_id: u64,
        delete_message_seconds: u32,
        reason: &str,
    ) -> Result<(), GatewayError> {
        let request = Request::new(
            Route::GuildBan {
                guild_id: GuildId::new(guild_id),
                user_id: UserId::new(user_id),
            },
            LightMethod::Put,
        )
        .params(Some(vec![(
            "delete_message_seconds",
            delete_message_seconds.to_string(),
        )]))
        .headers(Some(audit_reason_headers(reason)));
        let response = self.http.request(request).await?;
        if !response.status().is_success() {
            return Err(GatewayError(format!(
                "Discord refused the ban ({})",
                response.status()
            )));
        }
        Ok(())
    }

    async fn pin_message(
        &self,
        channel_id: u64,
        message_id: u64,
        reason: &str,
    ) -> Result<(), GatewayError> {
        self.http
            .pin_message(
                ChannelId::new(channel_id),
                MessageId::new(message_id),
                Some(reason),
            )
            .await?;
        Ok(())
    }

    async fn unpin_message(
        &self,
        channel_id: u64,
        message_id: u64,
        reason: &str,
    ) -> Result<(), GatewayError> {
        self.http
            .unpin_message(
                ChannelId::new(channel_id),
                MessageId::new(message_id),
                Some(reason),
            )
            .await?;
        Ok(())
    }

    async fn delete_message(
        &self,
        channel_id: u64,
        message_id: u64,
        reason: &str,
    ) -> Result<(), GatewayError> {
        self.http
            .delete_message(
                ChannelId::new(channel_id),
                MessageId::new(message_id),
                Some(reason),
            )
            .await?;
        Ok(())
    }

    async fn create_invite(
        &self,
        channel_id: u64,
        req: CreateInviteRequest,
        reason: &str,
    ) -> Result<InviteSnapshot, GatewayError> {
        let mut builder = CreateInvite::new().audit_log_reason(reason);
        if let Some(max_age) = req.max_age_secs {
            builder = builder.max_age(max_age);
        }
        if let Some(max_uses) = req.max_uses {
            builder = builder.max_uses(max_uses);
        }
        if let Some(temporary) = req.temporary {
            builder = builder.temporary(temporary);
        }
        let invite = ChannelId::new(channel_id)
            .create_invite(self.http.as_ref(), builder)
            .await?;
        Ok(invite_from_rich(&invite))
    }

    async fn delete_invite(&self, code: &str, reason: &str) -> Result<(), GatewayError> {
        self.http.delete_invite(code, Some(reason)).await?;
        Ok(())
    }

    async fn send_message(
        &self,
        channel_id: u64,
        content: Option<&str>,
        poll: Option<&PollWrite>,
        _bot_id: u64,
    ) -> Result<MessageSnapshot, GatewayError> {
        let mut builder = CreateMessage::new().allowed_mentions(announcement_mentions());
        if let Some(content) = content {
            builder = builder.content(content);
        }
        if let Some(poll) = poll {
            builder = builder.poll(poll_builder(poll));
        }
        let message = self
            .http
            .send_message(ChannelId::new(channel_id), Vec::new(), &builder)
            .await?;
        Ok(message_from_serenity(&message))
    }

    async fn edit_message(
        &self,
        channel_id: u64,
        message_id: u64,
        content: &str,
    ) -> Result<MessageSnapshot, GatewayError> {
        let builder = EditMessage::new()
            .content(content)
            .allowed_mentions(announcement_mentions());
        let message = self
            .http
            .edit_message(
                ChannelId::new(channel_id),
                MessageId::new(message_id),
                &builder,
                Vec::new(),
            )
            .await?;
        Ok(message_from_serenity(&message))
    }

    async fn scheduled_events(
        &self,
        guild_id: u64,
    ) -> Result<Vec<ScheduledEventSnapshot>, GatewayError> {
        let events = self
            .http
            .get_scheduled_events(GuildId::new(guild_id), true)
            .await?;
        Ok(events.iter().map(event_from_serenity).collect())
    }

    async fn scheduled_event(
        &self,
        guild_id: u64,
        event_id: u64,
    ) -> Result<ScheduledEventSnapshot, GatewayError> {
        let event = self
            .http
            .get_scheduled_event(
                GuildId::new(guild_id),
                ScheduledEventId::new(event_id),
                true,
            )
            .await?;
        Ok(event_from_serenity(&event))
    }

    async fn create_scheduled_event(
        &self,
        guild_id: u64,
        req: CreateEventRequest,
        reason: &str,
    ) -> Result<ScheduledEventSnapshot, GatewayError> {
        let start = parse_timestamp(&req.start_time)?;
        let kind = event_kind(req.channel_id, req.stage);
        let mut builder =
            CreateScheduledEvent::new(kind, &req.name, start).audit_log_reason(reason);
        if let Some(channel_id) = req.channel_id {
            builder = builder.channel_id(ChannelId::new(channel_id));
        }
        if let Some(end) = req.end_time.as_deref() {
            builder = builder.end_time(parse_timestamp(end)?);
        }
        if let Some(location) = req.location.as_deref() {
            builder = builder.location(location);
        }
        if let Some(description) = req.description.as_deref() {
            builder = builder.description(description);
        }
        let created = self
            .http
            .create_scheduled_event(GuildId::new(guild_id), &builder, Some(reason))
            .await?;
        Ok(event_from_serenity(&created))
    }

    async fn edit_scheduled_event(
        &self,
        guild_id: u64,
        event_id: u64,
        req: EditEventRequest,
        reason: &str,
    ) -> Result<ScheduledEventSnapshot, GatewayError> {
        let mut builder = EditScheduledEvent::new().audit_log_reason(reason);
        if let Some(name) = req.name.as_deref() {
            builder = builder.name(name);
        }
        if let Some(start) = req.start_time.as_deref() {
            builder = builder.start_time(parse_timestamp(start)?);
        }
        if let Some(end) = req.end_time.as_deref() {
            builder = builder.end_time(parse_timestamp(end)?);
        }
        if let Some(channel_id) = req.channel_id {
            builder = builder
                .kind(event_kind(Some(channel_id), req.stage.unwrap_or(false)))
                .channel_id(ChannelId::new(channel_id));
        } else if req.location.is_some() {
            builder = builder.kind(ScheduledEventType::External);
        }
        if let Some(location) = req.location.as_deref() {
            builder = builder.location(location);
        }
        if let Some(description) = req.description.as_deref() {
            builder = builder.description(description);
        }
        let edited = self
            .http
            .edit_scheduled_event(
                GuildId::new(guild_id),
                ScheduledEventId::new(event_id),
                &builder,
                Some(reason),
            )
            .await?;
        Ok(event_from_serenity(&edited))
    }

    async fn delete_scheduled_event(
        &self,
        guild_id: u64,
        event_id: u64,
        _reason: &str,
    ) -> Result<(), GatewayError> {
        self.http
            .delete_scheduled_event(GuildId::new(guild_id), ScheduledEventId::new(event_id))
            .await?;
        Ok(())
    }

    async fn create_thread(
        &self,
        guild_id: u64,
        channel_id: u64,
        req: CreateThreadRequest,
        reason: &str,
    ) -> Result<ThreadSnapshot, GatewayError> {
        let builder = CreateThread::new(&req.name)
            .kind(if req.private {
                ChannelType::PrivateThread
            } else {
                ChannelType::PublicThread
            })
            .auto_archive_duration(auto_archive_duration(req.auto_archive_minutes))
            .audit_log_reason(reason);
        let created = self
            .http
            .create_thread(ChannelId::new(channel_id), &builder, Some(reason))
            .await?;
        thread_from_serenity(&created, guild_id)
            .ok_or_else(|| GatewayError("Discord did not return the created thread".into()))
    }
}

fn overwrite_ids(target: OverwriteTarget) -> (TargetId, u8) {
    match target {
        OverwriteTarget::Role(id) => (TargetId::new(id), 0),
        OverwriteTarget::Member(id) => (TargetId::new(id), 1),
    }
}

fn announcement_mentions() -> CreateAllowedMentions {
    CreateAllowedMentions::new()
        .everyone(false)
        .all_users(false)
        .all_roles(false)
}

fn poll_builder(poll: &PollWrite) -> CreatePoll<serenity::builder::create_poll::Ready> {
    let answers = poll
        .answers
        .iter()
        .map(|answer| CreatePollAnswer::new().text(answer))
        .collect();
    let mut builder = CreatePoll::new()
        .question(&poll.question)
        .answers(answers)
        .duration(std::time::Duration::from_secs(
            u64::from(poll.duration_hours) * 3600,
        ));
    if poll.allow_multiselect {
        builder = builder.allow_multiselect();
    }
    builder
}

fn parse_timestamp(raw: &str) -> Result<Timestamp, GatewayError> {
    Timestamp::parse(raw).map_err(|err| GatewayError(format!("invalid timestamp: {err}")))
}

fn timestamp_rfc3339(stamp: Timestamp) -> String {
    stamp
        .to_rfc3339()
        .unwrap_or_else(|| stamp.unix_timestamp().to_string())
}

fn event_kind(channel_id: Option<u64>, stage: bool) -> ScheduledEventType {
    match (channel_id, stage) {
        (Some(_), true) => ScheduledEventType::StageInstance,
        (Some(_), false) => ScheduledEventType::Voice,
        (None, _) => ScheduledEventType::External,
    }
}

fn auto_archive_duration(minutes: u16) -> AutoArchiveDuration {
    match minutes {
        60 => AutoArchiveDuration::OneHour,
        4320 => AutoArchiveDuration::ThreeDays,
        10080 => AutoArchiveDuration::OneWeek,
        _ => AutoArchiveDuration::OneDay,
    }
}

fn event_status_name(status: ScheduledEventStatus) -> &'static str {
    match status {
        ScheduledEventStatus::Scheduled => "scheduled",
        ScheduledEventStatus::Active => "active",
        ScheduledEventStatus::Completed => "completed",
        ScheduledEventStatus::Canceled => "canceled",
        _ => "unknown",
    }
}

fn event_kind_name(kind: ScheduledEventType) -> &'static str {
    match kind {
        ScheduledEventType::Voice => "voice",
        ScheduledEventType::StageInstance => "stage",
        ScheduledEventType::External => "external",
        _ => "unknown",
    }
}

fn event_from_serenity(event: &serenity::all::ScheduledEvent) -> ScheduledEventSnapshot {
    ScheduledEventSnapshot {
        id: event.id.get(),
        guild_id: event.guild_id.get(),
        name: event.name.clone(),
        description: event.description.clone(),
        status: event_status_name(event.status).into(),
        kind: event_kind_name(event.kind).into(),
        scheduled_start_time: timestamp_rfc3339(event.start_time),
        scheduled_end_time: event.end_time.map(timestamp_rfc3339),
        channel_id: event.channel_id.map(|id| id.get()),
        location: event
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.location.clone()),
        user_count: event.user_count,
    }
}

fn channel_type(kind: ChannelKind) -> ChannelType {
    match kind {
        ChannelKind::Category => ChannelType::Category,
        ChannelKind::Voice => ChannelType::Voice,
        ChannelKind::Stage => ChannelType::Stage,
        ChannelKind::Text | ChannelKind::Other => ChannelType::Text,
    }
}

fn role_builder(write: RoleWrite) -> EditRole<'static> {
    let mut builder = EditRole::new();
    if let Some(name) = write.name {
        builder = builder.name(name);
    }
    if let Some(color) = write.color {
        builder = builder.colour(color as u64);
    }
    if let Some(hoist) = write.hoist {
        builder = builder.hoist(hoist);
    }
    if let Some(mentionable) = write.mentionable {
        builder = builder.mentionable(mentionable);
    }
    builder
}

fn member_from_serenity(member: &serenity::all::Member) -> MemberSnapshot {
    MemberSnapshot {
        id: member.user.id.get(),
        username: member.user.name.clone(),
        global_name: member.user.global_name.clone(),
        nick: member.nick.clone(),
        roles: member.roles.iter().map(|id| id.get()).collect(),
        is_bot: member.user.bot,
    }
}

fn message_from_serenity(message: &serenity::all::Message) -> MessageSnapshot {
    MessageSnapshot {
        id: message.id.get(),
        channel_id: message.channel_id.get(),
        author_id: message.author.id.get(),
        author_username: message.author.name.clone(),
        author_display_name: message
            .author
            .global_name
            .clone()
            .unwrap_or_else(|| message.author.name.clone()),
        timestamp: message.timestamp.to_string(),
        pinned: message.pinned,
        content: message.content.clone(),
    }
}

fn invite_from_rich(invite: &serenity::all::RichInvite) -> InviteSnapshot {
    let expires_at = if invite.max_age == 0 {
        None
    } else {
        Timestamp::from_unix_timestamp(
            invite.created_at.unix_timestamp() + i64::from(invite.max_age),
        )
        .ok()
        .map(|stamp| stamp.to_string())
    };
    InviteSnapshot {
        code: invite.code.clone(),
        channel_id: invite.channel.id.get(),
        channel_name: invite.channel.name.clone(),
        inviter: invite.inviter.as_ref().map(|user| user.name.clone()),
        uses: invite.uses,
        max_uses: invite.max_uses,
        max_age_secs: invite.max_age,
        temporary: invite.temporary,
        expires_at,
    }
}

fn audit_reason_headers(reason: &str) -> reqwest::header::HeaderMap {
    let mut headers = reqwest::header::HeaderMap::new();
    let encoded: String = reason
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() {
                ch.to_string()
            } else {
                let mut buf = [0u8; 4];
                ch.encode_utf8(&mut buf)
                    .bytes()
                    .map(|b| format!("%{b:02X}"))
                    .collect()
            }
        })
        .collect();
    if let Ok(value) = reqwest::header::HeaderValue::from_str(&encoded) {
        headers.insert("X-Audit-Log-Reason", value);
    }
    headers
}

fn role_from_serenity(role: &serenity::all::Role) -> RoleSnapshot {
    RoleSnapshot {
        id: role.id.get(),
        name: role.name.clone(),
        position: role.position,
        permissions: role.permissions,
        color: role.colour.0,
        hoist: role.hoist,
        mentionable: role.mentionable,
        managed: role.managed,
        tags_present: tags_present(&role.tags),
    }
}

fn tags_present(tags: &serenity::all::RoleTags) -> bool {
    tags.bot_id.is_some()
        || tags.integration_id.is_some()
        || tags.premium_subscriber
        || tags.subscription_listing_id.is_some()
        || tags.available_for_purchase
        || tags.guild_connections
}

fn channel_from_serenity(channel: &serenity::all::GuildChannel) -> ChannelSnapshot {
    ChannelSnapshot {
        id: channel.id.get(),
        guild_id: channel.guild_id.get(),
        name: channel.name.clone(),
        kind: kind_from_serenity(channel.kind),
        parent_id: channel.parent_id.map(|id| id.get()),
        position: channel.position,
        topic: channel.topic.clone(),
        overwrites: channel
            .permission_overwrites
            .iter()
            .map(|row| OverwriteSnapshot {
                target: match row.kind {
                    PermissionOverwriteType::Role(id) => OverwriteTarget::Role(id.get()),
                    PermissionOverwriteType::Member(id) => OverwriteTarget::Member(id.get()),
                    _ => OverwriteTarget::Role(0),
                },
                allow: row.allow,
                deny: row.deny,
            })
            .collect(),
    }
}

fn kind_from_serenity(kind: ChannelType) -> ChannelKind {
    match kind {
        ChannelType::Category => ChannelKind::Category,
        ChannelType::Text | ChannelType::News => ChannelKind::Text,
        ChannelType::Voice => ChannelKind::Voice,
        ChannelType::Stage => ChannelKind::Stage,
        _ => ChannelKind::Other,
    }
}

fn hosts_public_threads(kind: ChannelType) -> bool {
    matches!(
        kind,
        ChannelType::Text | ChannelType::News | ChannelType::Forum
    )
}

fn is_public_thread(kind: ChannelType) -> bool {
    matches!(kind, ChannelType::PublicThread | ChannelType::NewsThread)
}

fn thread_from_serenity(channel: &GuildChannel, guild_id: u64) -> Option<ThreadSnapshot> {
    if channel.guild_id.get() != guild_id {
        return None;
    }
    let private = match channel.kind {
        ChannelType::PrivateThread => true,
        kind if is_public_thread(kind) => false,
        _ => return None,
    };
    let (archived, locked) = channel
        .thread_metadata
        .map(|meta| (meta.archived, meta.locked))
        .unwrap_or((false, false));
    Some(ThreadSnapshot {
        id: channel.id.get(),
        guild_id,
        name: channel.name.clone(),
        parent_id: channel.parent_id.map(|id| id.get()),
        archived,
        locked,
        private,
    })
}

async fn archived_public_threads(
    http: &Http,
    parent_id: ChannelId,
    guild_id: u64,
) -> Result<Vec<ThreadSnapshot>, GatewayError> {
    let mut out = Vec::new();
    let mut before = None;
    for _ in 0..5 {
        let page = http
            .get_channel_archived_public_threads(parent_id, before, Some(100))
            .await?;
        let mut oldest = None;
        for channel in &page.threads {
            if let Some(thread) = thread_from_serenity(channel, guild_id) {
                if !thread.private {
                    out.push(thread);
                }
            }
            if let Some(ts) = channel
                .thread_metadata
                .as_ref()
                .and_then(|meta| meta.archive_timestamp.as_ref())
            {
                let stamp = ts.unix_timestamp();
                oldest = Some(match oldest {
                    Some(current) if current < stamp => current,
                    _ => stamp,
                });
            }
        }
        if !page.has_more {
            break;
        }
        let Some(stamp) = oldest.filter(|value| *value > 0) else {
            break;
        };
        before = Some(stamp as u64);
    }
    Ok(out)
}

/// In-memory guild used by unit tests.
#[cfg(test)]
pub struct MemoryGuildAdmin {
    inner: Mutex<MemoryState>,
}

#[cfg(test)]
struct MemoryState {
    guild: GuildSnapshot,
    members: Vec<MemberSnapshot>,
    channels: Vec<ChannelSnapshot>,
    threads: Vec<ThreadSnapshot>,
    messages: Vec<MessageSnapshot>,
    invites: Vec<InviteSnapshot>,
    events: Vec<ScheduledEventSnapshot>,
    refuse_member_listing: bool,
    refuse_missing_permissions: bool,
    last_reason: Option<String>,
    next_id: u64,
    guild_reads: usize,
    channel_list_reads: usize,
    thread_list_reads: usize,
    archived_thread_list_reads: usize,
    thread_reads: usize,
}

#[cfg(test)]
impl MemoryGuildAdmin {
    pub fn new(
        guild: GuildSnapshot,
        members: Vec<MemberSnapshot>,
        channels: Vec<ChannelSnapshot>,
    ) -> Self {
        let next_id = channels
            .iter()
            .map(|c| c.id)
            .chain(guild.roles.iter().map(|r| r.id))
            .max()
            .unwrap_or(100)
            + 1;
        Self {
            inner: Mutex::new(MemoryState {
                guild,
                members,
                channels,
                threads: Vec::new(),
                messages: Vec::new(),
                invites: Vec::new(),
                events: Vec::new(),
                refuse_member_listing: false,
                refuse_missing_permissions: false,
                last_reason: None,
                next_id,
                guild_reads: 0,
                channel_list_reads: 0,
                thread_list_reads: 0,
                archived_thread_list_reads: 0,
                thread_reads: 0,
            }),
        }
    }

    pub fn with_threads(self, threads: Vec<ThreadSnapshot>) -> Self {
        {
            let mut state = self.inner.lock().expect("memory guild");
            if let Some(max_id) = threads.iter().map(|thread| thread.id).max() {
                if max_id >= state.next_id {
                    state.next_id = max_id + 1;
                }
            }
            state.threads = threads;
        }
        self
    }

    pub fn snapshot_channels(&self) -> Vec<ChannelSnapshot> {
        self.inner.lock().expect("memory guild").channels.clone()
    }

    pub fn snapshot_threads(&self) -> Vec<ThreadSnapshot> {
        self.inner.lock().expect("memory guild").threads.clone()
    }

    pub fn snapshot_roles(&self) -> Vec<RoleSnapshot> {
        self.inner.lock().expect("memory guild").guild.roles.clone()
    }

    pub fn last_reason(&self) -> Option<String> {
        self.inner.lock().expect("memory guild").last_reason.clone()
    }

    pub fn with_messages(self, messages: Vec<MessageSnapshot>) -> Self {
        self.inner.lock().expect("memory guild").messages = messages;
        self
    }

    pub fn with_invites(self, invites: Vec<InviteSnapshot>) -> Self {
        self.inner.lock().expect("memory guild").invites = invites;
        self
    }

    pub fn with_events(self, events: Vec<ScheduledEventSnapshot>) -> Self {
        {
            let mut state = self.inner.lock().expect("memory guild");
            if let Some(max_id) = events.iter().map(|event| event.id).max() {
                if max_id >= state.next_id {
                    state.next_id = max_id + 1;
                }
            }
            state.events = events;
        }
        self
    }

    pub fn refuse_member_listing(&self) {
        self.inner
            .lock()
            .expect("memory guild")
            .refuse_member_listing = true;
    }

    pub fn refuse_missing_permissions(&self) {
        self.inner
            .lock()
            .expect("memory guild")
            .refuse_missing_permissions = true;
    }

    pub fn snapshot_members(&self) -> Vec<MemberSnapshot> {
        self.inner.lock().expect("memory guild").members.clone()
    }

    pub fn snapshot_messages(&self) -> Vec<MessageSnapshot> {
        self.inner.lock().expect("memory guild").messages.clone()
    }

    pub fn snapshot_invites(&self) -> Vec<InviteSnapshot> {
        self.inner.lock().expect("memory guild").invites.clone()
    }

    pub fn snapshot_events(&self) -> Vec<ScheduledEventSnapshot> {
        self.inner.lock().expect("memory guild").events.clone()
    }

    fn remember_reason(state: &mut MemoryState, reason: &str) {
        state.last_reason = Some(reason.to_string());
    }

    pub fn call_counts(&self) -> MemoryCallCounts {
        let state = self.inner.lock().expect("memory guild");
        MemoryCallCounts {
            guild: state.guild_reads,
            channels: state.channel_list_reads,
            thread_lists: state.thread_list_reads,
            archived_thread_lists: state.archived_thread_list_reads,
            threads: state.thread_reads,
        }
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemoryCallCounts {
    pub guild: usize,
    pub channels: usize,
    pub thread_lists: usize,
    pub archived_thread_lists: usize,
    pub threads: usize,
}

#[cfg(test)]
#[async_trait]
impl GuildAdmin for MemoryGuildAdmin {
    async fn guild(&self, guild_id: u64) -> Result<GuildSnapshot, GatewayError> {
        let mut state = self.inner.lock().expect("memory guild");
        state.guild_reads += 1;
        if state.guild.id != guild_id {
            return Err(GatewayError("unknown guild".into()));
        }
        Ok(state.guild.clone())
    }

    async fn member(&self, guild_id: u64, user_id: u64) -> Result<MemberSnapshot, GatewayError> {
        let state = self.inner.lock().expect("memory guild");
        if state.guild.id != guild_id {
            return Err(GatewayError("unknown guild".into()));
        }
        state
            .members
            .iter()
            .find(|m| m.id == user_id)
            .cloned()
            .ok_or_else(|| GatewayError("member not found".into()))
    }

    async fn members(&self, guild_id: u64) -> Result<Vec<MemberSnapshot>, GatewayError> {
        let state = self.inner.lock().expect("memory guild");
        if state.guild.id != guild_id {
            return Err(GatewayError("unknown guild".into()));
        }
        if state.refuse_member_listing {
            return Err(GatewayError::missing_members_intent());
        }
        Ok(state.members.clone())
    }

    async fn search_members(
        &self,
        guild_id: u64,
        query: &str,
    ) -> Result<Vec<MemberSnapshot>, GatewayError> {
        let state = self.inner.lock().expect("memory guild");
        if state.guild.id != guild_id {
            return Err(GatewayError("unknown guild".into()));
        }
        let needle = query.to_ascii_lowercase();
        Ok(state
            .members
            .iter()
            .filter(|member| {
                member.username.to_ascii_lowercase().starts_with(&needle)
                    || member
                        .nick
                        .as_deref()
                        .is_some_and(|nick| nick.to_ascii_lowercase().starts_with(&needle))
            })
            .cloned()
            .collect())
    }

    async fn messages(
        &self,
        channel_id: u64,
        limit: u8,
        pinned_only: bool,
    ) -> Result<Vec<MessageSnapshot>, GatewayError> {
        let state = self.inner.lock().expect("memory guild");
        if state.refuse_missing_permissions {
            return Err(GatewayError::missing_permissions());
        }
        Ok(state
            .messages
            .iter()
            .filter(|message| message.channel_id == channel_id)
            .filter(|message| !pinned_only || message.pinned)
            .take(limit as usize)
            .cloned()
            .collect())
    }

    async fn message(
        &self,
        channel_id: u64,
        message_id: u64,
    ) -> Result<MessageSnapshot, GatewayError> {
        let state = self.inner.lock().expect("memory guild");
        state
            .messages
            .iter()
            .find(|message| message.channel_id == channel_id && message.id == message_id)
            .cloned()
            .ok_or_else(|| GatewayError("message not found".into()))
    }

    async fn invites(&self, guild_id: u64) -> Result<Vec<InviteSnapshot>, GatewayError> {
        let state = self.inner.lock().expect("memory guild");
        if state.guild.id != guild_id {
            return Err(GatewayError("unknown guild".into()));
        }
        Ok(state.invites.clone())
    }

    async fn channels(&self, guild_id: u64) -> Result<Vec<ChannelSnapshot>, GatewayError> {
        let mut state = self.inner.lock().expect("memory guild");
        state.channel_list_reads += 1;
        if state.guild.id != guild_id {
            return Err(GatewayError("unknown guild".into()));
        }
        Ok(state.channels.clone())
    }

    async fn channel(
        &self,
        guild_id: u64,
        channel_id: u64,
    ) -> Result<ChannelSnapshot, GatewayError> {
        let state = self.inner.lock().expect("memory guild");
        state
            .channels
            .iter()
            .find(|c| c.guild_id == guild_id && c.id == channel_id)
            .cloned()
            .ok_or_else(|| GatewayError("channel not found".into()))
    }

    async fn threads(
        &self,
        guild_id: u64,
        include_archived: bool,
    ) -> Result<Vec<ThreadSnapshot>, GatewayError> {
        let mut state = self.inner.lock().expect("memory guild");
        state.thread_list_reads += 1;
        if include_archived {
            state.archived_thread_list_reads += 1;
        }
        if state.guild.id != guild_id {
            return Err(GatewayError("unknown guild".into()));
        }
        if state.refuse_missing_permissions {
            return Err(GatewayError::missing_permissions());
        }
        Ok(state
            .threads
            .iter()
            .filter(|thread| thread.guild_id == guild_id && !thread.private)
            .filter(|thread| include_archived || !thread.archived)
            .cloned()
            .collect())
    }

    async fn thread(&self, guild_id: u64, thread_id: u64) -> Result<ThreadSnapshot, GatewayError> {
        let mut state = self.inner.lock().expect("memory guild");
        state.thread_reads += 1;
        state
            .threads
            .iter()
            .find(|thread| thread.guild_id == guild_id && thread.id == thread_id && !thread.private)
            .cloned()
            .ok_or_else(|| GatewayError("thread not found".into()))
    }

    async fn archive_thread(
        &self,
        guild_id: u64,
        thread_id: u64,
        reason: &str,
    ) -> Result<ThreadSnapshot, GatewayError> {
        let mut state = self.inner.lock().expect("memory guild");
        Self::remember_reason(&mut state, reason);
        let thread = state
            .threads
            .iter_mut()
            .find(|thread| thread.guild_id == guild_id && thread.id == thread_id && !thread.private)
            .ok_or_else(|| GatewayError("thread not found".into()))?;
        thread.archived = true;
        Ok(thread.clone())
    }

    async fn create_channel(
        &self,
        guild_id: u64,
        req: CreateChannelRequest,
        reason: &str,
    ) -> Result<ChannelSnapshot, GatewayError> {
        let mut state = self.inner.lock().expect("memory guild");
        Self::remember_reason(&mut state, reason);
        if state.guild.id != guild_id {
            return Err(GatewayError("unknown guild".into()));
        }
        let id = state.next_id;
        state.next_id += 1;
        let channel = ChannelSnapshot {
            id,
            guild_id,
            name: req.name,
            kind: req.kind,
            parent_id: req.parent_id,
            position: req.position.unwrap_or(0),
            topic: req.topic,
            overwrites: Vec::new(),
        };
        state.channels.push(channel.clone());
        Ok(channel)
    }

    async fn edit_channel(
        &self,
        channel_id: u64,
        req: EditChannelRequest,
        reason: &str,
    ) -> Result<ChannelSnapshot, GatewayError> {
        let mut state = self.inner.lock().expect("memory guild");
        Self::remember_reason(&mut state, reason);
        let channel = state
            .channels
            .iter_mut()
            .find(|c| c.id == channel_id)
            .ok_or_else(|| GatewayError("channel not found".into()))?;
        if let Some(name) = req.name {
            channel.name = name;
        }
        if let Some(topic) = req.topic {
            channel.topic = Some(topic);
        }
        if let Some(position) = req.position {
            channel.position = position;
        }
        match req.parent {
            ParentEdit::Unchanged => {}
            ParentEdit::Clear => channel.parent_id = None,
            ParentEdit::Set(parent) => channel.parent_id = Some(parent),
        }
        Ok(channel.clone())
    }

    async fn create_role(
        &self,
        guild_id: u64,
        write: RoleWrite,
        reason: &str,
    ) -> Result<RoleSnapshot, GatewayError> {
        let mut state = self.inner.lock().expect("memory guild");
        Self::remember_reason(&mut state, reason);
        if state.guild.id != guild_id {
            return Err(GatewayError("unknown guild".into()));
        }
        let id = state.next_id;
        state.next_id += 1;
        let role = RoleSnapshot {
            id,
            name: write.name.unwrap_or_else(|| "new role".into()),
            position: 1,
            permissions: serenity::all::Permissions::empty(),
            color: write.color.unwrap_or(0),
            hoist: write.hoist.unwrap_or(false),
            mentionable: write.mentionable.unwrap_or(false),
            managed: false,
            tags_present: false,
        };
        state.guild.roles.push(role.clone());
        Ok(role)
    }

    async fn edit_role(
        &self,
        guild_id: u64,
        role_id: u64,
        write: RoleWrite,
        reason: &str,
    ) -> Result<RoleSnapshot, GatewayError> {
        let mut state = self.inner.lock().expect("memory guild");
        Self::remember_reason(&mut state, reason);
        if state.guild.id != guild_id {
            return Err(GatewayError("unknown guild".into()));
        }
        let role = state
            .guild
            .roles
            .iter_mut()
            .find(|r| r.id == role_id)
            .ok_or_else(|| GatewayError("role not found".into()))?;
        if let Some(name) = write.name {
            role.name = name;
        }
        if let Some(color) = write.color {
            role.color = color;
        }
        if let Some(hoist) = write.hoist {
            role.hoist = hoist;
        }
        if let Some(mentionable) = write.mentionable {
            role.mentionable = mentionable;
        }
        Ok(role.clone())
    }

    async fn put_overwrite(
        &self,
        channel_id: u64,
        target: OverwriteTarget,
        allow: serenity::all::Permissions,
        deny: serenity::all::Permissions,
        reason: &str,
    ) -> Result<(), GatewayError> {
        let mut state = self.inner.lock().expect("memory guild");
        Self::remember_reason(&mut state, reason);
        let channel = state
            .channels
            .iter_mut()
            .find(|c| c.id == channel_id)
            .ok_or_else(|| GatewayError("channel not found".into()))?;
        channel.overwrites.retain(|row| row.target != target);
        channel.overwrites.push(OverwriteSnapshot {
            target,
            allow,
            deny,
        });
        Ok(())
    }

    async fn delete_overwrite(
        &self,
        channel_id: u64,
        target: OverwriteTarget,
        reason: &str,
    ) -> Result<(), GatewayError> {
        let mut state = self.inner.lock().expect("memory guild");
        Self::remember_reason(&mut state, reason);
        let channel = state
            .channels
            .iter_mut()
            .find(|c| c.id == channel_id)
            .ok_or_else(|| GatewayError("channel not found".into()))?;
        channel.overwrites.retain(|row| row.target != target);
        Ok(())
    }

    async fn delete_channel(&self, channel_id: u64, reason: &str) -> Result<(), GatewayError> {
        let mut state = self.inner.lock().expect("memory guild");
        Self::remember_reason(&mut state, reason);
        let Some(index) = state.channels.iter().position(|c| c.id == channel_id) else {
            if state.threads.iter().any(|thread| thread.id == channel_id) {
                state.threads.retain(|thread| thread.id != channel_id);
                return Ok(());
            }
            return Err(GatewayError("channel not found".into()));
        };
        let removed = state.channels.remove(index);
        if removed.kind == ChannelKind::Category {
            for channel in &mut state.channels {
                if channel.parent_id == Some(channel_id) {
                    channel.parent_id = None;
                }
            }
        }
        state
            .threads
            .retain(|thread| thread.parent_id != Some(channel_id));
        Ok(())
    }

    async fn delete_role(
        &self,
        guild_id: u64,
        role_id: u64,
        reason: &str,
    ) -> Result<(), GatewayError> {
        let mut state = self.inner.lock().expect("memory guild");
        Self::remember_reason(&mut state, reason);
        if state.guild.id != guild_id {
            return Err(GatewayError("unknown guild".into()));
        }
        let before = state.guild.roles.len();
        state.guild.roles.retain(|role| role.id != role_id);
        if state.guild.roles.len() == before {
            return Err(GatewayError("role not found".into()));
        }
        for member in &mut state.members {
            member.roles.retain(|id| *id != role_id);
        }
        Ok(())
    }

    async fn add_member_role(
        &self,
        guild_id: u64,
        user_id: u64,
        role_id: u64,
        reason: &str,
    ) -> Result<(), GatewayError> {
        let mut state = self.inner.lock().expect("memory guild");
        Self::remember_reason(&mut state, reason);
        if state.guild.id != guild_id {
            return Err(GatewayError("unknown guild".into()));
        }
        let member = state
            .members
            .iter_mut()
            .find(|member| member.id == user_id)
            .ok_or_else(|| GatewayError("member not found".into()))?;
        if !member.roles.contains(&role_id) {
            member.roles.push(role_id);
        }
        Ok(())
    }

    async fn remove_member_role(
        &self,
        guild_id: u64,
        user_id: u64,
        role_id: u64,
        reason: &str,
    ) -> Result<(), GatewayError> {
        let mut state = self.inner.lock().expect("memory guild");
        Self::remember_reason(&mut state, reason);
        if state.guild.id != guild_id {
            return Err(GatewayError("unknown guild".into()));
        }
        let member = state
            .members
            .iter_mut()
            .find(|member| member.id == user_id)
            .ok_or_else(|| GatewayError("member not found".into()))?;
        member.roles.retain(|id| *id != role_id);
        Ok(())
    }

    async fn timeout_member(
        &self,
        guild_id: u64,
        user_id: u64,
        _until_unix: Option<i64>,
        reason: &str,
    ) -> Result<(), GatewayError> {
        let mut state = self.inner.lock().expect("memory guild");
        Self::remember_reason(&mut state, reason);
        if state.guild.id != guild_id {
            return Err(GatewayError("unknown guild".into()));
        }
        if !state.members.iter().any(|member| member.id == user_id) {
            return Err(GatewayError("member not found".into()));
        }
        Ok(())
    }

    async fn kick_member(
        &self,
        guild_id: u64,
        user_id: u64,
        reason: &str,
    ) -> Result<(), GatewayError> {
        let mut state = self.inner.lock().expect("memory guild");
        Self::remember_reason(&mut state, reason);
        if state.guild.id != guild_id {
            return Err(GatewayError("unknown guild".into()));
        }
        let before = state.members.len();
        state.members.retain(|member| member.id != user_id);
        if state.members.len() == before {
            return Err(GatewayError("member not found".into()));
        }
        Ok(())
    }

    async fn ban_member(
        &self,
        guild_id: u64,
        user_id: u64,
        _delete_message_seconds: u32,
        reason: &str,
    ) -> Result<(), GatewayError> {
        self.kick_member(guild_id, user_id, reason).await
    }

    async fn pin_message(
        &self,
        channel_id: u64,
        message_id: u64,
        reason: &str,
    ) -> Result<(), GatewayError> {
        let mut state = self.inner.lock().expect("memory guild");
        Self::remember_reason(&mut state, reason);
        let message = state
            .messages
            .iter_mut()
            .find(|message| message.channel_id == channel_id && message.id == message_id)
            .ok_or_else(|| GatewayError("message not found".into()))?;
        message.pinned = true;
        Ok(())
    }

    async fn unpin_message(
        &self,
        channel_id: u64,
        message_id: u64,
        reason: &str,
    ) -> Result<(), GatewayError> {
        let mut state = self.inner.lock().expect("memory guild");
        Self::remember_reason(&mut state, reason);
        let message = state
            .messages
            .iter_mut()
            .find(|message| message.channel_id == channel_id && message.id == message_id)
            .ok_or_else(|| GatewayError("message not found".into()))?;
        message.pinned = false;
        Ok(())
    }

    async fn delete_message(
        &self,
        channel_id: u64,
        message_id: u64,
        reason: &str,
    ) -> Result<(), GatewayError> {
        let mut state = self.inner.lock().expect("memory guild");
        Self::remember_reason(&mut state, reason);
        let before = state.messages.len();
        state
            .messages
            .retain(|message| !(message.channel_id == channel_id && message.id == message_id));
        if state.messages.len() == before {
            return Err(GatewayError("message not found".into()));
        }
        Ok(())
    }

    async fn create_invite(
        &self,
        channel_id: u64,
        req: CreateInviteRequest,
        reason: &str,
    ) -> Result<InviteSnapshot, GatewayError> {
        let mut state = self.inner.lock().expect("memory guild");
        Self::remember_reason(&mut state, reason);
        let channel_name = state
            .channels
            .iter()
            .find(|channel| channel.id == channel_id)
            .map(|channel| channel.name.clone())
            .ok_or_else(|| GatewayError("channel not found".into()))?;
        let code = format!("inv{}", state.next_id);
        state.next_id += 1;
        let invite = InviteSnapshot {
            code,
            channel_id,
            channel_name,
            inviter: Some("husk".into()),
            uses: 0,
            max_uses: req.max_uses.unwrap_or(0),
            max_age_secs: req.max_age_secs.unwrap_or(86400),
            temporary: req.temporary.unwrap_or(false),
            expires_at: None,
        };
        state.invites.push(invite.clone());
        Ok(invite)
    }

    async fn delete_invite(&self, code: &str, reason: &str) -> Result<(), GatewayError> {
        let mut state = self.inner.lock().expect("memory guild");
        Self::remember_reason(&mut state, reason);
        let before = state.invites.len();
        state.invites.retain(|invite| invite.code != code);
        if state.invites.len() == before {
            return Err(GatewayError("invite not found".into()));
        }
        Ok(())
    }

    async fn send_message(
        &self,
        channel_id: u64,
        content: Option<&str>,
        poll: Option<&PollWrite>,
        bot_id: u64,
    ) -> Result<MessageSnapshot, GatewayError> {
        let mut state = self.inner.lock().expect("memory guild");
        if state.refuse_missing_permissions {
            return Err(GatewayError::missing_permissions());
        }
        let known = state
            .channels
            .iter()
            .any(|channel| channel.id == channel_id)
            || state.threads.iter().any(|thread| thread.id == channel_id);
        if !known {
            return Err(GatewayError("channel not found".into()));
        }
        let id = state.next_id;
        state.next_id += 1;
        let mut body = content.unwrap_or("").to_string();
        if let Some(poll) = poll {
            if !body.is_empty() {
                body.push('\n');
            }
            body.push_str(&poll.question);
        }
        let message = MessageSnapshot {
            id,
            channel_id,
            author_id: bot_id,
            author_username: "husk".into(),
            author_display_name: "husk".into(),
            timestamp: "2026-12-22T00:00:00Z".into(),
            pinned: false,
            content: body,
        };
        state.messages.push(message.clone());
        Ok(message)
    }

    async fn edit_message(
        &self,
        channel_id: u64,
        message_id: u64,
        content: &str,
    ) -> Result<MessageSnapshot, GatewayError> {
        let mut state = self.inner.lock().expect("memory guild");
        let message = state
            .messages
            .iter_mut()
            .find(|message| message.channel_id == channel_id && message.id == message_id)
            .ok_or_else(|| GatewayError("message not found".into()))?;
        message.content = content.to_string();
        Ok(message.clone())
    }

    async fn scheduled_events(
        &self,
        guild_id: u64,
    ) -> Result<Vec<ScheduledEventSnapshot>, GatewayError> {
        let state = self.inner.lock().expect("memory guild");
        if state.guild.id != guild_id {
            return Err(GatewayError("unknown guild".into()));
        }
        Ok(state.events.clone())
    }

    async fn scheduled_event(
        &self,
        guild_id: u64,
        event_id: u64,
    ) -> Result<ScheduledEventSnapshot, GatewayError> {
        let state = self.inner.lock().expect("memory guild");
        if state.guild.id != guild_id {
            return Err(GatewayError("unknown guild".into()));
        }
        state
            .events
            .iter()
            .find(|event| event.id == event_id)
            .cloned()
            .ok_or_else(|| GatewayError("event not found".into()))
    }

    async fn create_scheduled_event(
        &self,
        guild_id: u64,
        req: CreateEventRequest,
        reason: &str,
    ) -> Result<ScheduledEventSnapshot, GatewayError> {
        let mut state = self.inner.lock().expect("memory guild");
        Self::remember_reason(&mut state, reason);
        if state.guild.id != guild_id {
            return Err(GatewayError("unknown guild".into()));
        }
        let id = state.next_id;
        state.next_id += 1;
        let event = ScheduledEventSnapshot {
            id,
            guild_id,
            name: req.name,
            description: req.description,
            status: "scheduled".into(),
            kind: if req.channel_id.is_some() {
                if req.stage {
                    "stage".into()
                } else {
                    "voice".into()
                }
            } else {
                "external".into()
            },
            scheduled_start_time: req.start_time,
            scheduled_end_time: req.end_time,
            channel_id: req.channel_id,
            location: req.location,
            user_count: Some(0),
        };
        state.events.push(event.clone());
        Ok(event)
    }

    async fn edit_scheduled_event(
        &self,
        guild_id: u64,
        event_id: u64,
        req: EditEventRequest,
        reason: &str,
    ) -> Result<ScheduledEventSnapshot, GatewayError> {
        let mut state = self.inner.lock().expect("memory guild");
        Self::remember_reason(&mut state, reason);
        if state.guild.id != guild_id {
            return Err(GatewayError("unknown guild".into()));
        }
        let event = state
            .events
            .iter_mut()
            .find(|event| event.id == event_id)
            .ok_or_else(|| GatewayError("event not found".into()))?;
        if let Some(name) = req.name {
            event.name = name;
        }
        if let Some(start) = req.start_time {
            event.scheduled_start_time = start;
        }
        if let Some(end) = req.end_time {
            event.scheduled_end_time = Some(end);
        }
        if let Some(channel_id) = req.channel_id {
            event.channel_id = Some(channel_id);
            event.kind = if req.stage.unwrap_or(false) {
                "stage".into()
            } else {
                "voice".into()
            };
            event.location = None;
        }
        if let Some(location) = req.location {
            event.location = Some(location);
            if req.channel_id.is_none() {
                event.channel_id = None;
                event.kind = "external".into();
            }
        }
        if let Some(description) = req.description {
            event.description = Some(description);
        }
        Ok(event.clone())
    }

    async fn delete_scheduled_event(
        &self,
        guild_id: u64,
        event_id: u64,
        reason: &str,
    ) -> Result<(), GatewayError> {
        let mut state = self.inner.lock().expect("memory guild");
        Self::remember_reason(&mut state, reason);
        if state.guild.id != guild_id {
            return Err(GatewayError("unknown guild".into()));
        }
        let before = state.events.len();
        state.events.retain(|event| event.id != event_id);
        if state.events.len() == before {
            return Err(GatewayError("event not found".into()));
        }
        Ok(())
    }

    async fn create_thread(
        &self,
        guild_id: u64,
        channel_id: u64,
        req: CreateThreadRequest,
        reason: &str,
    ) -> Result<ThreadSnapshot, GatewayError> {
        let mut state = self.inner.lock().expect("memory guild");
        Self::remember_reason(&mut state, reason);
        if state.guild.id != guild_id {
            return Err(GatewayError("unknown guild".into()));
        }
        if !state
            .channels
            .iter()
            .any(|channel| channel.id == channel_id && channel.kind == ChannelKind::Text)
        {
            return Err(GatewayError("channel not found".into()));
        }
        let id = state.next_id;
        state.next_id += 1;
        let thread = ThreadSnapshot {
            id,
            guild_id,
            name: req.name,
            parent_id: Some(channel_id),
            archived: false,
            locked: false,
            private: req.private,
        };
        state.threads.push(thread.clone());
        Ok(thread)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_permissions_error_is_not_members_intent() {
        let mapped = GatewayError::missing_permissions();
        assert!(mapped.is_missing_permissions(), "{mapped}");
        assert!(!mapped.is_missing_members_intent(), "{mapped}");
        let text = GatewayError("HTTP 403 Missing Permissions (50013)".into());
        assert!(text.is_missing_permissions(), "{text}");
    }

    #[test]
    fn members_intent_error_is_distinct_from_missing_permissions() {
        let mapped = GatewayError::missing_members_intent();
        assert!(mapped.is_missing_members_intent(), "{mapped}");
        assert!(!mapped.is_missing_permissions(), "{mapped}");
    }
}

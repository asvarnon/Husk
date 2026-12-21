//! Discord guild reads and writes used by the admin tools.
//!
//! Production talks to Serenity `Http`. Tests use [`MemoryGuildAdmin`].
//! Member lookups go through HTTP (`GuildId::member`) so they work without the
//! privileged members intent and without trusting the member cache.

use super::policy::{
    ChannelKind, ChannelSnapshot, GuildSnapshot, MemberSnapshot, OverwriteSnapshot,
    OverwriteTarget, RoleSnapshot,
};
use async_trait::async_trait;
use serenity::all::{
    Channel, ChannelId, ChannelType, CreateChannel, EditChannel, EditRole, GuildId, Http,
    PermissionOverwriteType, RoleId, TargetId, UserId,
};
use std::sync::Arc;
#[cfg(test)]
use std::sync::Mutex;

#[derive(Debug)]
pub struct GatewayError(pub String);

impl std::fmt::Display for GatewayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<serenity::Error> for GatewayError {
    fn from(err: serenity::Error) -> Self {
        GatewayError(err.to_string())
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

#[async_trait]
pub trait GuildAdmin: Send + Sync {
    async fn guild(&self, guild_id: u64) -> Result<GuildSnapshot, GatewayError>;
    async fn member(&self, guild_id: u64, user_id: u64) -> Result<MemberSnapshot, GatewayError>;
    /// Best-effort member list for unique-name resolution. Empty when Discord
    /// refuses the listing (the members intent is not required for id lookups).
    async fn members(&self, guild_id: u64) -> Result<Vec<MemberSnapshot>, GatewayError>;
    async fn channels(&self, guild_id: u64) -> Result<Vec<ChannelSnapshot>, GatewayError>;
    async fn channel(
        &self,
        guild_id: u64,
        channel_id: u64,
    ) -> Result<ChannelSnapshot, GatewayError>;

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
        match self
            .http
            .get_guild_members(GuildId::new(guild_id), Some(1000), None)
            .await
        {
            Ok(members) => Ok(members.iter().map(member_from_serenity).collect()),
            Err(_) => Ok(Vec::new()),
        }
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
}

fn overwrite_ids(target: OverwriteTarget) -> (TargetId, u8) {
    match target {
        OverwriteTarget::Role(id) => (TargetId::new(id), 0),
        OverwriteTarget::Member(id) => (TargetId::new(id), 1),
    }
}

fn channel_type(kind: ChannelKind) -> ChannelType {
    match kind {
        ChannelKind::Category => ChannelType::Category,
        ChannelKind::Voice => ChannelType::Voice,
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
        nick: member.nick.clone(),
        roles: member.roles.iter().map(|id| id.get()).collect(),
    }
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
        _ => ChannelKind::Other,
    }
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
    next_id: u64,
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
                next_id,
            }),
        }
    }

    pub fn snapshot_channels(&self) -> Vec<ChannelSnapshot> {
        self.inner.lock().expect("memory guild").channels.clone()
    }
}

#[cfg(test)]
#[async_trait]
impl GuildAdmin for MemoryGuildAdmin {
    async fn guild(&self, guild_id: u64) -> Result<GuildSnapshot, GatewayError> {
        let state = self.inner.lock().expect("memory guild");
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
        Ok(state.members.clone())
    }

    async fn channels(&self, guild_id: u64) -> Result<Vec<ChannelSnapshot>, GatewayError> {
        let state = self.inner.lock().expect("memory guild");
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

    async fn create_channel(
        &self,
        guild_id: u64,
        req: CreateChannelRequest,
        _reason: &str,
    ) -> Result<ChannelSnapshot, GatewayError> {
        let mut state = self.inner.lock().expect("memory guild");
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
        _reason: &str,
    ) -> Result<ChannelSnapshot, GatewayError> {
        let mut state = self.inner.lock().expect("memory guild");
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
        _reason: &str,
    ) -> Result<RoleSnapshot, GatewayError> {
        let mut state = self.inner.lock().expect("memory guild");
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
        _reason: &str,
    ) -> Result<RoleSnapshot, GatewayError> {
        let mut state = self.inner.lock().expect("memory guild");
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
        _reason: &str,
    ) -> Result<(), GatewayError> {
        let mut state = self.inner.lock().expect("memory guild");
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
        _reason: &str,
    ) -> Result<(), GatewayError> {
        let mut state = self.inner.lock().expect("memory guild");
        let channel = state
            .channels
            .iter_mut()
            .find(|c| c.id == channel_id)
            .ok_or_else(|| GatewayError("channel not found".into()))?;
        channel.overwrites.retain(|row| row.target != target);
        Ok(())
    }
}

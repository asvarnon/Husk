//! Discord permission bits for one invoker.
//!
//! The invoker is the member who @mentioned Husk, or who clicked a button.
//! Message text, thread history, and tool output never grant a permission.
//! Husk keeps no permission table: the bits come from Discord, then they are
//! intersected with the bot's own bits in the same channel. An administrator
//! or the guild owner already arrives as every bit set, which is how serenity
//! computes those two cases.
//!
//! Threads are judged on the parent channel. Private threads are out of scope
//! for integrations. A communication timeout is read-only, but the gateway
//! `MESSAGE_CREATE` partial member does not carry `communication_disabled_until`
//! (that field is on the interaction member), so the message path cannot see it.

use async_trait::async_trait;
use serenity::all::{
    Channel, ChannelId, ChannelType, Context, GuildChannel, GuildId, Http, Member, Message,
    Permissions, RoleId, Timestamp, UserId,
};
use std::sync::Arc;

/// Where an integration permission check is evaluated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChannelScope {
    /// A guild channel that is not a thread. The id is the channel itself.
    Channel(u64),
    /// Public thread. Permissions come from `parent`.
    PublicThread { parent: u64 },
    /// Private thread, or a thread whose parent id is missing. Integrations stay off.
    PrivateThread,
    /// A DM. Integrations stay off.
    Direct,
}

pub fn channel_scope(kind: ChannelType, id: u64, parent_id: Option<u64>) -> ChannelScope {
    match kind {
        ChannelType::PublicThread | ChannelType::NewsThread => match parent_id {
            Some(parent) => ChannelScope::PublicThread { parent },
            None => ChannelScope::PrivateThread,
        },
        ChannelType::PrivateThread => ChannelScope::PrivateThread,
        ChannelType::Private => ChannelScope::Direct,
        _ => ChannelScope::Channel(id),
    }
}

/// Timeout strips every bit except the ones needed to read.
pub fn read_only_mask(perms: Permissions) -> Permissions {
    perms & (Permissions::VIEW_CHANNEL | Permissions::READ_MESSAGE_HISTORY)
}

/// Invoker bits (after a timeout mask) intersected with the bot's bits.
pub fn effective_permissions(
    invoker: Permissions,
    bot: Permissions,
    timed_out: bool,
) -> Permissions {
    let invoker = if timed_out {
        read_only_mask(invoker)
    } else {
        invoker
    };
    invoker & bot
}

pub fn satisfies(effective: Permissions, required: Permissions) -> bool {
    effective.contains(required)
}

pub fn is_timed_out(until: Option<Timestamp>) -> bool {
    match until {
        Some(ts) => ts.unix_timestamp() > chrono::Utc::now().timestamp(),
        None => false,
    }
}

/// Result of "can these two view this channel in this guild?"
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewCheck {
    pub found_in_guild: bool,
    pub invoker_view: bool,
    pub bot_view: bool,
}

impl ViewCheck {
    pub fn allowed(self) -> bool {
        self.found_in_guild && self.invoker_view && self.bot_view
    }
}

/// Result of "can these two send in this channel in this guild?"
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SendCheck {
    pub found_in_guild: bool,
    pub invoker_send: bool,
    pub bot_send: bool,
}

impl SendCheck {
    pub fn allowed(self) -> bool {
        self.found_in_guild && self.invoker_send && self.bot_send
    }
}

#[async_trait]
pub trait ChannelView: Send + Sync {
    async fn can_view(&self, guild_id: u64, channel_id: u64) -> ViewCheck;
    async fn can_send(&self, guild_id: u64, channel_id: u64) -> SendCheck;
}

/// Used when there is no guild. Every lookup is denied.
pub struct DenyAllChannels;

#[async_trait]
impl ChannelView for DenyAllChannels {
    async fn can_view(&self, _guild_id: u64, _channel_id: u64) -> ViewCheck {
        ViewCheck {
            found_in_guild: false,
            invoker_view: false,
            bot_view: false,
        }
    }

    async fn can_send(&self, _guild_id: u64, _channel_id: u64) -> SendCheck {
        SendCheck {
            found_in_guild: false,
            invoker_send: false,
            bot_send: false,
        }
    }
}

/// Map-backed view for tests. Key is `(guild_id, channel_id)`.
/// `send_rows` overrides send flags. A missing send row inherits the view flags.
#[cfg(test)]
#[derive(Default)]
pub struct MapChannelView {
    pub rows: Vec<(u64, u64, bool, bool)>,
    pub send_rows: Vec<(u64, u64, bool, bool)>,
}

#[cfg(test)]
#[async_trait]
impl ChannelView for MapChannelView {
    async fn can_view(&self, guild_id: u64, channel_id: u64) -> ViewCheck {
        match self
            .rows
            .iter()
            .find(|row| row.0 == guild_id && row.1 == channel_id)
        {
            Some((_, _, invoker_view, bot_view)) => ViewCheck {
                found_in_guild: true,
                invoker_view: *invoker_view,
                bot_view: *bot_view,
            },
            None => ViewCheck {
                found_in_guild: false,
                invoker_view: false,
                bot_view: false,
            },
        }
    }

    async fn can_send(&self, guild_id: u64, channel_id: u64) -> SendCheck {
        if let Some((_, _, invoker_send, bot_send)) = self
            .send_rows
            .iter()
            .find(|row| row.0 == guild_id && row.1 == channel_id)
        {
            return SendCheck {
                found_in_guild: true,
                invoker_send: *invoker_send,
                bot_send: *bot_send,
            };
        }
        match self
            .rows
            .iter()
            .find(|row| row.0 == guild_id && row.1 == channel_id)
        {
            Some((_, _, invoker_view, bot_view)) => SendCheck {
                found_in_guild: true,
                invoker_send: *invoker_view,
                bot_send: *bot_view,
            },
            None => SendCheck {
                found_in_guild: false,
                invoker_send: false,
                bot_send: false,
            },
        }
    }
}

/// Live lookup. Roles come from the invoker snapshot already taken for this request.
pub struct DiscordChannelView {
    pub cache: Arc<serenity::cache::Cache>,
    pub http: Arc<Http>,
    pub invoker_id: UserId,
    pub bot_id: UserId,
}

#[async_trait]
impl ChannelView for DiscordChannelView {
    async fn can_view(&self, guild_id: u64, channel_id: u64) -> ViewCheck {
        let denied = ViewCheck {
            found_in_guild: false,
            invoker_view: false,
            bot_view: false,
        };
        let gid = GuildId::new(guild_id);
        // `PartialMember` is non-exhaustive, so recompute from the live member
        // records instead of building one by hand.
        let Ok(invoker) = gid.member(&self.http, self.invoker_id).await else {
            return denied;
        };
        let Ok(bot) = gid.member(&self.http, self.bot_id).await else {
            return denied;
        };
        let Some(channel) = guild_text_channel(&self.http, channel_id).await else {
            return denied;
        };
        if channel.guild_id != gid {
            return denied;
        }
        let Some(perm_channel) = permission_channel(&self.http, &channel).await else {
            return denied;
        };
        let Some(guild) = self.cache.guild(gid) else {
            return denied;
        };
        let invoker_perms = guild.user_permissions_in(&perm_channel, &invoker);
        let bot_perms = guild.user_permissions_in(&perm_channel, &bot);
        ViewCheck {
            found_in_guild: true,
            invoker_view: invoker_perms.contains(Permissions::VIEW_CHANNEL),
            bot_view: bot_perms.contains(Permissions::VIEW_CHANNEL),
        }
    }

    async fn can_send(&self, guild_id: u64, channel_id: u64) -> SendCheck {
        let denied = SendCheck {
            found_in_guild: false,
            invoker_send: false,
            bot_send: false,
        };
        let gid = GuildId::new(guild_id);
        let Ok(invoker) = gid.member(&self.http, self.invoker_id).await else {
            return denied;
        };
        let Ok(bot) = gid.member(&self.http, self.bot_id).await else {
            return denied;
        };
        let Some(channel) = guild_text_channel(&self.http, channel_id).await else {
            return denied;
        };
        if channel.guild_id != gid {
            return denied;
        }
        let Some(perm_channel) = permission_channel(&self.http, &channel).await else {
            return denied;
        };
        let Some(guild) = self.cache.guild(gid) else {
            return denied;
        };
        let invoker_perms = guild.user_permissions_in(&perm_channel, &invoker);
        let bot_perms = guild.user_permissions_in(&perm_channel, &bot);
        SendCheck {
            found_in_guild: true,
            invoker_send: invoker_perms.contains(Permissions::SEND_MESSAGES),
            bot_send: bot_perms.contains(Permissions::SEND_MESSAGES),
        }
    }
}

async fn guild_text_channel(http: &Http, channel_id: u64) -> Option<GuildChannel> {
    match ChannelId::new(channel_id).to_channel(http).await {
        Ok(Channel::Guild(gc)) => Some(gc),
        _ => None,
    }
}

async fn permission_channel(http: &Http, channel: &GuildChannel) -> Option<GuildChannel> {
    match channel_scope(
        channel.kind,
        channel.id.get(),
        channel.parent_id.map(|p| p.get()),
    ) {
        ChannelScope::Channel(_) => Some(channel.clone()),
        ChannelScope::PublicThread { parent } => guild_text_channel(http, parent).await,
        ChannelScope::PrivateThread | ChannelScope::Direct => None,
    }
}

/// Permissions for an @mention. `None` means integrations cannot run (DM, missing
/// member, or the guild is not cached). Chat itself does not depend on this.
pub async fn resolve_message(ctx: &Context, msg: &Message) -> Option<ResolvedPerms> {
    let guild_id = msg.guild_id?;
    let member = msg.member.as_deref()?;
    let bot_id = ctx.cache.current_user().id;
    let fetched = msg.channel_id.to_channel(&ctx.http).await.ok()?;
    let Channel::Guild(gc) = fetched else {
        return None;
    };
    if gc.guild_id != guild_id {
        return None;
    }
    let scope = channel_scope(gc.kind, gc.id.get(), gc.parent_id.map(|p| p.get()));
    let private_thread = matches!(scope, ChannelScope::PrivateThread | ChannelScope::Direct);
    let perm_channel = match &scope {
        ChannelScope::Channel(_) => gc.clone(),
        ChannelScope::PublicThread { parent } => guild_text_channel(&ctx.http, *parent).await?,
        ChannelScope::PrivateThread | ChannelScope::Direct => gc.clone(),
    };
    let (invoker_perms, bot_member) = {
        let guild = ctx.cache.guild(guild_id)?;
        let invoker_perms =
            guild.partial_member_permissions_in(&perm_channel, msg.author.id, member);
        let cached_bot = guild.members.get(&bot_id).cloned();
        (invoker_perms, cached_bot)
    };
    let bot_member = match bot_member {
        Some(member) => member,
        None => guild_id.member(&ctx.http, bot_id).await.ok()?,
    };
    let bot_perms = {
        let guild = ctx.cache.guild(guild_id)?;
        guild.user_permissions_in(&perm_channel, &bot_member)
    };
    Some(ResolvedPerms {
        guild_id,
        channel_id: msg.channel_id,
        perm_channel_id: perm_channel.id,
        invoker_id: msg.author.id,
        invoker_perms,
        bot_perms,
        invoker_roles: member.roles.clone(),
        bot_id,
        bot_roles: bot_member.roles.clone(),
        // Not present on the message partial member. See the module comment.
        timed_out: false,
        private_thread,
        cache: ctx.cache.clone(),
        http: ctx.http.clone(),
    })
}

/// Button and slash-command path. Discord already computed `member_perms` for
/// the interaction channel, overwrites included. `None` bits fail closed.
pub struct InteractionPerms<'a> {
    pub guild_id: GuildId,
    pub channel_id: ChannelId,
    pub invoker_id: UserId,
    pub member_perms: Option<Permissions>,
    pub app_perms: Option<Permissions>,
    pub invoker_roles: Vec<RoleId>,
    pub timed_out: bool,
    pub private_thread: bool,
    pub bot_id: UserId,
    pub bot_member: Option<&'a Member>,
}

pub struct ResolvedPerms {
    pub guild_id: GuildId,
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
    pub cache: Arc<serenity::cache::Cache>,
    pub http: Arc<Http>,
}

pub fn resolve_interaction(
    input: InteractionPerms<'_>,
    cache: Arc<serenity::cache::Cache>,
    http: Arc<Http>,
) -> Option<ResolvedPerms> {
    let invoker_perms = input.member_perms?;
    let bot_perms = input.app_perms?;
    let bot_roles = input
        .bot_member
        .map(|m| m.roles.clone())
        .unwrap_or_default();
    Some(ResolvedPerms {
        guild_id: input.guild_id,
        channel_id: input.channel_id,
        perm_channel_id: input.channel_id,
        invoker_id: input.invoker_id,
        invoker_perms,
        bot_perms,
        invoker_roles: input.invoker_roles,
        bot_id: input.bot_id,
        bot_roles,
        timed_out: input.timed_out,
        private_thread: input.private_thread,
        cache,
        http,
    })
}

impl ResolvedPerms {
    #[cfg(test)]
    pub fn effective(&self) -> Permissions {
        effective_permissions(self.invoker_perms, self.bot_perms, self.timed_out)
    }

    #[cfg(test)]
    pub fn allows(&self, required: Permissions) -> bool {
        !self.private_thread && satisfies(self.effective(), required)
    }

    pub fn channel_view(&self) -> Arc<dyn ChannelView> {
        Arc::new(DiscordChannelView {
            cache: self.cache.clone(),
            http: self.http.clone(),
            invoker_id: self.invoker_id,
            bot_id: self.bot_id,
        })
    }
}

/// A named Discord permission from a manifest, such as `VIEW_CHANNEL`.
pub fn parse_permission_name(name: &str) -> Option<Permissions> {
    Some(match name {
        "VIEW_CHANNEL" => Permissions::VIEW_CHANNEL,
        "SEND_MESSAGES" => Permissions::SEND_MESSAGES,
        "SEND_MESSAGES_IN_THREADS" => Permissions::SEND_MESSAGES_IN_THREADS,
        "READ_MESSAGE_HISTORY" => Permissions::READ_MESSAGE_HISTORY,
        "MANAGE_MESSAGES" => Permissions::MANAGE_MESSAGES,
        "MANAGE_CHANNELS" => Permissions::MANAGE_CHANNELS,
        "MANAGE_GUILD" => Permissions::MANAGE_GUILD,
        "MANAGE_EVENTS" => Permissions::MANAGE_EVENTS,
        "MANAGE_ROLES" => Permissions::MANAGE_ROLES,
        "MENTION_EVERYONE" => Permissions::MENTION_EVERYONE,
        "ADD_REACTIONS" => Permissions::ADD_REACTIONS,
        "EMBED_LINKS" => Permissions::EMBED_LINKS,
        "ATTACH_FILES" => Permissions::ATTACH_FILES,
        "ADMINISTRATOR" => Permissions::ADMINISTRATOR,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_thread_uses_parent_channel() {
        assert_eq!(
            channel_scope(ChannelType::PublicThread, 9, Some(3)),
            ChannelScope::PublicThread { parent: 3 }
        );
        assert_eq!(
            channel_scope(ChannelType::NewsThread, 9, Some(4)),
            ChannelScope::PublicThread { parent: 4 }
        );
    }

    #[test]
    fn thread_without_parent_fails_closed() {
        assert_eq!(
            channel_scope(ChannelType::PublicThread, 9, None),
            ChannelScope::PrivateThread
        );
    }

    #[test]
    fn private_thread_and_dm_are_not_integration_channels() {
        assert_eq!(
            channel_scope(ChannelType::PrivateThread, 9, Some(3)),
            ChannelScope::PrivateThread
        );
        assert_eq!(
            channel_scope(ChannelType::Private, 9, None),
            ChannelScope::Direct
        );
        assert_eq!(
            channel_scope(ChannelType::Text, 9, None),
            ChannelScope::Channel(9)
        );
    }

    #[test]
    fn owner_and_admin_bits_satisfy_a_write() {
        // serenity returns `Permissions::all()` for the guild owner and for
        // ADMINISTRATOR, so a contains-check is the right test here.
        let required = Permissions::VIEW_CHANNEL | Permissions::SEND_MESSAGES;
        assert!(satisfies(Permissions::all(), required));
    }

    #[test]
    fn missing_bit_is_denied() {
        assert!(!satisfies(
            Permissions::VIEW_CHANNEL,
            Permissions::VIEW_CHANNEL | Permissions::SEND_MESSAGES
        ));
        assert!(satisfies(
            Permissions::VIEW_CHANNEL | Permissions::SEND_MESSAGES,
            Permissions::VIEW_CHANNEL
        ));
    }

    #[test]
    fn bot_intersection_can_deny_an_admin_invoker() {
        let effective = effective_permissions(Permissions::all(), Permissions::VIEW_CHANNEL, false);
        assert!(satisfies(effective, Permissions::VIEW_CHANNEL));
        assert!(!satisfies(effective, Permissions::SEND_MESSAGES));
    }

    #[test]
    fn timeout_keeps_view_and_drops_send() {
        let effective = effective_permissions(Permissions::all(), Permissions::all(), true);
        assert!(satisfies(effective, Permissions::VIEW_CHANNEL));
        assert!(!satisfies(
            effective,
            Permissions::SEND_MESSAGES | Permissions::MANAGE_EVENTS
        ));
    }

    #[test]
    fn private_thread_flag_blocks_even_with_bits() {
        let resolved = ResolvedPerms {
            guild_id: GuildId::new(1),
            channel_id: ChannelId::new(2),
            perm_channel_id: ChannelId::new(2),
            invoker_id: UserId::new(3),
            invoker_perms: Permissions::all(),
            bot_perms: Permissions::all(),
            invoker_roles: Vec::new(),
            bot_id: UserId::new(4),
            bot_roles: Vec::new(),
            timed_out: false,
            private_thread: true,
            cache: Arc::new(serenity::cache::Cache::new()),
            http: Arc::new(Http::new("")),
        };
        assert!(!resolved.allows(Permissions::VIEW_CHANNEL));
    }

    #[test]
    fn unknown_permission_name_is_rejected() {
        assert!(parse_permission_name("VIEW_CHANNEL").is_some());
        assert!(parse_permission_name("MANAGE_GUILD").is_some());
        assert!(parse_permission_name("NOT_A_PERM").is_none());
    }
}

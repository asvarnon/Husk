//! Per-turn Discord snapshot cache for admin tools.
//!
//! Confirm still uses a fresh gateway. This cache only covers the proposal
//! round, so back-to-back writes reuse one guild, channel, member, and thread
//! snapshot instead of repeating Discord HTTP.

use super::gateway::{
    CreateChannelRequest, CreateEventRequest, CreateInviteRequest, CreateThreadRequest,
    EditChannelRequest, EditEventRequest, GatewayError, GuildAdmin, InviteSnapshot,
    MessageSnapshot, PollWrite, RoleWrite, ScheduledEventSnapshot,
};
use super::policy::{
    ChannelSnapshot, GuildSnapshot, MemberSnapshot, OverwriteTarget, RoleSnapshot, ThreadSnapshot,
};
use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

pub struct CachingGuildAdmin {
    inner: Arc<dyn GuildAdmin>,
    cache: Mutex<SnapshotCache>,
}

#[derive(Default)]
struct SnapshotCache {
    guilds: HashMap<u64, GuildSnapshot>,
    members: HashMap<(u64, u64), MemberSnapshot>,
    channels: HashMap<u64, Vec<ChannelSnapshot>>,
    active_threads: HashMap<u64, Vec<ThreadSnapshot>>,
    all_threads: HashMap<u64, Vec<ThreadSnapshot>>,
    threads: HashMap<(u64, u64), ThreadSnapshot>,
}

impl CachingGuildAdmin {
    pub fn new(inner: Arc<dyn GuildAdmin>) -> Self {
        Self {
            inner,
            cache: Mutex::new(SnapshotCache::default()),
        }
    }

    fn remember_threads(&self, guild_id: u64, threads: &[ThreadSnapshot]) {
        let mut cache = self.cache.lock().expect("admin snapshot cache");
        for thread in threads {
            cache.threads.insert((guild_id, thread.id), thread.clone());
        }
    }

    fn invalidate_threads(&self, guild_id: u64) {
        let mut cache = self.cache.lock().expect("admin snapshot cache");
        cache.active_threads.remove(&guild_id);
        cache.all_threads.remove(&guild_id);
        cache
            .threads
            .retain(|(cached_guild, _), _| *cached_guild != guild_id);
    }
}

#[async_trait]
impl GuildAdmin for CachingGuildAdmin {
    async fn guild(&self, guild_id: u64) -> Result<GuildSnapshot, GatewayError> {
        if let Some(guild) = self
            .cache
            .lock()
            .expect("admin snapshot cache")
            .guilds
            .get(&guild_id)
            .cloned()
        {
            return Ok(guild);
        }
        let guild = self.inner.guild(guild_id).await?;
        self.cache
            .lock()
            .expect("admin snapshot cache")
            .guilds
            .insert(guild_id, guild.clone());
        Ok(guild)
    }

    async fn member(&self, guild_id: u64, user_id: u64) -> Result<MemberSnapshot, GatewayError> {
        if let Some(member) = self
            .cache
            .lock()
            .expect("admin snapshot cache")
            .members
            .get(&(guild_id, user_id))
            .cloned()
        {
            return Ok(member);
        }
        let member = self.inner.member(guild_id, user_id).await?;
        self.cache
            .lock()
            .expect("admin snapshot cache")
            .members
            .insert((guild_id, user_id), member.clone());
        Ok(member)
    }

    async fn members(&self, guild_id: u64) -> Result<Vec<MemberSnapshot>, GatewayError> {
        self.inner.members(guild_id).await
    }

    async fn search_members(
        &self,
        guild_id: u64,
        query: &str,
    ) -> Result<Vec<MemberSnapshot>, GatewayError> {
        self.inner.search_members(guild_id, query).await
    }

    async fn messages(
        &self,
        channel_id: u64,
        limit: u8,
        pinned_only: bool,
    ) -> Result<Vec<MessageSnapshot>, GatewayError> {
        self.inner.messages(channel_id, limit, pinned_only).await
    }

    async fn message(
        &self,
        channel_id: u64,
        message_id: u64,
    ) -> Result<MessageSnapshot, GatewayError> {
        self.inner.message(channel_id, message_id).await
    }

    async fn invites(&self, guild_id: u64) -> Result<Vec<InviteSnapshot>, GatewayError> {
        self.inner.invites(guild_id).await
    }

    async fn channels(&self, guild_id: u64) -> Result<Vec<ChannelSnapshot>, GatewayError> {
        if let Some(channels) = self
            .cache
            .lock()
            .expect("admin snapshot cache")
            .channels
            .get(&guild_id)
            .cloned()
        {
            return Ok(channels);
        }
        let channels = self.inner.channels(guild_id).await?;
        self.cache
            .lock()
            .expect("admin snapshot cache")
            .channels
            .insert(guild_id, channels.clone());
        Ok(channels)
    }

    async fn channel(
        &self,
        guild_id: u64,
        channel_id: u64,
    ) -> Result<ChannelSnapshot, GatewayError> {
        if let Some(channel) = self
            .cache
            .lock()
            .expect("admin snapshot cache")
            .channels
            .get(&guild_id)
            .and_then(|channels| channels.iter().find(|channel| channel.id == channel_id))
            .cloned()
        {
            return Ok(channel);
        }
        self.inner.channel(guild_id, channel_id).await
    }

    async fn threads(
        &self,
        guild_id: u64,
        include_archived: bool,
    ) -> Result<Vec<ThreadSnapshot>, GatewayError> {
        {
            let cache = self.cache.lock().expect("admin snapshot cache");
            if include_archived {
                if let Some(threads) = cache.all_threads.get(&guild_id) {
                    return Ok(threads.clone());
                }
            } else if let Some(threads) = cache.all_threads.get(&guild_id) {
                return Ok(threads
                    .iter()
                    .filter(|thread| !thread.archived)
                    .cloned()
                    .collect());
            } else if let Some(threads) = cache.active_threads.get(&guild_id) {
                return Ok(threads.clone());
            }
        }
        let threads = self.inner.threads(guild_id, include_archived).await?;
        self.remember_threads(guild_id, &threads);
        let mut cache = self.cache.lock().expect("admin snapshot cache");
        if include_archived {
            cache.all_threads.insert(guild_id, threads.clone());
            cache.active_threads.insert(
                guild_id,
                threads
                    .iter()
                    .filter(|thread| !thread.archived)
                    .cloned()
                    .collect(),
            );
        } else {
            cache.active_threads.insert(guild_id, threads.clone());
        }
        Ok(threads)
    }

    async fn thread(&self, guild_id: u64, thread_id: u64) -> Result<ThreadSnapshot, GatewayError> {
        if let Some(thread) = self
            .cache
            .lock()
            .expect("admin snapshot cache")
            .threads
            .get(&(guild_id, thread_id))
            .cloned()
        {
            return Ok(thread);
        }
        let thread = self.inner.thread(guild_id, thread_id).await?;
        self.cache
            .lock()
            .expect("admin snapshot cache")
            .threads
            .insert((guild_id, thread_id), thread.clone());
        Ok(thread)
    }

    async fn archive_thread(
        &self,
        guild_id: u64,
        thread_id: u64,
        reason: &str,
    ) -> Result<ThreadSnapshot, GatewayError> {
        let thread = self
            .inner
            .archive_thread(guild_id, thread_id, reason)
            .await?;
        self.invalidate_threads(guild_id);
        Ok(thread)
    }

    async fn create_channel(
        &self,
        guild_id: u64,
        req: CreateChannelRequest,
        reason: &str,
    ) -> Result<ChannelSnapshot, GatewayError> {
        self.inner.create_channel(guild_id, req, reason).await
    }

    async fn edit_channel(
        &self,
        channel_id: u64,
        req: EditChannelRequest,
        reason: &str,
    ) -> Result<ChannelSnapshot, GatewayError> {
        self.inner.edit_channel(channel_id, req, reason).await
    }

    async fn create_role(
        &self,
        guild_id: u64,
        write: RoleWrite,
        reason: &str,
    ) -> Result<RoleSnapshot, GatewayError> {
        self.inner.create_role(guild_id, write, reason).await
    }

    async fn edit_role(
        &self,
        guild_id: u64,
        role_id: u64,
        write: RoleWrite,
        reason: &str,
    ) -> Result<RoleSnapshot, GatewayError> {
        self.inner.edit_role(guild_id, role_id, write, reason).await
    }

    async fn put_overwrite(
        &self,
        channel_id: u64,
        target: OverwriteTarget,
        allow: serenity::all::Permissions,
        deny: serenity::all::Permissions,
        reason: &str,
    ) -> Result<(), GatewayError> {
        self.inner
            .put_overwrite(channel_id, target, allow, deny, reason)
            .await
    }

    async fn delete_overwrite(
        &self,
        channel_id: u64,
        target: OverwriteTarget,
        reason: &str,
    ) -> Result<(), GatewayError> {
        self.inner
            .delete_overwrite(channel_id, target, reason)
            .await
    }

    async fn delete_channel(&self, channel_id: u64, reason: &str) -> Result<(), GatewayError> {
        self.inner.delete_channel(channel_id, reason).await
    }

    async fn delete_role(
        &self,
        guild_id: u64,
        role_id: u64,
        reason: &str,
    ) -> Result<(), GatewayError> {
        self.inner.delete_role(guild_id, role_id, reason).await
    }

    async fn add_member_role(
        &self,
        guild_id: u64,
        user_id: u64,
        role_id: u64,
        reason: &str,
    ) -> Result<(), GatewayError> {
        self.inner
            .add_member_role(guild_id, user_id, role_id, reason)
            .await
    }

    async fn remove_member_role(
        &self,
        guild_id: u64,
        user_id: u64,
        role_id: u64,
        reason: &str,
    ) -> Result<(), GatewayError> {
        self.inner
            .remove_member_role(guild_id, user_id, role_id, reason)
            .await
    }

    async fn timeout_member(
        &self,
        guild_id: u64,
        user_id: u64,
        until_unix: Option<i64>,
        reason: &str,
    ) -> Result<(), GatewayError> {
        self.inner
            .timeout_member(guild_id, user_id, until_unix, reason)
            .await
    }

    async fn kick_member(
        &self,
        guild_id: u64,
        user_id: u64,
        reason: &str,
    ) -> Result<(), GatewayError> {
        self.inner.kick_member(guild_id, user_id, reason).await
    }

    async fn ban_member(
        &self,
        guild_id: u64,
        user_id: u64,
        delete_message_seconds: u32,
        reason: &str,
    ) -> Result<(), GatewayError> {
        self.inner
            .ban_member(guild_id, user_id, delete_message_seconds, reason)
            .await
    }

    async fn pin_message(
        &self,
        channel_id: u64,
        message_id: u64,
        reason: &str,
    ) -> Result<(), GatewayError> {
        self.inner.pin_message(channel_id, message_id, reason).await
    }

    async fn unpin_message(
        &self,
        channel_id: u64,
        message_id: u64,
        reason: &str,
    ) -> Result<(), GatewayError> {
        self.inner
            .unpin_message(channel_id, message_id, reason)
            .await
    }

    async fn delete_message(
        &self,
        channel_id: u64,
        message_id: u64,
        reason: &str,
    ) -> Result<(), GatewayError> {
        self.inner
            .delete_message(channel_id, message_id, reason)
            .await
    }

    async fn create_invite(
        &self,
        channel_id: u64,
        req: CreateInviteRequest,
        reason: &str,
    ) -> Result<InviteSnapshot, GatewayError> {
        self.inner.create_invite(channel_id, req, reason).await
    }

    async fn delete_invite(&self, code: &str, reason: &str) -> Result<(), GatewayError> {
        self.inner.delete_invite(code, reason).await
    }

    async fn send_message(
        &self,
        channel_id: u64,
        content: Option<&str>,
        poll: Option<&PollWrite>,
        bot_id: u64,
    ) -> Result<MessageSnapshot, GatewayError> {
        self.inner
            .send_message(channel_id, content, poll, bot_id)
            .await
    }

    async fn edit_message(
        &self,
        channel_id: u64,
        message_id: u64,
        content: &str,
    ) -> Result<MessageSnapshot, GatewayError> {
        self.inner
            .edit_message(channel_id, message_id, content)
            .await
    }

    async fn scheduled_events(
        &self,
        guild_id: u64,
    ) -> Result<Vec<ScheduledEventSnapshot>, GatewayError> {
        self.inner.scheduled_events(guild_id).await
    }

    async fn scheduled_event(
        &self,
        guild_id: u64,
        event_id: u64,
    ) -> Result<ScheduledEventSnapshot, GatewayError> {
        self.inner.scheduled_event(guild_id, event_id).await
    }

    async fn create_scheduled_event(
        &self,
        guild_id: u64,
        req: CreateEventRequest,
        reason: &str,
    ) -> Result<ScheduledEventSnapshot, GatewayError> {
        self.inner
            .create_scheduled_event(guild_id, req, reason)
            .await
    }

    async fn edit_scheduled_event(
        &self,
        guild_id: u64,
        event_id: u64,
        req: EditEventRequest,
        reason: &str,
    ) -> Result<ScheduledEventSnapshot, GatewayError> {
        self.inner
            .edit_scheduled_event(guild_id, event_id, req, reason)
            .await
    }

    async fn delete_scheduled_event(
        &self,
        guild_id: u64,
        event_id: u64,
        reason: &str,
    ) -> Result<(), GatewayError> {
        self.inner
            .delete_scheduled_event(guild_id, event_id, reason)
            .await
    }

    async fn create_thread(
        &self,
        guild_id: u64,
        channel_id: u64,
        req: CreateThreadRequest,
        reason: &str,
    ) -> Result<ThreadSnapshot, GatewayError> {
        let thread = self
            .inner
            .create_thread(guild_id, channel_id, req, reason)
            .await?;
        self.invalidate_threads(guild_id);
        Ok(thread)
    }
}

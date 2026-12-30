//! Per-turn Discord snapshot cache for admin tools.
//!
//! A chat turn wraps the gateway in [`CachingGuildAdmin`]. Reads reuse the guild
//! (roles included), channel, member, and thread snapshots taken earlier in that
//! turn. `Access::AutoWrite` mutations run through this cache. Each successful
//! write drops the entries it changed so the next read refetches from Discord.
//! Confirm-gated writes run later on a fresh gateway.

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

    /// A poisoned snapshot lock still holds the last map. Keep serving it.
    fn lock_cache(&self) -> std::sync::MutexGuard<'_, SnapshotCache> {
        self.cache.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn remember_threads(&self, guild_id: u64, threads: &[ThreadSnapshot]) {
        let mut cache = self.lock_cache();
        for thread in threads {
            cache.threads.insert((guild_id, thread.id), thread.clone());
        }
    }

    fn invalidate_threads(&self, guild_id: u64) {
        let mut cache = self.lock_cache();
        cache.active_threads.remove(&guild_id);
        cache.all_threads.remove(&guild_id);
        cache
            .threads
            .retain(|(cached_guild, _), _| *cached_guild != guild_id);
    }

    fn invalidate_channels_for_guild(&self, guild_id: u64) {
        self.lock_cache().channels.remove(&guild_id);
    }

    /// Drop every guild list that contains `channel_id`. A write can succeed for
    /// a channel this turn has not listed yet; clearing the map then keeps a
    /// partial snapshot from surviving the rest of the turn.
    fn invalidate_channels_for_channel(&self, channel_id: u64) {
        let mut cache = self.lock_cache();
        let guilds: Vec<u64> = cache
            .channels
            .iter()
            .filter(|(_, channels)| channels.iter().any(|channel| channel.id == channel_id))
            .map(|(guild_id, _)| *guild_id)
            .collect();
        if guilds.is_empty() {
            cache.channels.clear();
        } else {
            for guild_id in guilds {
                cache.channels.remove(&guild_id);
            }
        }
    }

    fn invalidate_guild(&self, guild_id: u64) {
        self.lock_cache().guilds.remove(&guild_id);
    }

    fn invalidate_member(&self, guild_id: u64, user_id: u64) {
        self.lock_cache().members.remove(&(guild_id, user_id));
    }
}

#[async_trait]
impl GuildAdmin for CachingGuildAdmin {
    async fn guild(&self, guild_id: u64) -> Result<GuildSnapshot, GatewayError> {
        if let Some(guild) = self.lock_cache().guilds.get(&guild_id).cloned() {
            return Ok(guild);
        }
        let guild = self.inner.guild(guild_id).await?;
        self.lock_cache().guilds.insert(guild_id, guild.clone());
        Ok(guild)
    }

    async fn member(&self, guild_id: u64, user_id: u64) -> Result<MemberSnapshot, GatewayError> {
        if let Some(member) = self.lock_cache().members.get(&(guild_id, user_id)).cloned() {
            return Ok(member);
        }
        let member = self.inner.member(guild_id, user_id).await?;
        self.lock_cache()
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
        if let Some(channels) = self.lock_cache().channels.get(&guild_id).cloned() {
            return Ok(channels);
        }
        let channels = self.inner.channels(guild_id).await?;
        self.lock_cache()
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
            .lock_cache()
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
            let cache = self.lock_cache();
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
        let mut cache = self.lock_cache();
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
            .lock_cache()
            .threads
            .get(&(guild_id, thread_id))
            .cloned()
        {
            return Ok(thread);
        }
        let thread = self.inner.thread(guild_id, thread_id).await?;
        self.lock_cache()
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
        let channel = self.inner.create_channel(guild_id, req, reason).await?;
        self.invalidate_channels_for_guild(guild_id);
        Ok(channel)
    }

    async fn edit_channel(
        &self,
        channel_id: u64,
        req: EditChannelRequest,
        reason: &str,
    ) -> Result<ChannelSnapshot, GatewayError> {
        let channel = self.inner.edit_channel(channel_id, req, reason).await?;
        self.invalidate_channels_for_channel(channel_id);
        Ok(channel)
    }

    async fn create_role(
        &self,
        guild_id: u64,
        write: RoleWrite,
        reason: &str,
    ) -> Result<RoleSnapshot, GatewayError> {
        let role = self.inner.create_role(guild_id, write, reason).await?;
        self.invalidate_guild(guild_id);
        Ok(role)
    }

    async fn edit_role(
        &self,
        guild_id: u64,
        role_id: u64,
        write: RoleWrite,
        reason: &str,
    ) -> Result<RoleSnapshot, GatewayError> {
        let role = self
            .inner
            .edit_role(guild_id, role_id, write, reason)
            .await?;
        self.invalidate_guild(guild_id);
        Ok(role)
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
            .await?;
        self.invalidate_channels_for_channel(channel_id);
        Ok(())
    }

    async fn delete_overwrite(
        &self,
        channel_id: u64,
        target: OverwriteTarget,
        reason: &str,
    ) -> Result<(), GatewayError> {
        self.inner
            .delete_overwrite(channel_id, target, reason)
            .await?;
        self.invalidate_channels_for_channel(channel_id);
        Ok(())
    }

    async fn delete_channel(&self, channel_id: u64, reason: &str) -> Result<(), GatewayError> {
        self.inner.delete_channel(channel_id, reason).await?;
        // Channel lists are the only channel-id to guild-id map in this cache.
        let guilds: Vec<u64> = {
            let cache = self.lock_cache();
            cache
                .channels
                .iter()
                .filter(|(_, channels)| channels.iter().any(|channel| channel.id == channel_id))
                .map(|(guild_id, _)| *guild_id)
                .collect()
        };
        self.invalidate_channels_for_channel(channel_id);
        if guilds.is_empty() {
            let mut cache = self.lock_cache();
            cache.active_threads.clear();
            cache.all_threads.clear();
            cache.threads.clear();
        } else {
            for guild_id in guilds {
                self.invalidate_threads(guild_id);
            }
        }
        Ok(())
    }

    async fn delete_role(
        &self,
        guild_id: u64,
        role_id: u64,
        reason: &str,
    ) -> Result<(), GatewayError> {
        self.inner.delete_role(guild_id, role_id, reason).await?;
        self.invalidate_guild(guild_id);
        Ok(())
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
            .await?;
        self.invalidate_member(guild_id, user_id);
        Ok(())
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
            .await?;
        self.invalidate_member(guild_id, user_id);
        Ok(())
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
            .await?;
        self.invalidate_member(guild_id, user_id);
        Ok(())
    }

    async fn kick_member(
        &self,
        guild_id: u64,
        user_id: u64,
        reason: &str,
    ) -> Result<(), GatewayError> {
        self.inner.kick_member(guild_id, user_id, reason).await?;
        self.invalidate_member(guild_id, user_id);
        Ok(())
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
            .await?;
        self.invalidate_member(guild_id, user_id);
        Ok(())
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

#[cfg(test)]
mod tests {
    use super::super::gateway::{
        CreateChannelRequest, CreateEventRequest, CreateInviteRequest, CreateThreadRequest,
        EditChannelRequest, EditEventRequest, GatewayError, GuildAdmin, InviteSnapshot,
        MessageSnapshot, PollWrite, RoleWrite, ScheduledEventSnapshot,
    };
    use super::super::policy::{
        ChannelKind, ChannelSnapshot, GuildSnapshot, MemberSnapshot, OverwriteSnapshot,
        OverwriteTarget, RoleSnapshot, ThreadSnapshot,
    };
    use super::CachingGuildAdmin;
    use async_trait::async_trait;
    use serenity::all::Permissions;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    const GUILD: u64 = 1;
    const OTHER: u64 = 2;

    struct FakeAdmin {
        state: Mutex<FakeState>,
    }

    struct FakeState {
        guilds: HashMap<u64, GuildSnapshot>,
        members: HashMap<(u64, u64), MemberSnapshot>,
        channels: HashMap<u64, Vec<ChannelSnapshot>>,
        threads: HashMap<u64, Vec<ThreadSnapshot>>,
        next_id: u64,
        guild_reads: HashMap<u64, usize>,
        member_reads: HashMap<(u64, u64), usize>,
        channel_reads: HashMap<u64, usize>,
        thread_list_reads: HashMap<u64, usize>,
        thread_reads: HashMap<u64, usize>,
    }

    impl FakeAdmin {
        fn new(guilds: Vec<GuildSnapshot>) -> Self {
            let mut state = FakeState {
                guilds: HashMap::new(),
                members: HashMap::new(),
                channels: HashMap::new(),
                threads: HashMap::new(),
                next_id: 1_000,
                guild_reads: HashMap::new(),
                member_reads: HashMap::new(),
                channel_reads: HashMap::new(),
                thread_list_reads: HashMap::new(),
                thread_reads: HashMap::new(),
            };
            for guild in guilds {
                let id = guild.id;
                state.guilds.insert(id, guild);
                state.channels.entry(id).or_default();
                state.threads.entry(id).or_default();
            }
            Self {
                state: Mutex::new(state),
            }
        }

        fn lock(&self) -> std::sync::MutexGuard<'_, FakeState> {
            self.state.lock().unwrap_or_else(|err| err.into_inner())
        }

        fn add_channel(&self, channel: ChannelSnapshot) {
            let mut state = self.lock();
            state
                .channels
                .entry(channel.guild_id)
                .or_default()
                .push(channel);
        }

        fn add_thread(&self, thread: ThreadSnapshot) {
            let mut state = self.lock();
            state
                .threads
                .entry(thread.guild_id)
                .or_default()
                .push(thread);
        }

        fn add_member(&self, guild_id: u64, member: MemberSnapshot) {
            self.lock().members.insert((guild_id, member.id), member);
        }

        fn guild_reads(&self, guild_id: u64) -> usize {
            self.lock().guild_reads.get(&guild_id).copied().unwrap_or(0)
        }

        fn member_reads(&self, guild_id: u64, user_id: u64) -> usize {
            self.lock()
                .member_reads
                .get(&(guild_id, user_id))
                .copied()
                .unwrap_or(0)
        }

        fn channel_reads(&self, guild_id: u64) -> usize {
            self.lock()
                .channel_reads
                .get(&guild_id)
                .copied()
                .unwrap_or(0)
        }

        fn thread_list_reads(&self, guild_id: u64) -> usize {
            self.lock()
                .thread_list_reads
                .get(&guild_id)
                .copied()
                .unwrap_or(0)
        }

        fn thread_reads(&self, guild_id: u64) -> usize {
            self.lock()
                .thread_reads
                .get(&guild_id)
                .copied()
                .unwrap_or(0)
        }

        fn channel_name(&self, channel_id: u64) -> Option<String> {
            self.lock().channels.values().find_map(|channels| {
                channels
                    .iter()
                    .find(|channel| channel.id == channel_id)
                    .map(|channel| channel.name.clone())
            })
        }
    }

    fn cached(fake: &Arc<FakeAdmin>) -> CachingGuildAdmin {
        CachingGuildAdmin::new(fake.clone())
    }

    fn guild(id: u64) -> GuildSnapshot {
        GuildSnapshot {
            id,
            owner_id: 99,
            roles: vec![role(id, "@everyone")],
        }
    }

    fn role(id: u64, name: &str) -> RoleSnapshot {
        RoleSnapshot {
            id,
            name: name.into(),
            position: 1,
            permissions: Permissions::empty(),
            color: 0,
            hoist: false,
            mentionable: false,
            managed: false,
            tags_present: false,
        }
    }

    fn person(id: u64, username: &str) -> MemberSnapshot {
        MemberSnapshot {
            id,
            username: username.into(),
            global_name: None,
            nick: None,
            roles: Vec::new(),
            is_bot: false,
        }
    }

    fn text_channel(id: u64, guild_id: u64, name: &str) -> ChannelSnapshot {
        ChannelSnapshot {
            id,
            guild_id,
            name: name.into(),
            kind: ChannelKind::Text,
            parent_id: None,
            position: 0,
            topic: None,
            overwrites: Vec::new(),
        }
    }

    fn public_thread(id: u64, guild_id: u64, parent_id: u64) -> ThreadSnapshot {
        ThreadSnapshot {
            id,
            guild_id,
            name: format!("thread-{id}"),
            parent_id: Some(parent_id),
            archived: false,
            locked: false,
            private: false,
        }
    }

    fn create_req(name: &str, kind: ChannelKind, parent_id: Option<u64>) -> CreateChannelRequest {
        CreateChannelRequest {
            name: name.into(),
            kind,
            parent_id,
            topic: None,
            position: None,
        }
    }

    fn rename(name: &str) -> EditChannelRequest {
        EditChannelRequest {
            name: Some(name.into()),
            ..EditChannelRequest::default()
        }
    }

    fn named_role(name: &str) -> RoleWrite {
        RoleWrite {
            name: Some(name.into()),
            ..RoleWrite::default()
        }
    }

    fn require_guild(state: &FakeState, guild_id: u64) -> Result<(), GatewayError> {
        if state.guilds.contains_key(&guild_id) {
            Ok(())
        } else {
            Err(GatewayError("unknown guild".into()))
        }
    }

    #[async_trait]
    impl GuildAdmin for FakeAdmin {
        async fn guild(&self, guild_id: u64) -> Result<GuildSnapshot, GatewayError> {
            let mut state = self.lock();
            *state.guild_reads.entry(guild_id).or_default() += 1;
            state
                .guilds
                .get(&guild_id)
                .cloned()
                .ok_or_else(|| GatewayError("unknown guild".into()))
        }

        async fn member(
            &self,
            guild_id: u64,
            user_id: u64,
        ) -> Result<MemberSnapshot, GatewayError> {
            let mut state = self.lock();
            *state.member_reads.entry((guild_id, user_id)).or_default() += 1;
            state
                .members
                .get(&(guild_id, user_id))
                .cloned()
                .ok_or_else(|| GatewayError("member not found".into()))
        }

        async fn members(&self, guild_id: u64) -> Result<Vec<MemberSnapshot>, GatewayError> {
            let _ = guild_id;
            Err(GatewayError("unused in cache tests".into()))
        }

        async fn search_members(
            &self,
            guild_id: u64,
            query: &str,
        ) -> Result<Vec<MemberSnapshot>, GatewayError> {
            let _ = (guild_id, query);
            Err(GatewayError("unused in cache tests".into()))
        }

        async fn messages(
            &self,
            channel_id: u64,
            limit: u8,
            pinned_only: bool,
        ) -> Result<Vec<MessageSnapshot>, GatewayError> {
            let _ = (channel_id, limit, pinned_only);
            Err(GatewayError("unused in cache tests".into()))
        }

        async fn message(
            &self,
            channel_id: u64,
            message_id: u64,
        ) -> Result<MessageSnapshot, GatewayError> {
            let _ = (channel_id, message_id);
            Err(GatewayError("unused in cache tests".into()))
        }

        async fn invites(&self, guild_id: u64) -> Result<Vec<InviteSnapshot>, GatewayError> {
            let _ = guild_id;
            Err(GatewayError("unused in cache tests".into()))
        }

        async fn channels(&self, guild_id: u64) -> Result<Vec<ChannelSnapshot>, GatewayError> {
            let mut state = self.lock();
            *state.channel_reads.entry(guild_id).or_default() += 1;
            state
                .channels
                .get(&guild_id)
                .cloned()
                .ok_or_else(|| GatewayError("unknown guild".into()))
        }

        async fn channel(
            &self,
            guild_id: u64,
            channel_id: u64,
        ) -> Result<ChannelSnapshot, GatewayError> {
            let _ = (guild_id, channel_id);
            Err(GatewayError("unused in cache tests".into()))
        }

        async fn threads(
            &self,
            guild_id: u64,
            include_archived: bool,
        ) -> Result<Vec<ThreadSnapshot>, GatewayError> {
            let mut state = self.lock();
            *state.thread_list_reads.entry(guild_id).or_default() += 1;
            let threads = state
                .threads
                .get(&guild_id)
                .cloned()
                .ok_or_else(|| GatewayError("unknown guild".into()))?;
            Ok(threads
                .into_iter()
                .filter(|thread| include_archived || !thread.archived)
                .collect())
        }

        async fn thread(
            &self,
            guild_id: u64,
            thread_id: u64,
        ) -> Result<ThreadSnapshot, GatewayError> {
            let mut state = self.lock();
            *state.thread_reads.entry(guild_id).or_default() += 1;
            state
                .threads
                .get(&guild_id)
                .and_then(|threads| threads.iter().find(|thread| thread.id == thread_id))
                .cloned()
                .ok_or_else(|| GatewayError("thread not found".into()))
        }

        async fn archive_thread(
            &self,
            guild_id: u64,
            thread_id: u64,
            reason: &str,
        ) -> Result<ThreadSnapshot, GatewayError> {
            let _ = (guild_id, thread_id, reason);
            Err(GatewayError("unused in cache tests".into()))
        }

        async fn create_channel(
            &self,
            guild_id: u64,
            req: CreateChannelRequest,
            reason: &str,
        ) -> Result<ChannelSnapshot, GatewayError> {
            let _ = reason;
            let mut state = self.lock();
            require_guild(&state, guild_id)?;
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
            state
                .channels
                .entry(guild_id)
                .or_default()
                .push(channel.clone());
            Ok(channel)
        }

        async fn edit_channel(
            &self,
            channel_id: u64,
            req: EditChannelRequest,
            reason: &str,
        ) -> Result<ChannelSnapshot, GatewayError> {
            let _ = reason;
            let mut state = self.lock();
            let channel = state
                .channels
                .values_mut()
                .find_map(|channels| channels.iter_mut().find(|channel| channel.id == channel_id))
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
                super::super::gateway::ParentEdit::Unchanged => {}
                super::super::gateway::ParentEdit::Clear => channel.parent_id = None,
                super::super::gateway::ParentEdit::Set(parent) => channel.parent_id = Some(parent),
            }
            Ok(channel.clone())
        }

        async fn create_role(
            &self,
            guild_id: u64,
            write: RoleWrite,
            reason: &str,
        ) -> Result<RoleSnapshot, GatewayError> {
            let _ = reason;
            let mut state = self.lock();
            require_guild(&state, guild_id)?;
            let id = state.next_id;
            state.next_id += 1;
            let role = role(id, write.name.as_deref().unwrap_or("new role"));
            let Some(guild) = state.guilds.get_mut(&guild_id) else {
                return Err(GatewayError("unknown guild".into()));
            };
            guild.roles.push(role.clone());
            Ok(role)
        }

        async fn edit_role(
            &self,
            guild_id: u64,
            role_id: u64,
            write: RoleWrite,
            reason: &str,
        ) -> Result<RoleSnapshot, GatewayError> {
            let _ = reason;
            let mut state = self.lock();
            let Some(guild) = state.guilds.get_mut(&guild_id) else {
                return Err(GatewayError("unknown guild".into()));
            };
            let Some(role) = guild.roles.iter_mut().find(|role| role.id == role_id) else {
                return Err(GatewayError("role not found".into()));
            };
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
            allow: Permissions,
            deny: Permissions,
            reason: &str,
        ) -> Result<(), GatewayError> {
            let _ = reason;
            let mut state = self.lock();
            let channel = state
                .channels
                .values_mut()
                .find_map(|channels| channels.iter_mut().find(|channel| channel.id == channel_id))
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
            let _ = reason;
            let mut state = self.lock();
            let channel = state
                .channels
                .values_mut()
                .find_map(|channels| channels.iter_mut().find(|channel| channel.id == channel_id))
                .ok_or_else(|| GatewayError("channel not found".into()))?;
            channel.overwrites.retain(|row| row.target != target);
            Ok(())
        }

        async fn delete_channel(&self, channel_id: u64, reason: &str) -> Result<(), GatewayError> {
            let _ = reason;
            let mut state = self.lock();
            let Some(guild_id) = state.channels.iter().find_map(|(guild_id, channels)| {
                channels
                    .iter()
                    .any(|channel| channel.id == channel_id)
                    .then_some(*guild_id)
            }) else {
                return Err(GatewayError("channel not found".into()));
            };
            let Some(channels) = state.channels.get_mut(&guild_id) else {
                return Err(GatewayError("channel not found".into()));
            };
            channels.retain(|channel| channel.id != channel_id);
            if let Some(threads) = state.threads.get_mut(&guild_id) {
                threads.retain(|thread| {
                    thread.id != channel_id && thread.parent_id != Some(channel_id)
                });
            }
            Ok(())
        }

        async fn delete_role(
            &self,
            guild_id: u64,
            role_id: u64,
            reason: &str,
        ) -> Result<(), GatewayError> {
            let _ = reason;
            let mut state = self.lock();
            let Some(guild) = state.guilds.get_mut(&guild_id) else {
                return Err(GatewayError("unknown guild".into()));
            };
            let before = guild.roles.len();
            guild.roles.retain(|role| role.id != role_id);
            if guild.roles.len() == before {
                return Err(GatewayError("role not found".into()));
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
            let _ = reason;
            let mut state = self.lock();
            let Some(member) = state.members.get_mut(&(guild_id, user_id)) else {
                return Err(GatewayError("member not found".into()));
            };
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
            let _ = reason;
            let mut state = self.lock();
            let Some(member) = state.members.get_mut(&(guild_id, user_id)) else {
                return Err(GatewayError("member not found".into()));
            };
            member.roles.retain(|id| *id != role_id);
            Ok(())
        }

        async fn timeout_member(
            &self,
            guild_id: u64,
            user_id: u64,
            until_unix: Option<i64>,
            reason: &str,
        ) -> Result<(), GatewayError> {
            let _ = (until_unix, reason);
            let mut state = self.lock();
            let Some(member) = state.members.get_mut(&(guild_id, user_id)) else {
                return Err(GatewayError("member not found".into()));
            };
            member.nick = Some("timeout".into());
            Ok(())
        }

        async fn kick_member(
            &self,
            guild_id: u64,
            user_id: u64,
            reason: &str,
        ) -> Result<(), GatewayError> {
            let _ = reason;
            let mut state = self.lock();
            if state.members.remove(&(guild_id, user_id)).is_none() {
                return Err(GatewayError("member not found".into()));
            }
            Ok(())
        }

        async fn ban_member(
            &self,
            guild_id: u64,
            user_id: u64,
            delete_message_seconds: u32,
            reason: &str,
        ) -> Result<(), GatewayError> {
            let _ = delete_message_seconds;
            self.kick_member(guild_id, user_id, reason).await
        }

        async fn pin_message(
            &self,
            channel_id: u64,
            message_id: u64,
            reason: &str,
        ) -> Result<(), GatewayError> {
            let _ = (channel_id, message_id, reason);
            Err(GatewayError("unused in cache tests".into()))
        }

        async fn unpin_message(
            &self,
            channel_id: u64,
            message_id: u64,
            reason: &str,
        ) -> Result<(), GatewayError> {
            let _ = (channel_id, message_id, reason);
            Err(GatewayError("unused in cache tests".into()))
        }

        async fn delete_message(
            &self,
            channel_id: u64,
            message_id: u64,
            reason: &str,
        ) -> Result<(), GatewayError> {
            let _ = (channel_id, message_id, reason);
            Err(GatewayError("unused in cache tests".into()))
        }

        async fn create_invite(
            &self,
            channel_id: u64,
            req: CreateInviteRequest,
            reason: &str,
        ) -> Result<InviteSnapshot, GatewayError> {
            let _ = (channel_id, req, reason);
            Err(GatewayError("unused in cache tests".into()))
        }

        async fn delete_invite(&self, code: &str, reason: &str) -> Result<(), GatewayError> {
            let _ = (code, reason);
            Err(GatewayError("unused in cache tests".into()))
        }

        async fn send_message(
            &self,
            channel_id: u64,
            content: Option<&str>,
            poll: Option<&PollWrite>,
            bot_id: u64,
        ) -> Result<MessageSnapshot, GatewayError> {
            let _ = (channel_id, content, poll, bot_id);
            Err(GatewayError("unused in cache tests".into()))
        }

        async fn edit_message(
            &self,
            channel_id: u64,
            message_id: u64,
            content: &str,
        ) -> Result<MessageSnapshot, GatewayError> {
            let _ = (channel_id, message_id, content);
            Err(GatewayError("unused in cache tests".into()))
        }

        async fn scheduled_events(
            &self,
            guild_id: u64,
        ) -> Result<Vec<ScheduledEventSnapshot>, GatewayError> {
            let _ = guild_id;
            Err(GatewayError("unused in cache tests".into()))
        }

        async fn scheduled_event(
            &self,
            guild_id: u64,
            event_id: u64,
        ) -> Result<ScheduledEventSnapshot, GatewayError> {
            let _ = (guild_id, event_id);
            Err(GatewayError("unused in cache tests".into()))
        }

        async fn create_scheduled_event(
            &self,
            guild_id: u64,
            req: CreateEventRequest,
            reason: &str,
        ) -> Result<ScheduledEventSnapshot, GatewayError> {
            let _ = (guild_id, req, reason);
            Err(GatewayError("unused in cache tests".into()))
        }

        async fn edit_scheduled_event(
            &self,
            guild_id: u64,
            event_id: u64,
            req: EditEventRequest,
            reason: &str,
        ) -> Result<ScheduledEventSnapshot, GatewayError> {
            let _ = (guild_id, event_id, req, reason);
            Err(GatewayError("unused in cache tests".into()))
        }

        async fn delete_scheduled_event(
            &self,
            guild_id: u64,
            event_id: u64,
            reason: &str,
        ) -> Result<(), GatewayError> {
            let _ = (guild_id, event_id, reason);
            Err(GatewayError("unused in cache tests".into()))
        }

        async fn create_thread(
            &self,
            guild_id: u64,
            channel_id: u64,
            req: CreateThreadRequest,
            reason: &str,
        ) -> Result<ThreadSnapshot, GatewayError> {
            let _ = (guild_id, channel_id, req, reason);
            Err(GatewayError("unused in cache tests".into()))
        }
    }

    #[tokio::test]
    async fn same_turn_create_refetches_category_then_child() {
        let fake = Arc::new(FakeAdmin::new(vec![guild(GUILD)]));
        let cached = cached(&fake);

        let before = cached.channels(GUILD).await.expect("initial channel list");
        assert!(before.is_empty(), "guild starts with no channels");

        let category = cached
            .create_channel(
                GUILD,
                create_req("Projects", ChannelKind::Category, None),
                "audit",
            )
            .await
            .expect("create category");
        let listed = cached.channels(GUILD).await.expect("list after category");
        let parent = listed
            .iter()
            .find(|channel| channel.name == "Projects")
            .expect("new category is visible for the child create");
        assert_eq!(parent.id, category.id);
        assert_eq!(parent.kind, ChannelKind::Category);

        let child = cached
            .create_channel(
                GUILD,
                create_req("design", ChannelKind::Text, Some(parent.id)),
                "audit",
            )
            .await
            .expect("create child channel");
        let listed = cached.channels(GUILD).await.expect("list after child");
        assert!(
            listed.iter().any(|channel| {
                channel.id == child.id && channel.parent_id == Some(category.id)
            }),
            "child channel is parented to the category created in this turn"
        );
        assert_eq!(fake.channel_reads(GUILD), 3, "each list refetches");
    }

    #[tokio::test]
    async fn channel_mutations_invalidate_that_guild_only() {
        let fake = Arc::new(FakeAdmin::new(vec![guild(GUILD), guild(OTHER)]));
        fake.add_channel(text_channel(10, GUILD, "general"));
        fake.add_channel(text_channel(20, OTHER, "other"));
        fake.add_thread(public_thread(80, GUILD, 10));
        fake.add_thread(public_thread(81, OTHER, 20));
        let cached = cached(&fake);

        cached.channels(GUILD).await.expect("guild channels");
        cached.channels(OTHER).await.expect("other channels");
        cached.threads(GUILD, false).await.expect("guild threads");
        cached.threads(OTHER, false).await.expect("other threads");
        cached.thread(GUILD, 80).await.expect("guild thread");
        assert_eq!(
            fake.thread_reads(GUILD),
            0,
            "the thread list already filled the per-id snapshot"
        );

        let edited = cached
            .edit_channel(10, rename("renamed"), "audit")
            .await
            .expect("edit channel");
        assert_eq!(edited.name, "renamed");
        let listed = cached.channels(GUILD).await.expect("channels after edit");
        assert_eq!(listed[0].name, "renamed");
        assert_eq!(fake.channel_reads(GUILD), 2);
        assert_eq!(
            fake.channel_reads(OTHER),
            1,
            "other guild list stays cached"
        );

        cached
            .put_overwrite(
                10,
                OverwriteTarget::Role(GUILD),
                Permissions::SEND_MESSAGES,
                Permissions::empty(),
                "audit",
            )
            .await
            .expect("put overwrite");
        let listed = cached
            .channels(GUILD)
            .await
            .expect("channels after overwrite");
        assert_eq!(listed[0].overwrites.len(), 1);
        assert_eq!(listed[0].overwrites[0].target, OverwriteTarget::Role(GUILD));
        assert_eq!(fake.channel_reads(GUILD), 3);
        assert_eq!(fake.channel_reads(OTHER), 1);

        cached
            .delete_overwrite(10, OverwriteTarget::Role(GUILD), "audit")
            .await
            .expect("delete overwrite");
        let listed = cached
            .channels(GUILD)
            .await
            .expect("channels after overwrite delete");
        assert!(listed[0].overwrites.is_empty());
        assert_eq!(fake.channel_reads(GUILD), 4);

        cached
            .delete_channel(10, "audit")
            .await
            .expect("delete channel");
        let listed = cached.channels(GUILD).await.expect("channels after delete");
        assert!(listed.is_empty(), "deleted channel leaves the list");
        assert_eq!(fake.channel_reads(GUILD), 5);
        assert_eq!(fake.channel_reads(OTHER), 1);

        let threads = cached
            .threads(GUILD, false)
            .await
            .expect("threads after delete");
        assert!(threads.is_empty(), "parent delete drops its threads");
        assert!(
            cached.thread(GUILD, 80).await.is_err(),
            "thread snapshot is gone"
        );
        assert_eq!(fake.thread_list_reads(GUILD), 2);
        assert_eq!(
            fake.thread_reads(GUILD),
            1,
            "deleted thread id is refetched"
        );
        assert_eq!(
            fake.thread_list_reads(OTHER),
            1,
            "another guild's threads stay cached"
        );
        let other = cached.channels(OTHER).await.expect("other still cached");
        assert_eq!(other[0].name, "other");
        assert_eq!(fake.channel_reads(OTHER), 1);
    }

    #[tokio::test]
    async fn uncached_channel_write_clears_every_snapshot() {
        let fake = Arc::new(FakeAdmin::new(vec![guild(GUILD), guild(OTHER)]));
        fake.add_channel(text_channel(10, GUILD, "general"));
        fake.add_channel(text_channel(20, OTHER, "other"));
        fake.add_thread(public_thread(80, GUILD, 10));
        fake.add_thread(public_thread(81, OTHER, 20));
        let cached = cached(&fake);

        cached.channels(GUILD).await.expect("prime guild channels");
        cached
            .threads(GUILD, false)
            .await
            .expect("prime guild threads");
        cached
            .threads(OTHER, false)
            .await
            .expect("prime other threads");
        cached.thread(GUILD, 80).await.expect("prime one thread");

        cached
            .edit_channel(20, rename("renamed"), "audit")
            .await
            .expect("edit a channel this turn has not listed");
        let listed = cached
            .channels(GUILD)
            .await
            .expect("guild channels refetched");
        assert_eq!(listed[0].name, "general");
        assert_eq!(
            fake.channel_reads(GUILD),
            2,
            "a missing channel id drops every cached channel list"
        );
        assert_eq!(fake.channel_name(20).as_deref(), Some("renamed"));

        cached
            .delete_channel(20, "audit")
            .await
            .expect("delete a channel absent from the cache");
        cached
            .channels(GUILD)
            .await
            .expect("channels cleared again");
        assert_eq!(fake.channel_reads(GUILD), 3);
        assert_eq!(fake.thread_reads(GUILD), 0);
        cached
            .thread(GUILD, 80)
            .await
            .expect("single thread cleared and refetched");
        assert_eq!(fake.thread_reads(GUILD), 1);
        cached
            .threads(GUILD, true)
            .await
            .expect("guild threads cleared");
        cached
            .threads(OTHER, false)
            .await
            .expect("other threads cleared");
        assert_eq!(fake.thread_list_reads(GUILD), 2);
        assert_eq!(fake.thread_list_reads(OTHER), 2);
    }

    #[tokio::test]
    async fn role_writes_refetch_that_guild() {
        let fake = Arc::new(FakeAdmin::new(vec![guild(GUILD), guild(OTHER)]));
        let cached = cached(&fake);

        let before = cached.guild(GUILD).await.expect("initial guild");
        assert_eq!(before.roles.len(), 1);
        let _ = cached.guild(OTHER).await.expect("other guild");

        let created = cached
            .create_role(GUILD, named_role("Helper"), "audit")
            .await
            .expect("create role");
        let snapshot = cached.guild(GUILD).await.expect("guild after create");
        assert!(snapshot.roles.iter().any(|role| role.id == created.id));
        assert_eq!(fake.guild_reads(GUILD), 2);
        assert_eq!(fake.guild_reads(OTHER), 1);

        cached
            .edit_role(GUILD, created.id, named_role("Helper 2"), "audit")
            .await
            .expect("edit role");
        let snapshot = cached.guild(GUILD).await.expect("guild after edit");
        assert!(snapshot.roles.iter().any(|role| role.name == "Helper 2"));
        assert_eq!(fake.guild_reads(GUILD), 3);

        cached
            .delete_role(GUILD, created.id, "audit")
            .await
            .expect("delete role");
        let snapshot = cached.guild(GUILD).await.expect("guild after delete");
        assert!(snapshot.roles.iter().all(|role| role.id != created.id));
        assert_eq!(fake.guild_reads(GUILD), 4);
        assert_eq!(fake.guild_reads(OTHER), 1);
    }

    #[tokio::test]
    async fn member_writes_refetch_that_member() {
        let fake = Arc::new(FakeAdmin::new(vec![guild(GUILD)]));
        fake.add_member(GUILD, person(7, "ada"));
        fake.add_member(GUILD, person(8, "bea"));
        fake.add_member(GUILD, person(9, "cy"));
        let cached = cached(&fake);

        let ada = cached.member(GUILD, 7).await.expect("ada");
        assert!(ada.roles.is_empty());

        cached
            .add_member_role(GUILD, 7, 15, "audit")
            .await
            .expect("add role");
        let ada = cached.member(GUILD, 7).await.expect("ada after add");
        assert_eq!(ada.roles, vec![15]);
        assert_eq!(fake.member_reads(GUILD, 7), 2);

        cached
            .remove_member_role(GUILD, 7, 15, "audit")
            .await
            .expect("remove role");
        let ada = cached.member(GUILD, 7).await.expect("ada after remove");
        assert!(ada.roles.is_empty());
        assert_eq!(fake.member_reads(GUILD, 7), 3);

        cached
            .timeout_member(GUILD, 7, Some(1_700_000_000), "audit")
            .await
            .expect("timeout");
        let ada = cached.member(GUILD, 7).await.expect("ada after timeout");
        assert_eq!(ada.nick.as_deref(), Some("timeout"));
        assert_eq!(fake.member_reads(GUILD, 7), 4);

        let _ = cached.member(GUILD, 8).await.expect("bea");
        cached.kick_member(GUILD, 8, "audit").await.expect("kick");
        assert!(
            cached.member(GUILD, 8).await.is_err(),
            "kicked member is refetched"
        );
        assert_eq!(fake.member_reads(GUILD, 8), 2);
        assert_eq!(fake.member_reads(GUILD, 7), 4, "ada stays cached");

        let _ = cached.member(GUILD, 9).await.expect("cy");
        cached.ban_member(GUILD, 9, 0, "audit").await.expect("ban");
        assert!(
            cached.member(GUILD, 9).await.is_err(),
            "banned member is refetched"
        );
        assert_eq!(fake.member_reads(GUILD, 9), 2);
    }

    #[tokio::test]
    async fn failed_writes_leave_cached_snapshots_in_place() {
        let fake = Arc::new(FakeAdmin::new(vec![guild(GUILD)]));
        fake.add_channel(text_channel(10, GUILD, "general"));
        fake.add_thread(public_thread(80, GUILD, 10));
        fake.add_member(GUILD, person(7, "ada"));
        let cached = cached(&fake);

        let channels = cached.channels(GUILD).await.expect("channels");
        let guild_snapshot = cached.guild(GUILD).await.expect("guild");
        let member = cached.member(GUILD, 7).await.expect("member");
        let threads = cached.threads(GUILD, false).await.expect("threads");
        assert_eq!(channels[0].name, "general");
        assert_eq!(guild_snapshot.roles.len(), 1);
        assert!(member.roles.is_empty());
        assert_eq!(threads.len(), 1);

        assert!(cached
            .create_channel(999, create_req("nope", ChannelKind::Text, None), "audit")
            .await
            .is_err());
        assert!(cached
            .edit_channel(999, rename("nope"), "audit")
            .await
            .is_err());
        assert!(cached
            .put_overwrite(
                999,
                OverwriteTarget::Role(GUILD),
                Permissions::SEND_MESSAGES,
                Permissions::empty(),
                "audit",
            )
            .await
            .is_err());
        assert!(cached
            .delete_overwrite(999, OverwriteTarget::Role(GUILD), "audit")
            .await
            .is_err());
        assert!(cached.delete_channel(999, "audit").await.is_err());
        assert!(cached
            .create_role(999, named_role("nope"), "audit")
            .await
            .is_err());
        assert!(cached
            .edit_role(GUILD, 999, named_role("nope"), "audit")
            .await
            .is_err());
        assert!(cached.delete_role(GUILD, 999, "audit").await.is_err());
        assert!(cached
            .add_member_role(GUILD, 999, 15, "audit")
            .await
            .is_err());
        assert!(cached
            .remove_member_role(GUILD, 999, 15, "audit")
            .await
            .is_err());
        assert!(cached
            .timeout_member(GUILD, 999, None, "audit")
            .await
            .is_err());
        assert!(cached.kick_member(GUILD, 999, "audit").await.is_err());
        assert!(cached.ban_member(GUILD, 999, 0, "audit").await.is_err());

        let channels = cached.channels(GUILD).await.expect("channels still cached");
        let guild_snapshot = cached.guild(GUILD).await.expect("guild still cached");
        let member = cached.member(GUILD, 7).await.expect("member still cached");
        let threads = cached
            .threads(GUILD, false)
            .await
            .expect("threads still cached");
        assert_eq!(channels[0].name, "general");
        assert_eq!(guild_snapshot.roles.len(), 1);
        assert_eq!(member.nick, None);
        assert_eq!(threads[0].id, 80);
        assert_eq!(fake.channel_reads(GUILD), 1);
        assert_eq!(fake.guild_reads(GUILD), 1);
        assert_eq!(fake.member_reads(GUILD, 7), 1);
        assert_eq!(fake.thread_list_reads(GUILD), 1);
    }
}

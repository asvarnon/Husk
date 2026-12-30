//! Pure authorization and invariant checks for Discord server management.
//!
//! Every function here takes plain snapshots. Tests do not need Discord HTTP.
//! Guild-level bits and channel bits are computed from roles and overwrites,
//! not from [`crate::tools::ToolContext`], whose permissions are channel-scoped.

use serenity::all::Permissions;
use std::cmp::Ordering;

/// Channel kinds the admin tools distinguish.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelKind {
    Category,
    Text,
    Voice,
    Stage,
    Other,
}

impl ChannelKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ChannelKind::Category => "category",
            ChannelKind::Text => "text",
            ChannelKind::Voice => "voice",
            ChannelKind::Stage => "stage",
            ChannelKind::Other => "other",
        }
    }

    pub fn is_text(self) -> bool {
        matches!(self, ChannelKind::Text)
    }

    pub fn is_voice_or_stage(self) -> bool {
        matches!(self, ChannelKind::Voice | ChannelKind::Stage)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverwriteTarget {
    Role(u64),
    Member(u64),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoleSnapshot {
    pub id: u64,
    pub name: String,
    pub position: u16,
    pub permissions: Permissions,
    pub color: u32,
    pub hoist: bool,
    pub mentionable: bool,
    pub managed: bool,
    pub tags_present: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemberSnapshot {
    pub id: u64,
    pub username: String,
    pub global_name: Option<String>,
    pub nick: Option<String>,
    pub roles: Vec<u64>,
    pub is_bot: bool,
}

impl MemberSnapshot {
    /// Server nick, then global display name, then username.
    pub fn display_name(&self) -> &str {
        nonempty(self.nick.as_deref())
            .or_else(|| nonempty(self.global_name.as_deref()))
            .unwrap_or(self.username.as_str())
    }
}

fn nonempty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OverwriteSnapshot {
    pub target: OverwriteTarget,
    pub allow: Permissions,
    pub deny: Permissions,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChannelSnapshot {
    pub id: u64,
    pub guild_id: u64,
    pub name: String,
    pub kind: ChannelKind,
    pub parent_id: Option<u64>,
    pub position: u16,
    pub topic: Option<String>,
    pub overwrites: Vec<OverwriteSnapshot>,
}

/// Public guild thread. Private threads are omitted from listings and archives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadSnapshot {
    pub id: u64,
    pub guild_id: u64,
    pub name: String,
    pub parent_id: Option<u64>,
    pub archived: bool,
    pub locked: bool,
    pub private: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuildSnapshot {
    pub id: u64,
    pub owner_id: u64,
    pub roles: Vec<RoleSnapshot>,
}

impl GuildSnapshot {
    pub fn role(&self, id: u64) -> Option<&RoleSnapshot> {
        self.roles.iter().find(|role| role.id == id)
    }

    pub fn everyone(&self) -> Option<&RoleSnapshot> {
        self.role(self.id)
    }
}

/// Discord permission calculation needs the guild, the member, and optionally a channel.
#[derive(Clone, Debug)]
pub struct Actor<'a> {
    pub guild: &'a GuildSnapshot,
    pub member: &'a MemberSnapshot,
}

impl Actor<'_> {
    pub fn is_owner(&self) -> bool {
        self.member.id == self.guild.owner_id
    }

    pub fn guild_permissions(&self) -> Permissions {
        guild_permissions(self.guild, self.member)
    }

    pub fn channel_permissions(&self, channel: &ChannelSnapshot) -> Permissions {
        channel_permissions(self.guild, self.member, channel)
    }

    pub fn is_admin(&self) -> bool {
        self.is_owner()
            || self
                .guild_permissions()
                .contains(Permissions::ADMINISTRATOR)
    }
}

/// Role order matching Serenity's [`serenity::all::Role`] `Ord`: higher position
/// wins; equal position, the lower id is higher.
pub fn role_cmp(left: &RoleSnapshot, right: &RoleSnapshot) -> Ordering {
    if left.position == right.position {
        right.id.cmp(&left.id)
    } else {
        left.position.cmp(&right.position)
    }
}

pub fn highest_role<'a>(
    guild: &'a GuildSnapshot,
    member: &MemberSnapshot,
) -> Option<&'a RoleSnapshot> {
    let mut best = guild.everyone();
    for role_id in &member.roles {
        let Some(role) = guild.role(*role_id) else {
            continue;
        };
        best = Some(match best {
            Some(current) if role_cmp(role, current) == Ordering::Greater => role,
            Some(current) => current,
            None => role,
        });
    }
    best
}

/// Guild owner gets every bit. Otherwise `@everyone` plus the member's roles.
/// `ADMINISTRATOR` expands to every bit, matching Discord.
pub fn guild_permissions(guild: &GuildSnapshot, member: &MemberSnapshot) -> Permissions {
    if member.id == guild.owner_id {
        return Permissions::all();
    }
    let mut perms = guild
        .everyone()
        .map(|role| role.permissions)
        .unwrap_or_else(Permissions::empty);
    for role_id in &member.roles {
        if let Some(role) = guild.role(*role_id) {
            perms |= role.permissions;
        }
    }
    if perms.contains(Permissions::ADMINISTRATOR) {
        Permissions::all()
    } else {
        perms
    }
}

/// Channel permissions: guild bits, then `@everyone` overwrite, role overwrites,
/// then the member overwrite. Owner and `ADMINISTRATOR` skip overwrites.
pub fn channel_permissions(
    guild: &GuildSnapshot,
    member: &MemberSnapshot,
    channel: &ChannelSnapshot,
) -> Permissions {
    if member.id == guild.owner_id {
        return Permissions::all();
    }
    let mut perms = guild_permissions(guild, member);
    if perms.contains(Permissions::ADMINISTRATOR) {
        return Permissions::all();
    }

    if let Some(overwrite) = find_overwrite(channel, OverwriteTarget::Role(guild.id)) {
        perms = apply_overwrite(perms, overwrite);
    }

    let mut role_allow = Permissions::empty();
    let mut role_deny = Permissions::empty();
    for role_id in &member.roles {
        if *role_id == guild.id {
            continue;
        }
        if let Some(overwrite) = find_overwrite(channel, OverwriteTarget::Role(*role_id)) {
            role_allow |= overwrite.allow;
            role_deny |= overwrite.deny;
        }
    }
    perms &= !role_deny;
    perms |= role_allow;

    if let Some(overwrite) = find_overwrite(channel, OverwriteTarget::Member(member.id)) {
        perms = apply_overwrite(perms, overwrite);
    }
    perms
}

fn apply_overwrite(perms: Permissions, overwrite: &OverwriteSnapshot) -> Permissions {
    (perms & !overwrite.deny) | overwrite.allow
}

pub fn find_overwrite(
    channel: &ChannelSnapshot,
    target: OverwriteTarget,
) -> Option<&OverwriteSnapshot> {
    channel.overwrites.iter().find(|row| row.target == target)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PolicyError {
    Denied(String),
    Invalid(String),
}

impl PolicyError {
    pub fn into_tool_text(self) -> String {
        match self {
            PolicyError::Denied(msg) => {
                if msg.starts_with("denied:") {
                    msg
                } else {
                    format!("denied: {msg}")
                }
            }
            PolicyError::Invalid(msg) => {
                if msg.starts_with("error:") {
                    msg
                } else {
                    format!("error: {msg}")
                }
            }
        }
    }
}

/// Human-readable Discord permission names, matching the labels in Discord's UI.
const PERMISSION_LABELS: &[(Permissions, &str)] = &[
    (Permissions::CREATE_INSTANT_INVITE, "Create Instant Invite"),
    (Permissions::KICK_MEMBERS, "Kick Members"),
    (Permissions::BAN_MEMBERS, "Ban Members"),
    (Permissions::ADMINISTRATOR, "Administrator"),
    (Permissions::MANAGE_CHANNELS, "Manage Channels"),
    (Permissions::MANAGE_GUILD, "Manage Server"),
    (Permissions::ADD_REACTIONS, "Add Reactions"),
    (Permissions::VIEW_AUDIT_LOG, "View Audit Log"),
    (Permissions::VIEW_CHANNEL, "View Channel"),
    (Permissions::SEND_MESSAGES, "Send Messages"),
    (Permissions::SEND_TTS_MESSAGES, "Send TTS Messages"),
    (Permissions::MANAGE_MESSAGES, "Manage Messages"),
    (Permissions::EMBED_LINKS, "Embed Links"),
    (Permissions::ATTACH_FILES, "Attach Files"),
    (Permissions::READ_MESSAGE_HISTORY, "Read Message History"),
    (Permissions::MENTION_EVERYONE, "Mention @everyone"),
    (Permissions::USE_EXTERNAL_EMOJIS, "Use External Emoji"),
    (Permissions::VIEW_GUILD_INSIGHTS, "View Server Insights"),
    (Permissions::CONNECT, "Connect"),
    (Permissions::SPEAK, "Speak"),
    (Permissions::MUTE_MEMBERS, "Mute Members"),
    (Permissions::DEAFEN_MEMBERS, "Deafen Members"),
    (Permissions::MOVE_MEMBERS, "Move Members"),
    (Permissions::USE_VAD, "Use Voice Activity"),
    (Permissions::PRIORITY_SPEAKER, "Priority Speaker"),
    (Permissions::STREAM, "Video"),
    (Permissions::MANAGE_ROLES, "Manage Roles"),
    (Permissions::MANAGE_WEBHOOKS, "Manage Webhooks"),
    (Permissions::MANAGE_GUILD_EXPRESSIONS, "Manage Expressions"),
    (
        Permissions::USE_APPLICATION_COMMANDS,
        "Use Application Commands",
    ),
    (Permissions::REQUEST_TO_SPEAK, "Request to Speak"),
    (Permissions::MANAGE_EVENTS, "Manage Events"),
    (Permissions::MANAGE_THREADS, "Manage Threads"),
    (Permissions::CREATE_PUBLIC_THREADS, "Create Public Threads"),
    (
        Permissions::CREATE_PRIVATE_THREADS,
        "Create Private Threads",
    ),
    (Permissions::USE_EXTERNAL_STICKERS, "Use External Stickers"),
    (
        Permissions::SEND_MESSAGES_IN_THREADS,
        "Send Messages in Threads",
    ),
    (Permissions::USE_EMBEDDED_ACTIVITIES, "Use Activities"),
    (Permissions::MODERATE_MEMBERS, "Moderate Members"),
    (Permissions::USE_SOUNDBOARD, "Use Soundboard"),
    (Permissions::CREATE_EVENTS, "Create Events"),
    (Permissions::USE_EXTERNAL_SOUNDS, "Use External Sounds"),
    (Permissions::SEND_VOICE_MESSAGES, "Send Voice Messages"),
    (Permissions::SEND_POLLS, "Send Polls"),
    (Permissions::USE_EXTERNAL_APPS, "Use External Apps"),
];

/// Discord UI names for every bit set in `needed`, joined for an error or prompt.
pub fn permission_label(needed: Permissions) -> String {
    let names: Vec<&str> = PERMISSION_LABELS
        .iter()
        .filter(|(bit, _)| needed.contains(*bit))
        .map(|(_, name)| *name)
        .collect();
    join_permission_names(&names)
}

fn join_permission_names(names: &[&str]) -> String {
    match names {
        [] => "the required permission".into(),
        [one] => (*one).to_string(),
        [first, second] => format!("{first} and {second}"),
        [rest @ .., last] => format!("{}, and {last}", rest.join(", ")),
    }
}

pub fn missing_guild_permission_text(who: &str, needed: Permissions) -> String {
    format!(
        "{who} is missing {} at the guild level",
        permission_label(needed)
    )
}

pub fn missing_channel_permission_text(who: &str, needed: Permissions, channel: &str) -> String {
    format!(
        "{who} is missing {} in #{channel}",
        permission_label(needed)
    )
}

/// Discord refused the bot's HTTP call with Missing Permissions.
pub fn bot_missing_from_discord(needed: Permissions, channel: Option<&str>) -> PolicyError {
    match channel {
        Some(name) => PolicyError::Denied(missing_channel_permission_text("the bot", needed, name)),
        None => PolicyError::Denied(missing_guild_permission_text("the bot", needed)),
    }
}

/// Discord `<t:unix:F>` so each viewer sees the event in their own local time.
pub fn discord_timestamp_f(rfc3339: &str) -> String {
    match serenity::all::Timestamp::parse(rfc3339.trim()) {
        Ok(stamp) => format!("<t:{}:F>", stamp.unix_timestamp()),
        Err(_) => rfc3339.to_string(),
    }
}

pub fn format_event_window(start: Option<&str>, end: Option<&str>) -> String {
    match (start, end) {
        (Some(start), Some(end)) => format!(
            "{} to {}",
            discord_timestamp_f(start),
            discord_timestamp_f(end)
        ),
        (Some(start), None) => discord_timestamp_f(start),
        (None, Some(end)) => format!("ending {}", discord_timestamp_f(end)),
        (None, None) => String::new(),
    }
}

fn actor_holds_guild(actor: &Actor<'_>, needed: Permissions, owner_bypasses: bool) -> bool {
    (owner_bypasses && actor.is_owner()) || actor.guild_permissions().contains(needed)
}

fn actor_holds_channel(
    actor: &Actor<'_>,
    channel: &ChannelSnapshot,
    needed: Permissions,
    owner_bypasses: bool,
) -> bool {
    (owner_bypasses && actor.is_owner()) || actor.channel_permissions(channel).contains(needed)
}

fn missing_party_text(
    user_ok: bool,
    bot_ok: bool,
    needed: Permissions,
    channel: Option<&str>,
) -> Option<String> {
    let label = |who: &str| match channel {
        Some(name) => missing_channel_permission_text(who, needed, name),
        None => missing_guild_permission_text(who, needed),
    };
    match (user_ok, bot_ok) {
        (true, true) => None,
        (false, true) => Some(label("the user")),
        (true, false) => Some(label("the bot")),
        (false, false) => Some(match channel {
            Some(name) => format!(
                "the user and the bot are missing {} in #{name}",
                permission_label(needed)
            ),
            None => format!(
                "the user and the bot are missing {} at the guild level",
                permission_label(needed)
            ),
        }),
    }
}

/// Both invoker and bot must hold `needed` at guild level. The owner bypasses
/// the invoker check; the bot never bypasses its own bits.
pub fn authorize_guild_action(
    invoker: &Actor<'_>,
    bot: &Actor<'_>,
    needed: Permissions,
) -> Result<(), PolicyError> {
    let user_ok = actor_holds_guild(invoker, needed, true);
    let bot_ok = actor_holds_guild(bot, needed, false);
    match missing_party_text(user_ok, bot_ok, needed, None) {
        None => Ok(()),
        Some(text) => Err(PolicyError::Denied(text)),
    }
}

pub fn authorize_channel_action(
    invoker: &Actor<'_>,
    bot: &Actor<'_>,
    channel: &ChannelSnapshot,
    needed: Permissions,
) -> Result<(), PolicyError> {
    if channel.guild_id != invoker.guild.id {
        return Err(PolicyError::Denied(
            "that channel is not in this server".into(),
        ));
    }
    let user_ok = actor_holds_channel(invoker, channel, needed, true);
    let bot_ok = actor_holds_channel(bot, channel, needed, false);
    match missing_party_text(user_ok, bot_ok, needed, Some(&channel.name)) {
        None => Ok(()),
        Some(text) => Err(PolicyError::Denied(text)),
    }
}

pub fn is_everyone(guild_id: u64, role_id: u64) -> bool {
    guild_id == role_id
}

pub fn is_managed_role(role: &RoleSnapshot) -> bool {
    role.managed || role.tags_present
}

pub fn authorize_edit_role(
    invoker: &Actor<'_>,
    bot: &Actor<'_>,
    role: &RoleSnapshot,
) -> Result<(), PolicyError> {
    authorize_guild_action(invoker, bot, Permissions::MANAGE_ROLES)?;
    refuse_protected_role(invoker.guild.id, role, "edited")?;
    require_hierarchy(invoker, bot, role)
}

/// Same hierarchy and protection rules as editing: `@everyone`, managed roles,
/// and any role at or above the invoker (unless owner) or the bot.
pub fn authorize_delete_role(
    invoker: &Actor<'_>,
    bot: &Actor<'_>,
    role: &RoleSnapshot,
) -> Result<(), PolicyError> {
    authorize_guild_action(invoker, bot, Permissions::MANAGE_ROLES)?;
    refuse_protected_role(invoker.guild.id, role, "deleted")?;
    require_hierarchy(invoker, bot, role)
}

fn refuse_protected_role(
    guild_id: u64,
    role: &RoleSnapshot,
    verb: &str,
) -> Result<(), PolicyError> {
    if is_everyone(guild_id, role.id) {
        return Err(PolicyError::Denied(format!(
            "the @everyone role cannot be {verb}"
        )));
    }
    if is_managed_role(role) {
        return Err(PolicyError::Denied(format!(
            "managed roles cannot be {verb}"
        )));
    }
    Ok(())
}

/// Hint appended when a channel overwrite targets an `ADMINISTRATOR` role the
/// bot cannot modify. Discord already lets that role ignore overwrites.
const ADMINISTRATOR_OVERWRITE_BYPASS_HINT: &str = "this role has Discord's ADMINISTRATOR permission and already bypasses channel overwrites, so no overwrite is needed for it. Denying VIEW_CHANNEL on @everyone alone restricts the channel to administrators";

/// True when the bot's highest role is missing or is not strictly above `role`.
fn bot_role_hierarchy_blocks(bot: &Actor<'_>, role: &RoleSnapshot) -> bool {
    match highest_role(bot.guild, bot.member) {
        Some(bot_top) => role_cmp(bot_top, role) != Ordering::Greater,
        None => true,
    }
}

/// Same strict hierarchy as [`require_hierarchy`]. When a channel overwrite
/// targets an `ADMINISTRATOR` role at or above the bot, the denial includes a
/// hint that the overwrite is unnecessary.
pub fn require_overwrite_role_hierarchy(
    invoker: &Actor<'_>,
    bot: &Actor<'_>,
    role: &RoleSnapshot,
) -> Result<(), PolicyError> {
    match require_hierarchy(invoker, bot, role) {
        Ok(()) => Ok(()),
        Err(PolicyError::Denied(msg))
            if bot_role_hierarchy_blocks(bot, role)
                && role.permissions.contains(Permissions::ADMINISTRATOR) =>
        {
            Err(PolicyError::Denied(format!(
                "{msg}. {ADMINISTRATOR_OVERWRITE_BYPASS_HINT}"
            )))
        }
        Err(err) => Err(err),
    }
}

/// The bot must sit strictly above `role`. The owner skips the invoker half.
pub fn require_hierarchy(
    invoker: &Actor<'_>,
    bot: &Actor<'_>,
    role: &RoleSnapshot,
) -> Result<(), PolicyError> {
    let bot_top = highest_role(bot.guild, bot.member)
        .ok_or_else(|| PolicyError::Denied("the bot has no roles in this server".into()))?;
    if role_cmp(bot_top, role) != Ordering::Greater {
        return Err(PolicyError::Denied(
            "the bot's highest role is not above that role".into(),
        ));
    }
    if invoker.is_owner() {
        return Ok(());
    }
    let invoker_top = highest_role(invoker.guild, invoker.member)
        .ok_or_else(|| PolicyError::Denied("you have no roles in this server".into()))?;
    if role_cmp(invoker_top, role) != Ordering::Greater {
        return Err(PolicyError::Denied(
            "your highest role is not above that role".into(),
        ));
    }
    Ok(())
}

/// Kick, ban, timeout, and similar moderation. Channel permission overwrites
/// must not use this check: Discord allows overwrites for the owner and for
/// members whose roles sit above the bot.
pub fn require_member_hierarchy(
    invoker: &Actor<'_>,
    bot: &Actor<'_>,
    target: &MemberSnapshot,
) -> Result<(), PolicyError> {
    if target.id == invoker.guild.owner_id {
        return Err(PolicyError::Denied(
            "the server owner is above every role".into(),
        ));
    }
    let target_top = highest_role(invoker.guild, target)
        .ok_or_else(|| PolicyError::Denied("that member has no roles in this server".into()))?;
    require_hierarchy(invoker, bot, target_top)
}

/// Kick, ban, and timeout refuse the invoker, the bot, the owner, and anyone
/// whose highest role is at or above the invoker or the bot.
pub fn authorize_moderate_member(
    invoker: &Actor<'_>,
    bot: &Actor<'_>,
    target: &MemberSnapshot,
    needed: Permissions,
) -> Result<(), PolicyError> {
    authorize_guild_action(invoker, bot, needed)?;
    if target.id == invoker.member.id {
        return Err(PolicyError::Denied(
            "you cannot moderate yourself with these tools".into(),
        ));
    }
    if target.id == bot.member.id {
        return Err(PolicyError::Denied("the bot cannot moderate itself".into()));
    }
    require_member_hierarchy(invoker, bot, target)
}

pub fn authorize_member_role(
    invoker: &Actor<'_>,
    bot: &Actor<'_>,
    role: &RoleSnapshot,
) -> Result<(), PolicyError> {
    authorize_guild_action(invoker, bot, Permissions::MANAGE_ROLES)?;
    refuse_protected_role(invoker.guild.id, role, "assigned or removed")?;
    require_hierarchy(invoker, bot, role)
}

pub fn authorize_invite_delete(invoker: &Actor<'_>, bot: &Actor<'_>) -> Result<(), PolicyError> {
    let held = |actor: &Actor<'_>| {
        let perms = actor.guild_permissions();
        perms.contains(Permissions::MANAGE_GUILD) || perms.contains(Permissions::MANAGE_CHANNELS)
    };
    let user_ok = invoker.is_owner() || held(invoker);
    let bot_ok = held(bot);
    match (user_ok, bot_ok) {
        (true, true) => {}
        (false, true) => {
            return Err(PolicyError::Denied(
                "the user is missing Manage Server or Manage Channels at the guild level".into(),
            ));
        }
        (true, false) => {
            return Err(PolicyError::Denied(
                "the bot is missing Manage Server or Manage Channels at the guild level".into(),
            ));
        }
        (false, false) => {
            return Err(PolicyError::Denied(
                "the user and the bot are missing Manage Server or Manage Channels at the guild level"
                    .into(),
            ));
        }
    }
    Ok(())
}

pub fn moderate_permission(action: &str) -> Result<Permissions, PolicyError> {
    match action {
        "timeout" => Ok(Permissions::MODERATE_MEMBERS),
        "kick" => Ok(Permissions::KICK_MEMBERS),
        "ban" => Ok(Permissions::BAN_MEMBERS),
        _ => Err(PolicyError::Invalid(
            "action must be \"timeout\", \"kick\", or \"ban\"".into(),
        )),
    }
}

/// Canonical channel-applicable overwrite names and bits. Guild-only bits are
/// omitted. Parse also accepts `MANAGE_PERMISSIONS` as an alias of `MANAGE_ROLES`.
pub const CHANNEL_PERMISSIONS: &[(&str, Permissions)] = &[
    ("CREATE_INSTANT_INVITE", Permissions::CREATE_INSTANT_INVITE),
    ("MANAGE_CHANNELS", Permissions::MANAGE_CHANNELS),
    ("ADD_REACTIONS", Permissions::ADD_REACTIONS),
    ("VIEW_CHANNEL", Permissions::VIEW_CHANNEL),
    ("SEND_MESSAGES", Permissions::SEND_MESSAGES),
    ("SEND_TTS_MESSAGES", Permissions::SEND_TTS_MESSAGES),
    ("MANAGE_MESSAGES", Permissions::MANAGE_MESSAGES),
    ("EMBED_LINKS", Permissions::EMBED_LINKS),
    ("ATTACH_FILES", Permissions::ATTACH_FILES),
    ("READ_MESSAGE_HISTORY", Permissions::READ_MESSAGE_HISTORY),
    ("MENTION_EVERYONE", Permissions::MENTION_EVERYONE),
    ("USE_EXTERNAL_EMOJIS", Permissions::USE_EXTERNAL_EMOJIS),
    ("CONNECT", Permissions::CONNECT),
    ("SPEAK", Permissions::SPEAK),
    ("MUTE_MEMBERS", Permissions::MUTE_MEMBERS),
    ("DEAFEN_MEMBERS", Permissions::DEAFEN_MEMBERS),
    ("MOVE_MEMBERS", Permissions::MOVE_MEMBERS),
    ("USE_VAD", Permissions::USE_VAD),
    ("PRIORITY_SPEAKER", Permissions::PRIORITY_SPEAKER),
    ("STREAM", Permissions::STREAM),
    ("MANAGE_ROLES", Permissions::MANAGE_ROLES),
    ("MANAGE_WEBHOOKS", Permissions::MANAGE_WEBHOOKS),
    (
        "USE_APPLICATION_COMMANDS",
        Permissions::USE_APPLICATION_COMMANDS,
    ),
    ("REQUEST_TO_SPEAK", Permissions::REQUEST_TO_SPEAK),
    ("MANAGE_EVENTS", Permissions::MANAGE_EVENTS),
    ("MANAGE_THREADS", Permissions::MANAGE_THREADS),
    ("CREATE_PUBLIC_THREADS", Permissions::CREATE_PUBLIC_THREADS),
    (
        "CREATE_PRIVATE_THREADS",
        Permissions::CREATE_PRIVATE_THREADS,
    ),
    ("USE_EXTERNAL_STICKERS", Permissions::USE_EXTERNAL_STICKERS),
    (
        "SEND_MESSAGES_IN_THREADS",
        Permissions::SEND_MESSAGES_IN_THREADS,
    ),
    (
        "USE_EMBEDDED_ACTIVITIES",
        Permissions::USE_EMBEDDED_ACTIVITIES,
    ),
    ("USE_SOUNDBOARD", Permissions::USE_SOUNDBOARD),
    ("CREATE_EVENTS", Permissions::CREATE_EVENTS),
    ("USE_EXTERNAL_SOUNDS", Permissions::USE_EXTERNAL_SOUNDS),
    ("SEND_VOICE_MESSAGES", Permissions::SEND_VOICE_MESSAGES),
    (
        "SET_VOICE_CHANNEL_STATUS",
        Permissions::SET_VOICE_CHANNEL_STATUS,
    ),
    ("SEND_POLLS", Permissions::SEND_POLLS),
    ("USE_EXTERNAL_APPS", Permissions::USE_EXTERNAL_APPS),
];

/// Canonical names accepted on channel overwrite `allow`, `deny`, and `clear`.
pub fn channel_permission_names() -> Vec<&'static str> {
    CHANNEL_PERMISSIONS.iter().map(|(name, _)| *name).collect()
}

/// Channel-applicable overwrite bits only. Guild-only names are rejected even
/// when [`crate::perms::parse_permission_name`] would accept them.
pub fn parse_channel_permission(name: &str) -> Option<Permissions> {
    let upper = name.trim().to_ascii_uppercase();
    // Discord's channel UI labels this "Manage Permissions".
    if upper == "MANAGE_PERMISSIONS" {
        return Some(Permissions::MANAGE_ROLES);
    }
    CHANNEL_PERMISSIONS
        .iter()
        .find(|(candidate, _)| *candidate == upper)
        .map(|(_, bit)| *bit)
}

pub fn parse_permission_list(names: &[String]) -> Result<Permissions, PolicyError> {
    let mut bits = Permissions::empty();
    for name in names {
        if name.chars().all(|c| c.is_ascii_digit()) {
            return Err(PolicyError::Invalid(
                "permission overwrites accept named permissions, not raw bitmasks".into(),
            ));
        }
        let Some(bit) = parse_channel_permission(name) else {
            return Err(PolicyError::Invalid(format!(
                "'{name}' is not a channel permission that can be overwritten"
            )));
        };
        bits |= bit;
    }
    Ok(bits)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OverwritePatch {
    pub allow: Permissions,
    pub deny: Permissions,
    pub clear: Permissions,
}

/// Read-modify-write of one target's overwrite. `clear` drops bits from both
/// allow and deny. Empty allow and deny means the overwrite should be deleted.
pub fn merge_overwrite(
    current_allow: Permissions,
    current_deny: Permissions,
    patch: &OverwritePatch,
) -> (Permissions, Permissions) {
    let mut allow = (current_allow | patch.allow) & !patch.deny & !patch.clear;
    let mut deny = (current_deny | patch.deny) & !patch.allow & !patch.clear;
    // A bit cannot sit in both lists.
    let both = allow & deny;
    allow &= !both;
    deny &= !both;
    (allow, deny)
}

pub fn overwrite_is_empty(allow: Permissions, deny: Permissions) -> bool {
    allow.is_empty() && deny.is_empty()
}

/// Invoker cannot allow or deny bits they do not hold in the channel, unless
/// they are the owner or have Administrator.
pub fn check_overwrite_escalation(
    invoker: &Actor<'_>,
    channel: &ChannelSnapshot,
    patch: &OverwritePatch,
) -> Result<(), PolicyError> {
    if invoker.is_admin() {
        return Ok(());
    }
    let held = invoker.channel_permissions(channel);
    let asked = patch.allow | patch.deny;
    if !held.contains(asked) {
        return Err(PolicyError::Denied(
            "you cannot grant or deny a permission you do not have in that channel".into(),
        ));
    }
    Ok(())
}

fn bot_holds_target(bot: &MemberSnapshot, guild_id: u64, target: OverwriteTarget) -> bool {
    match target {
        OverwriteTarget::Member(id) => id == bot.id,
        OverwriteTarget::Role(id) => id == guild_id || bot.roles.contains(&id),
    }
}

/// After the patch, the bot must keep View Channel and Manage Roles if the
/// target is the bot or a role the bot holds. The invoker must keep those bits
/// unless they are the owner or an administrator.
pub fn check_overwrite_lockout(
    invoker: &Actor<'_>,
    bot: &Actor<'_>,
    channel: &ChannelSnapshot,
    target: OverwriteTarget,
    new_allow: Permissions,
    new_deny: Permissions,
) -> Result<(), PolicyError> {
    let mut next = channel.clone();
    next.overwrites.retain(|row| row.target != target);
    if !overwrite_is_empty(new_allow, new_deny) {
        next.overwrites.push(OverwriteSnapshot {
            target,
            allow: new_allow,
            deny: new_deny,
        });
    }

    let critical = Permissions::VIEW_CHANNEL | Permissions::MANAGE_ROLES;
    if bot_holds_target(bot.member, bot.guild.id, target) {
        let bot_after = bot.channel_permissions(&next);
        if !bot_after.contains(Permissions::VIEW_CHANNEL) {
            return Err(PolicyError::Denied(
                "that overwrite would hide the channel from the bot".into(),
            ));
        }
        if !bot_after.contains(Permissions::MANAGE_ROLES) {
            return Err(PolicyError::Denied(
                "that overwrite would remove Manage Permissions from the bot".into(),
            ));
        }
        let _ = critical;
    }

    if invoker.is_admin() {
        return Ok(());
    }
    let invoker_after = invoker.channel_permissions(&next);
    if !invoker_after.contains(Permissions::VIEW_CHANNEL) {
        return Err(PolicyError::Denied(
            "that overwrite would hide the channel from you".into(),
        ));
    }
    if !invoker_after.contains(Permissions::MANAGE_ROLES) {
        return Err(PolicyError::Denied(
            "that overwrite would remove Manage Permissions from you".into(),
        ));
    }
    Ok(())
}

pub fn resolve_named<'a, T, FId, FName>(
    items: &'a [T],
    query: &str,
    id_of: FId,
    name_of: FName,
    kind: &str,
) -> Result<&'a T, PolicyError>
where
    FId: Fn(&T) -> u64,
    FName: Fn(&T) -> &str,
{
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Err(PolicyError::Invalid(format!("{kind} is required")));
    }
    if let Ok(id) = trimmed.parse::<u64>() {
        return items
            .iter()
            .find(|item| id_of(item) == id)
            .ok_or_else(|| PolicyError::Invalid(format!("no {kind} with id {id} in this server")));
    }
    let needle = trimmed.to_ascii_lowercase();
    let matches: Vec<&T> = items
        .iter()
        .filter(|item| {
            name_of(item).eq_ignore_ascii_case(&needle)
                || name_of(item).to_ascii_lowercase() == needle
        })
        .collect();
    match matches.as_slice() {
        [one] => Ok(*one),
        [] => Err(PolicyError::Invalid(format!(
            "no {kind} named '{trimmed}' in this server"
        ))),
        many => {
            let ids: Vec<String> = many.iter().map(|item| id_of(item).to_string()).collect();
            Err(PolicyError::Invalid(format!(
                "several {kind}s are named '{trimmed}'; pass an id ({})",
                ids.join(", ")
            )))
        }
    }
}

/// Strip Discord `<#id>` mentions and a leading `#` so channel lookup accepts
/// ids, mentions, and names.
pub fn normalize_channel_query(query: &str) -> &str {
    let trimmed = query.trim();
    if let Some(inner) = trimmed
        .strip_prefix("<#")
        .and_then(|rest| rest.strip_suffix('>'))
    {
        return inner.trim();
    }
    trimmed.strip_prefix('#').unwrap_or(trimmed).trim()
}

pub fn resolve_channel<'a>(
    channels: &'a [ChannelSnapshot],
    query: &str,
) -> Result<&'a ChannelSnapshot, PolicyError> {
    resolve_named(
        channels,
        normalize_channel_query(query),
        |c| c.id,
        |c| c.name.as_str(),
        "channel",
    )
}

pub fn resolve_category<'a>(
    channels: &'a [ChannelSnapshot],
    query: &str,
) -> Result<&'a ChannelSnapshot, PolicyError> {
    let found = resolve_channel(channels, query)?;
    if found.kind != ChannelKind::Category {
        return Err(PolicyError::Invalid(format!(
            "'{}' is not a category",
            found.name
        )));
    }
    Ok(found)
}

pub fn resolve_role<'a>(
    roles: &'a [RoleSnapshot],
    query: &str,
) -> Result<&'a RoleSnapshot, PolicyError> {
    resolve_named(roles, query, |r| r.id, |r| r.name.as_str(), "role")
}

pub fn resolve_thread<'a>(
    threads: &'a [ThreadSnapshot],
    query: &str,
) -> Result<&'a ThreadSnapshot, PolicyError> {
    let public: Vec<&ThreadSnapshot> = threads.iter().filter(|thread| !thread.private).collect();
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Err(PolicyError::Invalid("thread is required".into()));
    }
    let normalized = normalize_channel_query(trimmed);
    if let Ok(id) = normalized.parse::<u64>() {
        return public
            .iter()
            .copied()
            .find(|thread| thread.id == id)
            .ok_or_else(|| PolicyError::Invalid(format!("no thread with id {id} in this server")));
    }
    let needle = normalized.to_ascii_lowercase();
    let trimmed = normalized;
    let matches: Vec<&ThreadSnapshot> = public
        .iter()
        .copied()
        .filter(|thread| thread.name.eq_ignore_ascii_case(&needle))
        .collect();
    match matches.as_slice() {
        [one] => Ok(*one),
        [] => Err(PolicyError::Invalid(format!(
            "no thread named '{trimmed}' in this server"
        ))),
        many => {
            let ids: Vec<String> = many.iter().map(|thread| thread.id.to_string()).collect();
            Err(PolicyError::Invalid(format!(
                "several threads are named '{trimmed}'; pass an id ({})",
                ids.join(", ")
            )))
        }
    }
}

/// Current conversation thread, or the channel / parent channel of that thread.
pub fn refuse_current_thread(thread_id: u64, current_channel_id: u64) -> Result<(), PolicyError> {
    if thread_id == current_channel_id {
        return Err(PolicyError::Denied(
            "the current thread cannot be archived".into(),
        ));
    }
    Ok(())
}

pub fn refuse_current_channel(
    channel_id: u64,
    current_channel_id: u64,
    perm_channel_id: u64,
) -> Result<(), PolicyError> {
    if channel_id == current_channel_id || channel_id == perm_channel_id {
        return Err(PolicyError::Denied(
            "the current channel cannot be deleted".into(),
        ));
    }
    Ok(())
}

pub fn require_category_parent(
    channels: &[ChannelSnapshot],
    guild_id: u64,
    parent_id: u64,
) -> Result<&ChannelSnapshot, PolicyError> {
    let parent = channels
        .iter()
        .find(|c| c.id == parent_id)
        .ok_or_else(|| PolicyError::Invalid("parent category was not found".into()))?;
    if parent.guild_id != guild_id {
        return Err(PolicyError::Denied(
            "parent category is not in this server".into(),
        ));
    }
    if parent.kind != ChannelKind::Category {
        return Err(PolicyError::Invalid(
            "parent must be a category in this server".into(),
        ));
    }
    Ok(parent)
}

pub fn check_topic_allowed(kind: ChannelKind, topic: Option<&str>) -> Result<(), PolicyError> {
    if topic.is_some() && !kind.is_text() {
        return Err(PolicyError::Invalid(
            "topic is only valid on text channels".into(),
        ));
    }
    Ok(())
}

pub fn check_category_has_no_parent(
    kind: ChannelKind,
    parent: Option<u64>,
) -> Result<(), PolicyError> {
    if kind == ChannelKind::Category && parent.is_some() {
        return Err(PolicyError::Invalid(
            "categories cannot have a parent".into(),
        ));
    }
    Ok(())
}

pub fn parse_color(raw: &str) -> Result<u32, PolicyError> {
    let hex = raw.trim().trim_start_matches('#');
    if hex.len() != 6 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(PolicyError::Invalid(
            "color must be a 6-digit hex value such as #5865F2".into(),
        ));
    }
    u32::from_str_radix(hex, 16).map_err(|_| {
        PolicyError::Invalid("color must be a 6-digit hex value such as #5865F2".into())
    })
}

pub fn validate_name(name: &str, kind: &str) -> Result<String, PolicyError> {
    let trimmed = name.trim();
    let len = trimmed.chars().count();
    if len == 0 || len > 100 {
        return Err(PolicyError::Invalid(format!(
            "{kind} name must be 1 to 100 characters"
        )));
    }
    Ok(trimmed.to_string())
}

pub const DISCORD_MESSAGE_MAX_CHARS: usize = 2000;
pub const POLL_QUESTION_MAX_CHARS: usize = 300;
pub const POLL_ANSWER_MAX_CHARS: usize = 55;
pub const POLL_ANSWER_MIN: usize = 2;
pub const POLL_ANSWER_MAX: usize = 10;
pub const POLL_DURATION_MIN_HOURS: u16 = 1;
pub const POLL_DURATION_MAX_HOURS: u16 = 768;
pub const POLL_DURATION_DEFAULT_HOURS: u16 = 24;
pub const EVENT_DESCRIPTION_MAX_CHARS: usize = 1000;
pub const EVENT_LOCATION_MAX_CHARS: usize = 100;

pub fn validate_message_content(content: &str) -> Result<String, PolicyError> {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return Err(PolicyError::Invalid("content must not be empty".into()));
    }
    if trimmed.chars().count() > DISCORD_MESSAGE_MAX_CHARS {
        return Err(PolicyError::Invalid(format!(
            "content must be at most {DISCORD_MESSAGE_MAX_CHARS} characters"
        )));
    }
    Ok(trimmed.to_string())
}

pub fn validate_optional_message_content(
    content: Option<&str>,
) -> Result<Option<String>, PolicyError> {
    match content.map(str::trim).filter(|value| !value.is_empty()) {
        None => Ok(None),
        Some(value) => Ok(Some(validate_message_content(value)?)),
    }
}

pub fn validate_poll_question(question: &str) -> Result<String, PolicyError> {
    let trimmed = question.trim();
    let len = trimmed.chars().count();
    if len == 0 || len > POLL_QUESTION_MAX_CHARS {
        return Err(PolicyError::Invalid(format!(
            "poll_question must be 1 to {POLL_QUESTION_MAX_CHARS} characters"
        )));
    }
    Ok(trimmed.to_string())
}

pub fn validate_poll_answers(answers: &[String]) -> Result<Vec<String>, PolicyError> {
    if answers.len() < POLL_ANSWER_MIN || answers.len() > POLL_ANSWER_MAX {
        return Err(PolicyError::Invalid(format!(
            "poll_answers must contain {POLL_ANSWER_MIN} to {POLL_ANSWER_MAX} options"
        )));
    }
    let mut cleaned = Vec::with_capacity(answers.len());
    for answer in answers {
        let trimmed = answer.trim();
        let len = trimmed.chars().count();
        if len == 0 || len > POLL_ANSWER_MAX_CHARS {
            return Err(PolicyError::Invalid(format!(
                "each poll answer must be 1 to {POLL_ANSWER_MAX_CHARS} characters"
            )));
        }
        cleaned.push(trimmed.to_string());
    }
    Ok(cleaned)
}

pub fn validate_poll_duration_hours(hours: Option<u16>) -> Result<u16, PolicyError> {
    let hours = hours.unwrap_or(POLL_DURATION_DEFAULT_HOURS);
    if !(POLL_DURATION_MIN_HOURS..=POLL_DURATION_MAX_HOURS).contains(&hours) {
        return Err(PolicyError::Invalid(format!(
            "poll_duration_hours must be between {POLL_DURATION_MIN_HOURS} and {POLL_DURATION_MAX_HOURS}"
        )));
    }
    Ok(hours)
}

pub fn parse_event_timestamp(raw: &str, field: &str) -> Result<String, PolicyError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(PolicyError::Invalid(format!(
            "{field} must be an ISO-8601 / RFC3339 timestamp"
        )));
    }
    serenity::all::Timestamp::parse(trimmed)
        .map_err(|_| {
            PolicyError::Invalid(format!("{field} must be an ISO-8601 / RFC3339 timestamp"))
        })?
        .to_rfc3339()
        .ok_or_else(|| {
            PolicyError::Invalid(format!("{field} must be an ISO-8601 / RFC3339 timestamp"))
        })
}

pub fn validate_event_description(description: &str) -> Result<String, PolicyError> {
    let trimmed = description.trim();
    if trimmed.chars().count() > EVENT_DESCRIPTION_MAX_CHARS {
        return Err(PolicyError::Invalid(format!(
            "description must be at most {EVENT_DESCRIPTION_MAX_CHARS} characters"
        )));
    }
    Ok(trimmed.to_string())
}

pub fn validate_event_location(location: &str) -> Result<String, PolicyError> {
    let trimmed = location.trim();
    let len = trimmed.chars().count();
    if len == 0 || len > EVENT_LOCATION_MAX_CHARS {
        return Err(PolicyError::Invalid(format!(
            "location must be 1 to {EVENT_LOCATION_MAX_CHARS} characters"
        )));
    }
    Ok(trimmed.to_string())
}

pub fn parse_auto_archive_minutes(minutes: Option<u16>) -> Result<u16, PolicyError> {
    match minutes.unwrap_or(1440) {
        60 | 1440 | 4320 | 10080 => Ok(minutes.unwrap_or(1440)),
        _ => Err(PolicyError::Invalid(
            "auto_archive_duration_minutes must be 60, 1440, 4320, or 10080".into(),
        )),
    }
}

/// Strip control characters and cap so Serenity's percent-encoded
/// `X-Audit-Log-Reason` stays within Discord's 512-byte limit.
pub fn audit_log_reason(username: &str, invoker_id: u64) -> String {
    let cleaned_name: String = username.chars().filter(|c| !c.is_control()).collect();
    let raw = format!("Husk: requested by {cleaned_name} ({invoker_id})");
    cap_audit_reason(&raw)
}

pub fn cap_audit_reason(raw: &str) -> String {
    let stripped: String = raw.chars().filter(|c| !c.is_control()).collect();
    let mut out = String::new();
    let mut encoded = 0usize;
    for ch in stripped.chars() {
        let add = encoded_len(ch);
        if encoded + add > 512 {
            break;
        }
        encoded += add;
        out.push(ch);
    }
    out
}

fn encoded_len(ch: char) -> usize {
    let mut buf = [0u8; 4];
    let bytes = ch.encode_utf8(&mut buf).as_bytes();
    bytes
        .iter()
        .map(|b| if b.is_ascii_alphanumeric() { 1 } else { 3 })
        .sum()
}

pub fn permission_names(bits: Permissions) -> Vec<String> {
    CHANNEL_PERMISSIONS
        .iter()
        .filter(|(_, bit)| bits.contains(*bit))
        .map(|(name, _)| (*name).to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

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

    fn member(id: u64, roles: Vec<u64>) -> MemberSnapshot {
        MemberSnapshot {
            id,
            username: format!("user{id}"),
            global_name: None,
            nick: None,
            roles,
            is_bot: false,
        }
    }

    fn guild() -> GuildSnapshot {
        GuildSnapshot {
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
                    Permissions::MANAGE_CHANNELS | Permissions::MANAGE_ROLES,
                ),
                role(11, "Admin", 8, Permissions::ADMINISTRATOR),
                role(
                    12,
                    "Bot",
                    6,
                    Permissions::MANAGE_CHANNELS | Permissions::MANAGE_ROLES,
                ),
            ],
        }
    }

    fn channel(overwrites: Vec<OverwriteSnapshot>) -> ChannelSnapshot {
        ChannelSnapshot {
            id: 50,
            guild_id: 1,
            name: "general".into(),
            kind: ChannelKind::Text,
            parent_id: None,
            position: 0,
            topic: None,
            overwrites,
        }
    }

    #[test]
    fn guild_perms_differ_from_channel_overwrites() {
        let g = guild();
        let invoker = member(7, vec![10]);
        let guild_bits = guild_permissions(&g, &invoker);
        assert!(guild_bits.contains(Permissions::MANAGE_CHANNELS));
        let ch = channel(vec![OverwriteSnapshot {
            target: OverwriteTarget::Role(10),
            allow: Permissions::empty(),
            deny: Permissions::MANAGE_CHANNELS,
        }]);
        let channel_bits = channel_permissions(&g, &invoker, &ch);
        assert!(!channel_bits.contains(Permissions::MANAGE_CHANNELS));
        assert!(channel_bits.contains(Permissions::VIEW_CHANNEL));
    }

    #[test]
    fn owner_bypasses_invoker_perms_but_bot_stays_bound() {
        let g = guild();
        let owner = member(99, vec![]);
        let bot = member(2, vec![12]);
        let invoker = Actor {
            guild: &g,
            member: &owner,
        };
        let bot_actor = Actor {
            guild: &g,
            member: &bot,
        };
        assert!(authorize_guild_action(&invoker, &bot_actor, Permissions::MANAGE_CHANNELS).is_ok());

        let weak_bot = member(2, vec![]);
        let weak = Actor {
            guild: &g,
            member: &weak_bot,
        };
        let err =
            authorize_guild_action(&invoker, &weak, Permissions::MANAGE_CHANNELS).unwrap_err();
        assert!(err.into_tool_text().contains("bot"));
    }

    #[test]
    fn owner_does_not_bypass_bot_hierarchy() {
        let g = guild();
        let owner = member(99, vec![]);
        let bot = member(2, vec![12]); // position 6
        let invoker = Actor {
            guild: &g,
            member: &owner,
        };
        let bot_actor = Actor {
            guild: &g,
            member: &bot,
        };
        let admin_role = g.role(11).unwrap(); // position 8, above the bot
        let err = require_hierarchy(&invoker, &bot_actor, admin_role).unwrap_err();
        assert!(err.into_tool_text().contains("bot"));
        let mod_role = g.role(10).unwrap();
        assert!(require_hierarchy(&invoker, &bot_actor, mod_role).is_ok());
    }

    #[test]
    fn overwrite_hierarchy_rejects_administrator_role_with_bypass_hint() {
        let g = guild();
        let owner = member(99, vec![]);
        let bot = member(2, vec![12]); // position 6
        let invoker = Actor {
            guild: &g,
            member: &owner,
        };
        let bot_actor = Actor {
            guild: &g,
            member: &bot,
        };
        let admin_role = g.role(11).unwrap(); // ADMINISTRATOR, position 8
        let err = require_overwrite_role_hierarchy(&invoker, &bot_actor, admin_role)
            .unwrap_err()
            .into_tool_text();
        assert!(
            err.contains("bot's highest role is not above that role"),
            "{err}"
        );
        assert!(err.contains("ADMINISTRATOR"), "{err}");
        assert!(err.contains("bypasses channel overwrites"), "{err}");
        assert!(err.contains("VIEW_CHANNEL"), "{err}");
        assert!(err.contains("@everyone"), "{err}");
        // Role edits keep the standard hierarchy error with no overwrite hint.
        let edit_err = require_hierarchy(&invoker, &bot_actor, admin_role)
            .unwrap_err()
            .into_tool_text();
        assert!(
            edit_err.contains("bot's highest role is not above that role"),
            "{edit_err}"
        );
        assert!(
            !edit_err.contains("bypasses channel overwrites"),
            "{edit_err}"
        );
    }

    #[test]
    fn overwrite_hierarchy_rejects_non_administrator_role_without_bypass_hint() {
        let mut g = guild();
        g.roles.push(role(
            14,
            "Lead",
            8,
            Permissions::MANAGE_CHANNELS | Permissions::MANAGE_ROLES,
        ));
        let owner = member(99, vec![]);
        let bot = member(2, vec![12]); // position 6
        let invoker = Actor {
            guild: &g,
            member: &owner,
        };
        let bot_actor = Actor {
            guild: &g,
            member: &bot,
        };
        let lead_role = g.role(14).unwrap();
        let err = require_overwrite_role_hierarchy(&invoker, &bot_actor, lead_role)
            .unwrap_err()
            .into_tool_text();
        assert!(
            err.contains("bot's highest role is not above that role"),
            "{err}"
        );
        assert!(!err.contains("ADMINISTRATOR"), "{err}");
        assert!(!err.contains("bypasses channel overwrites"), "{err}");
        let admin_role = g.role(11).unwrap();
        assert!(require_overwrite_role_hierarchy(&invoker, &bot_actor, admin_role).is_err());
        let mod_role = g.role(10).unwrap();
        assert!(require_overwrite_role_hierarchy(&invoker, &bot_actor, mod_role).is_ok());
    }

    #[test]
    fn role_ord_tie_breaks_on_lower_id() {
        let high_id = role(20, "A", 3, Permissions::empty());
        let low_id = role(10, "B", 3, Permissions::empty());
        // Same position: lower id is higher in the hierarchy.
        assert_eq!(role_cmp(&low_id, &high_id), Ordering::Greater);
        assert_eq!(role_cmp(&high_id, &low_id), Ordering::Less);
        let higher_pos = role(30, "C", 4, Permissions::empty());
        assert_eq!(role_cmp(&higher_pos, &low_id), Ordering::Greater);
    }

    #[test]
    fn everyone_and_managed_roles_are_blocked() {
        let g = guild();
        let invoker_m = member(7, vec![10]);
        let bot_m = member(2, vec![12]);
        let invoker = Actor {
            guild: &g,
            member: &invoker_m,
        };
        let bot = Actor {
            guild: &g,
            member: &bot_m,
        };
        let everyone = g.everyone().unwrap();
        let err = authorize_edit_role(&invoker, &bot, everyone).unwrap_err();
        assert!(err.into_tool_text().contains("@everyone"));

        let mut managed = role(15, "Bot Role", 1, Permissions::empty());
        managed.managed = true;
        let err = authorize_edit_role(&invoker, &bot, &managed).unwrap_err();
        assert!(err.into_tool_text().contains("managed"));

        let mut tagged = role(16, "Nitro", 1, Permissions::empty());
        tagged.tags_present = true;
        let err = authorize_edit_role(&invoker, &bot, &tagged).unwrap_err();
        assert!(err.into_tool_text().contains("managed"));
    }

    #[test]
    fn delete_role_reuses_everyone_managed_and_hierarchy_guards() {
        let g = guild();
        let invoker_m = member(7, vec![10]);
        let bot_m = member(2, vec![12]);
        let invoker = Actor {
            guild: &g,
            member: &invoker_m,
        };
        let bot = Actor {
            guild: &g,
            member: &bot_m,
        };
        let everyone = g.everyone().unwrap();
        let err = authorize_delete_role(&invoker, &bot, everyone).unwrap_err();
        assert!(err.into_tool_text().contains("@everyone"));

        let mut managed = role(15, "Bot Role", 1, Permissions::empty());
        managed.managed = true;
        let err = authorize_delete_role(&invoker, &bot, &managed).unwrap_err();
        assert!(err.into_tool_text().contains("managed"));

        let admin_role = g.role(11).unwrap();
        let err = authorize_delete_role(&invoker, &bot, admin_role)
            .unwrap_err()
            .into_tool_text();
        assert!(err.contains("bot") || err.contains("your"), "{err}");

        let low = role(20, "Temp", 1, Permissions::empty());
        assert!(authorize_delete_role(&invoker, &bot, &low).is_ok());
    }

    #[test]
    fn current_thread_and_channel_deletes_are_refused() {
        assert!(refuse_current_thread(80, 80).is_err());
        assert!(refuse_current_thread(81, 80).is_ok());
        assert!(refuse_current_channel(50, 80, 50).is_err());
        assert!(refuse_current_channel(80, 80, 50).is_err());
        assert!(refuse_current_channel(40, 80, 50).is_ok());
    }

    #[test]
    fn channel_permission_allowlist_rejects_guild_only_bits() {
        assert_eq!(
            parse_channel_permission("VIEW_CHANNEL"),
            Some(Permissions::VIEW_CHANNEL)
        );
        assert_eq!(
            parse_channel_permission("MANAGE_PERMISSIONS"),
            Some(Permissions::MANAGE_ROLES)
        );
        assert!(parse_channel_permission("ADMINISTRATOR").is_none());
        assert!(parse_channel_permission("MANAGE_GUILD").is_none());
        assert!(parse_channel_permission("BAN_MEMBERS").is_none());
        assert!(parse_channel_permission("KICK_MEMBERS").is_none());
        assert!(parse_channel_permission("MANAGE_NICKNAMES").is_none());
        let err = parse_permission_list(&["1024".into()]).unwrap_err();
        assert!(err.into_tool_text().contains("bitmasks"));
    }

    #[test]
    fn invoker_cannot_grant_bits_they_lack() {
        let g = guild();
        let invoker_m = member(7, vec![10]);
        let invoker = Actor {
            guild: &g,
            member: &invoker_m,
        };
        let ch = channel(vec![]);
        let patch = OverwritePatch {
            allow: Permissions::MANAGE_MESSAGES,
            deny: Permissions::empty(),
            clear: Permissions::empty(),
        };
        let err = check_overwrite_escalation(&invoker, &ch, &patch).unwrap_err();
        assert!(err.into_tool_text().contains("do not have"));

        let owner_m = member(99, vec![]);
        let owner = Actor {
            guild: &g,
            member: &owner_m,
        };
        assert!(check_overwrite_escalation(&owner, &ch, &patch).is_ok());
    }

    #[test]
    fn bot_and_invoker_self_lockout_are_refused() {
        let g = guild();
        let invoker_m = member(7, vec![10]);
        let bot_m = member(2, vec![12]);
        let invoker = Actor {
            guild: &g,
            member: &invoker_m,
        };
        let bot = Actor {
            guild: &g,
            member: &bot_m,
        };
        let ch = channel(vec![]);
        let err = check_overwrite_lockout(
            &invoker,
            &bot,
            &ch,
            OverwriteTarget::Member(2),
            Permissions::empty(),
            Permissions::VIEW_CHANNEL,
        )
        .unwrap_err();
        assert!(err.into_tool_text().contains("bot"));

        let err = check_overwrite_lockout(
            &invoker,
            &bot,
            &ch,
            OverwriteTarget::Role(12),
            Permissions::empty(),
            Permissions::MANAGE_ROLES,
        )
        .unwrap_err();
        assert!(err.into_tool_text().contains("bot"));

        let err = check_overwrite_lockout(
            &invoker,
            &bot,
            &ch,
            OverwriteTarget::Member(7),
            Permissions::empty(),
            Permissions::VIEW_CHANNEL,
        )
        .unwrap_err();
        assert!(err.into_tool_text().contains("you"));
    }

    #[test]
    fn overwrite_merge_and_clear_to_delete() {
        let (allow, deny) = merge_overwrite(
            Permissions::VIEW_CHANNEL,
            Permissions::SEND_MESSAGES,
            &OverwritePatch {
                allow: Permissions::SEND_MESSAGES,
                deny: Permissions::empty(),
                clear: Permissions::empty(),
            },
        );
        assert!(allow.contains(Permissions::VIEW_CHANNEL | Permissions::SEND_MESSAGES));
        assert!(deny.is_empty());

        let (allow, deny) = merge_overwrite(
            Permissions::VIEW_CHANNEL,
            Permissions::SEND_MESSAGES,
            &OverwritePatch {
                allow: Permissions::empty(),
                deny: Permissions::empty(),
                clear: Permissions::VIEW_CHANNEL | Permissions::SEND_MESSAGES,
            },
        );
        assert!(overwrite_is_empty(allow, deny));
    }

    #[test]
    fn category_invariants() {
        let channels = vec![
            ChannelSnapshot {
                id: 1,
                guild_id: 1,
                name: "Cat".into(),
                kind: ChannelKind::Category,
                parent_id: None,
                position: 0,
                topic: None,
                overwrites: vec![],
            },
            ChannelSnapshot {
                id: 2,
                guild_id: 1,
                name: "general".into(),
                kind: ChannelKind::Text,
                parent_id: Some(1),
                position: 1,
                topic: None,
                overwrites: vec![],
            },
            ChannelSnapshot {
                id: 3,
                guild_id: 1,
                name: "Voice".into(),
                kind: ChannelKind::Voice,
                parent_id: None,
                position: 2,
                topic: None,
                overwrites: vec![],
            },
        ];
        assert!(require_category_parent(&channels, 1, 1).is_ok());
        assert!(require_category_parent(&channels, 1, 2).is_err());
        assert!(check_topic_allowed(ChannelKind::Voice, Some("nope")).is_err());
        assert!(check_topic_allowed(ChannelKind::Text, Some("ok")).is_ok());
        assert!(check_category_has_no_parent(ChannelKind::Category, Some(1)).is_err());
        assert!(resolve_category(&channels, "general").is_err());
        assert_eq!(resolve_category(&channels, "Cat").unwrap().id, 1);
    }

    #[test]
    fn moderation_guards_refuse_self_bot_owner_and_hierarchy() {
        let g = guild();
        let invoker_m = member(7, vec![10]);
        let bot_m = member(2, vec![12]);
        let invoker = Actor {
            guild: &g,
            member: &invoker_m,
        };
        let bot = Actor {
            guild: &g,
            member: &bot_m,
        };
        let target = member(8, vec![]);
        assert!(
            authorize_moderate_member(&invoker, &bot, &target, Permissions::KICK_MEMBERS).is_err()
        ); // invoker lacks KICK_MEMBERS in this fixture

        let mut g = guild();
        g.roles[1].permissions |= Permissions::KICK_MEMBERS;
        g.roles[3].permissions |= Permissions::KICK_MEMBERS;
        let invoker = Actor {
            guild: &g,
            member: &invoker_m,
        };
        let bot = Actor {
            guild: &g,
            member: &bot_m,
        };
        assert!(
            authorize_moderate_member(&invoker, &bot, &target, Permissions::KICK_MEMBERS).is_ok()
        );
        let err = authorize_moderate_member(&invoker, &bot, &invoker_m, Permissions::KICK_MEMBERS)
            .unwrap_err();
        assert!(err.into_tool_text().contains("yourself"));
        let err = authorize_moderate_member(&invoker, &bot, &bot_m, Permissions::KICK_MEMBERS)
            .unwrap_err();
        assert!(err.into_tool_text().contains("bot"));
        let owner = member(99, vec![]);
        let err = authorize_moderate_member(&invoker, &bot, &owner, Permissions::KICK_MEMBERS)
            .unwrap_err();
        assert!(err.into_tool_text().contains("owner"));
        let admin = member(20, vec![11]);
        let err = authorize_moderate_member(&invoker, &bot, &admin, Permissions::KICK_MEMBERS)
            .unwrap_err();
        let text = err.into_tool_text();
        assert!(
            text.contains("highest role") || text.contains("above"),
            "{text}"
        );
    }

    #[test]
    fn unique_names_resolve_and_duplicates_disambiguate() {
        let channels = vec![
            ChannelSnapshot {
                id: 1,
                guild_id: 1,
                name: "General".into(),
                kind: ChannelKind::Text,
                parent_id: None,
                position: 0,
                topic: None,
                overwrites: vec![],
            },
            ChannelSnapshot {
                id: 2,
                guild_id: 1,
                name: "general".into(),
                kind: ChannelKind::Voice,
                parent_id: None,
                position: 1,
                topic: None,
                overwrites: vec![],
            },
        ];
        let err = resolve_channel(&channels, "GENERAL").unwrap_err();
        let text = err.into_tool_text();
        assert!(text.contains("several"));
        assert!(text.contains('1') && text.contains('2'));
        assert_eq!(resolve_channel(&channels, "1").unwrap().id, 1);
        assert_eq!(resolve_channel(&channels, "<#1>").unwrap().id, 1);
        let mut named = channels.clone();
        named.push(ChannelSnapshot {
            id: 3,
            guild_id: 1,
            name: "staff".into(),
            kind: ChannelKind::Text,
            parent_id: None,
            position: 2,
            topic: None,
            overwrites: vec![],
        });
        assert_eq!(resolve_channel(&named, "#staff").unwrap().id, 3);
    }

    #[test]
    fn message_poll_and_event_validators_enforce_discord_limits() {
        assert!(validate_message_content("hello").is_ok());
        assert!(validate_message_content("").is_err());
        assert!(validate_message_content(&"x".repeat(2001)).is_err());
        assert!(validate_poll_answers(&["a".into(), "b".into()]).is_ok());
        assert!(validate_poll_answers(&["only".into()]).is_err());
        assert_eq!(validate_poll_duration_hours(None).unwrap(), 24);
        assert!(validate_poll_duration_hours(Some(0)).is_err());
        assert!(parse_event_timestamp("2026-12-25T18:00:00Z", "start_time").is_ok());
        let err = parse_event_timestamp("tomorrow", "start_time").unwrap_err();
        assert!(err.into_tool_text().contains("RFC3339"));
        assert_eq!(parse_auto_archive_minutes(None).unwrap(), 1440);
        assert!(parse_auto_archive_minutes(Some(30)).is_err());
    }

    #[test]
    fn permission_label_uses_discord_ui_names() {
        assert_eq!(
            permission_label(Permissions::MANAGE_EVENTS),
            "Manage Events"
        );
        assert_eq!(permission_label(Permissions::MANAGE_ROLES), "Manage Roles");
        assert_eq!(
            permission_label(Permissions::MANAGE_CHANNELS),
            "Manage Channels"
        );
        assert_eq!(
            permission_label(Permissions::SEND_MESSAGES),
            "Send Messages"
        );
        assert_eq!(permission_label(Permissions::SEND_POLLS), "Send Polls");
        assert_eq!(
            permission_label(Permissions::MANAGE_MESSAGES),
            "Manage Messages"
        );
        assert_eq!(
            permission_label(Permissions::CREATE_PUBLIC_THREADS),
            "Create Public Threads"
        );
        assert_eq!(
            permission_label(Permissions::CREATE_PRIVATE_THREADS),
            "Create Private Threads"
        );
        assert_eq!(
            permission_label(Permissions::CREATE_INSTANT_INVITE),
            "Create Instant Invite"
        );
        assert_eq!(
            permission_label(Permissions::MODERATE_MEMBERS),
            "Moderate Members"
        );
        assert_eq!(permission_label(Permissions::KICK_MEMBERS), "Kick Members");
        assert_eq!(permission_label(Permissions::BAN_MEMBERS), "Ban Members");
        assert_eq!(
            permission_label(Permissions::MANAGE_THREADS),
            "Manage Threads"
        );
        assert_eq!(permission_label(Permissions::VIEW_CHANNEL), "View Channel");
        assert_eq!(
            permission_label(Permissions::SEND_MESSAGES | Permissions::SEND_POLLS),
            "Send Messages and Send Polls"
        );
        assert_eq!(
            permission_label(
                Permissions::VIEW_CHANNEL
                    | Permissions::SEND_MESSAGES
                    | Permissions::READ_MESSAGE_HISTORY
            ),
            "View Channel, Send Messages, and Read Message History"
        );
    }

    #[test]
    fn channel_permission_errors_name_who_is_missing_bits() {
        let g = guild();
        let invoker_m = member(7, vec![]);
        let bot_m = member(2, vec![12]);
        let invoker = Actor {
            guild: &g,
            member: &invoker_m,
        };
        let bot = Actor {
            guild: &g,
            member: &bot_m,
        };
        let ch = channel(vec![]);
        let err = authorize_channel_action(&invoker, &bot, &ch, Permissions::MANAGE_CHANNELS)
            .unwrap_err()
            .into_tool_text();
        assert!(
            err.contains("the user is missing Manage Channels in #general"),
            "{err}"
        );
        assert!(!err.contains("the bot is missing"), "{err}");

        let invoker_m = member(7, vec![10]);
        let weak_bot = member(2, vec![]);
        let invoker = Actor {
            guild: &g,
            member: &invoker_m,
        };
        let bot = Actor {
            guild: &g,
            member: &weak_bot,
        };
        let err = authorize_channel_action(&invoker, &bot, &ch, Permissions::MANAGE_CHANNELS)
            .unwrap_err()
            .into_tool_text();
        assert!(
            err.contains("the bot is missing Manage Channels in #general"),
            "{err}"
        );

        let invoker_m = member(7, vec![]);
        let invoker = Actor {
            guild: &g,
            member: &invoker_m,
        };
        let err = authorize_channel_action(&invoker, &bot, &ch, Permissions::MANAGE_CHANNELS)
            .unwrap_err()
            .into_tool_text();
        assert!(
            err.contains("the user and the bot are missing Manage Channels in #general"),
            "{err}"
        );
    }

    #[test]
    fn guild_permission_errors_name_who_is_missing_bits() {
        let g = guild();
        let invoker_m = member(7, vec![]);
        let bot_m = member(2, vec![12]);
        let invoker = Actor {
            guild: &g,
            member: &invoker_m,
        };
        let bot = Actor {
            guild: &g,
            member: &bot_m,
        };
        let err = authorize_guild_action(&invoker, &bot, Permissions::MANAGE_ROLES)
            .unwrap_err()
            .into_tool_text();
        assert!(
            err.contains("the user is missing Manage Roles at the guild level"),
            "{err}"
        );

        let invoker_m = member(7, vec![10]);
        let weak_bot = member(2, vec![]);
        let invoker = Actor {
            guild: &g,
            member: &invoker_m,
        };
        let bot = Actor {
            guild: &g,
            member: &weak_bot,
        };
        let err = authorize_guild_action(&invoker, &bot, Permissions::MANAGE_ROLES)
            .unwrap_err()
            .into_tool_text();
        assert!(
            err.contains("the bot is missing Manage Roles at the guild level"),
            "{err}"
        );

        let invoker_m = member(7, vec![]);
        let invoker = Actor {
            guild: &g,
            member: &invoker_m,
        };
        let err = authorize_guild_action(&invoker, &bot, Permissions::MANAGE_EVENTS)
            .unwrap_err()
            .into_tool_text();
        assert!(
            err.contains("the user and the bot are missing Manage Events at the guild level"),
            "{err}"
        );
    }

    #[test]
    fn discord_event_timestamps_use_local_time_markup() {
        let start = discord_timestamp_f("2026-12-25T18:00:00Z");
        let end = discord_timestamp_f("2026-12-25T21:00:00Z");
        assert!(start.starts_with("<t:"), "{start}");
        assert!(start.ends_with(":F>"), "{start}");
        assert!(!start.contains('T'), "{start}");
        let window =
            format_event_window(Some("2026-12-25T18:00:00Z"), Some("2026-12-25T21:00:00Z"));
        assert_eq!(window, format!("{start} to {end}"));
        assert_eq!(
            format_event_window(Some("2026-12-25T18:00:00Z"), None),
            start
        );
        assert_eq!(
            format_event_window(None, Some("2026-12-25T21:00:00Z")),
            format!("ending {end}")
        );
        let unix = serenity::all::Timestamp::parse("2026-12-25T18:00:00Z")
            .unwrap()
            .unix_timestamp();
        assert_eq!(start, format!("<t:{unix}:F>"));
    }

    #[test]
    fn discord_403_maps_to_bot_missing_named_permissions() {
        let err =
            bot_missing_from_discord(Permissions::SEND_MESSAGES, Some("general")).into_tool_text();
        assert!(
            err.contains("the bot is missing Send Messages in #general"),
            "{err}"
        );
        let err = bot_missing_from_discord(Permissions::MANAGE_EVENTS, None).into_tool_text();
        assert!(
            err.contains("the bot is missing Manage Events at the guild level"),
            "{err}"
        );
    }

    #[test]
    fn audit_reason_strips_controls_and_caps_encoded_length() {
        let reason = audit_log_reason("Ada\nLovelace", 7);
        assert!(!reason.contains('\n'));
        assert!(reason.contains("AdaLovelace"));
        assert!(reason.contains("(7)"));

        let long = ":".repeat(200);
        let capped = cap_audit_reason(&long);
        let encoded: usize = capped
            .chars()
            .map(|ch| {
                let mut buf = [0u8; 4];
                ch.encode_utf8(&mut buf)
                    .bytes()
                    .map(|b| if b.is_ascii_alphanumeric() { 1 } else { 3 })
                    .sum::<usize>()
            })
            .sum();
        assert!(encoded <= 512);
        assert!(capped.len() < long.len());
    }
}

/// Property checks for Discord role hierarchy, permission bits, and guild scope.
#[cfg(test)]
mod proptest_invariants {
    use super::*;
    use proptest::prelude::*;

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

    fn member(id: u64, roles: Vec<u64>) -> MemberSnapshot {
        MemberSnapshot {
            id,
            username: format!("user{id}"),
            global_name: None,
            nick: None,
            roles,
            is_bot: false,
        }
    }

    fn bits(raw: u64) -> Permissions {
        Permissions::from_bits_truncate(raw)
    }

    struct Scene {
        guild: GuildSnapshot,
        invoker: MemberSnapshot,
        bot: MemberSnapshot,
        target_role: RoleSnapshot,
        target_member: MemberSnapshot,
    }

    struct SceneInput {
        guild_id: u64,
        owner_id: u64,
        invoker_id: u64,
        bot_id: u64,
        target_id: u64,
        invoker_pos: u16,
        bot_pos: u16,
        role_pos: u16,
        target_pos: u16,
        invoker_bits: u64,
        bot_bits: u64,
        invoker_is_owner: bool,
    }

    fn scene(input: SceneInput) -> Scene {
        let SceneInput {
            guild_id,
            owner_id,
            invoker_id,
            bot_id,
            target_id,
            invoker_pos,
            bot_pos,
            role_pos,
            target_pos,
            invoker_bits,
            bot_bits,
            invoker_is_owner,
        } = input;
        let invoker_id = if invoker_is_owner {
            owner_id
        } else {
            invoker_id
        };
        let guild = GuildSnapshot {
            id: guild_id,
            owner_id,
            roles: vec![
                role(guild_id, "@everyone", 0, Permissions::VIEW_CHANNEL),
                role(10, "Invoker", invoker_pos.max(1), bits(invoker_bits)),
                role(11, "Bot", bot_pos.max(1), bits(bot_bits)),
                role(12, "Target", role_pos.max(1), Permissions::empty()),
                role(13, "TargetMember", target_pos.max(1), Permissions::empty()),
            ],
        };
        Scene {
            target_role: guild.roles[3].clone(),
            invoker: member(invoker_id, vec![10]),
            bot: member(bot_id, vec![11]),
            target_member: member(target_id, vec![13]),
            guild,
        }
    }

    fn actors<'a>(scene: &'a Scene) -> (Actor<'a>, Actor<'a>) {
        (
            Actor {
                guild: &scene.guild,
                member: &scene.invoker,
            },
            Actor {
                guild: &scene.guild,
                member: &scene.bot,
            },
        )
    }

    fn strictly_above(top: &RoleSnapshot, role: &RoleSnapshot) -> bool {
        role_cmp(top, role) == Ordering::Greater
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 128,
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        #[test]
        fn hierarchy_and_permissions_hold_for_arbitrary_roles(
            guild_id in 1u64..10_000,
            owner_id in 90u64..120,
            invoker_id in 1u64..80,
            bot_id in 200u64..240,
            target_id in 300u64..340,
            invoker_pos in 1u16..20,
            bot_pos in 1u16..20,
            role_pos in 1u16..20,
            target_pos in 1u16..20,
            invoker_bits in any::<u64>(),
            bot_bits in any::<u64>(),
            invoker_is_owner in any::<bool>(),
        ) {
            prop_assume!(invoker_id != owner_id);
            prop_assume!(bot_id != owner_id && bot_id != invoker_id);
            prop_assume!(target_id != owner_id && target_id != invoker_id && target_id != bot_id);
            prop_assume!(!matches!(guild_id, 10..=13));

            let scene = scene(SceneInput {
                guild_id,
                owner_id,
                invoker_id,
                bot_id,
                target_id,
                invoker_pos,
                bot_pos,
                role_pos,
                target_pos,
                invoker_bits,
                bot_bits,
                invoker_is_owner,
            });
            let (invoker, bot) = actors(&scene);
            let invoker_top = highest_role(&scene.guild, &scene.invoker).expect("invoker role");
            let bot_top = highest_role(&scene.guild, &scene.bot).expect("bot role");
            let needed = Permissions::MANAGE_ROLES;

            let edit = authorize_edit_role(&invoker, &bot, &scene.target_role);
            let delete = authorize_delete_role(&invoker, &bot, &scene.target_role);
            let assign = authorize_member_role(&invoker, &bot, &scene.target_role);

            if !strictly_above(bot_top, &scene.target_role) {
                prop_assert!(edit.is_err(), "bot edited a role at or above itself");
                prop_assert!(delete.is_err());
                prop_assert!(assign.is_err());
                prop_assert!(require_hierarchy(&invoker, &bot, &scene.target_role).is_err());
            }
            if !invoker.is_owner() && !strictly_above(invoker_top, &scene.target_role) {
                prop_assert!(edit.is_err(), "non-owner edited a role at or above itself");
                prop_assert!(delete.is_err());
                prop_assert!(assign.is_err());
            }

            let user_has = invoker.is_owner() || invoker.guild_permissions().contains(needed);
            let bot_has = bot.guild_permissions().contains(needed);
            if !user_has || !bot_has {
                prop_assert!(
                    authorize_guild_action(&invoker, &bot, needed).is_err(),
                    "missing required permission was accepted"
                );
                prop_assert!(edit.is_err());
            }

            if user_has
                && bot_has
                && strictly_above(bot_top, &scene.target_role)
                && (invoker.is_owner() || strictly_above(invoker_top, &scene.target_role))
            {
                prop_assert!(edit.is_ok(), "allowed edit was rejected");
            }

            let kick = Permissions::KICK_MEMBERS;
            let user_kick = invoker.is_owner() || invoker.guild_permissions().contains(kick);
            let bot_kick = bot.guild_permissions().contains(kick);
            let moderate =
                authorize_moderate_member(&invoker, &bot, &scene.target_member, kick);
            if !user_kick || !bot_kick {
                prop_assert!(moderate.is_err());
            }
            if scene.target_member.id == scene.guild.owner_id {
                prop_assert!(moderate.is_err());
            }
            let target_top =
                highest_role(&scene.guild, &scene.target_member).expect("target role");
            if !strictly_above(bot_top, target_top) {
                prop_assert!(moderate.is_err(), "bot moderated a member at or above itself");
            }
            if !invoker.is_owner() && !strictly_above(invoker_top, target_top) {
                prop_assert!(
                    moderate.is_err(),
                    "non-owner moderated a member at or above itself"
                );
            }
        }

        #[test]
        fn channel_actions_stay_inside_the_invoker_guild(
            guild_id in 1u64..1_000,
            other_guild in 1u64..1_000,
            channel_id in 1u64..1_000,
        ) {
            prop_assume!(guild_id != other_guild);
            prop_assume!(guild_id != 10);
            let guild = GuildSnapshot {
                id: guild_id,
                owner_id: 99,
                roles: vec![
                    role(guild_id, "@everyone", 0, Permissions::VIEW_CHANNEL),
                    role(
                        10,
                        "Mod",
                        5,
                        Permissions::MANAGE_CHANNELS | Permissions::MANAGE_ROLES,
                    ),
                ],
            };
            let invoker_m = member(7, vec![10]);
            let bot_m = member(2, vec![10]);
            let invoker = Actor {
                guild: &guild,
                member: &invoker_m,
            };
            let bot = Actor {
                guild: &guild,
                member: &bot_m,
            };
            let foreign = ChannelSnapshot {
                id: channel_id,
                guild_id: other_guild,
                name: "elsewhere".into(),
                kind: ChannelKind::Text,
                parent_id: None,
                position: 0,
                topic: None,
                overwrites: vec![],
            };
            let err = authorize_channel_action(
                &invoker,
                &bot,
                &foreign,
                Permissions::MANAGE_CHANNELS,
            )
            .expect_err("foreign channel");
            prop_assert!(err.into_tool_text().contains("not in this server"));

            let local = ChannelSnapshot {
                guild_id,
                name: "here".into(),
                ..foreign
            };
            prop_assert!(authorize_channel_action(
                &invoker,
                &bot,
                &local,
                Permissions::MANAGE_CHANNELS,
            )
            .is_ok());
        }
    }
}

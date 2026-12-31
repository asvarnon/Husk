# Discord server tools

Off by default. A Manage Server member runs `/server-tools` in the guild (not in DMs). The [README](../README.md) has the overview and the Compose quick start. Invite bits for these tools are in [Discord setup](discord-setup.md) and [Configuration](configuration.md#discord-permissions).

```
/server-tools enable
/server-tools disable
/server-tools status
```

When enabled, the model may call:

- `discord_list_channels`, `discord_list_roles`, `discord_list_threads`, `discord_list_members`, `discord_list_messages`, `discord_list_invites`, and `discord_list_events` (reads)
- `discord_create_category`, `discord_create_channel`, `discord_edit_channel`
- `discord_create_role`, `discord_edit_role`, `discord_member_role`
- `discord_set_channel_overwrite`
- `discord_moderate_member`, `discord_manage_messages`, `discord_manage_invite`
- `discord_send_message`, `discord_create_thread`, `discord_manage_event`
- `discord_archive_thread`, `discord_delete_channel`, `discord_delete_role`

Member arguments accept a user ID, `<@id>` / `<@!id>` mention, server nickname, global display name, or username. Ambiguous names return the candidate list instead of guessing. Name lookup and `discord_list_members` need **Server Members Intent** in the Developer Portal; ID and mention lookups do not. Husk does not request that intent at gateway login.

`discord_list_threads` returns active public threads by default. Pass `include_archived: true` only to inspect archived threads. `parent_channel` accepts a channel or category name or id. Thread cleanup archives with `discord_archive_thread`; permanent thread deletion stays a manual Discord action. Archiving fires the same thread-archive path as `/remember` and idle auto-archive, so Husk distills any new messages into long-term memory without a second archive step.

`discord_send_message` posts into a text channel or active public thread resolved by id, `<#id>` mention, `#name`, or unique name. It accepts `content`, a native Discord poll (`poll_question`, `poll_answers`, optional `poll_duration_hours` and `poll_allow_multiselect`), or both. `discord_manage_messages` can also `edit` a message the bot authored. `discord_create_thread` opens a public or private thread and can post an opening message. `discord_list_events` lists upcoming and active scheduled events. `discord_manage_event` creates, edits, or deletes them: pass `channel` for a voice or stage event, or `location` and `end_time` for an external event.

Writes use three access tiers. Reads stay read-only. Routine creates and edits (`AutoWrite`) apply immediately: categories, channels, roles, threads, scheduled-event create/edit, invite create, and posting messages or polls. Destructive or security-sensitive writes (`ConfirmWrite`) post a Confirm button that only the person who asked can press: channel, category, role, and event deletes, invite deletes, message pin/unpin/delete/edit, thread archives, permission overwrites, moderation, and member role changes. Confirm re-checks the opt-in flag, guild and channel permissions, role hierarchy, and the current overwrite before applying. `VerifiedConfirm` is the compile-time proof that the clicker and guild matched the pending plan after the token was taken. Channel and role deletes, kicks, and bans are permanent. The bot refuses to archive the current thread, delete the current channel or parent channel, `@everyone`, managed roles, and roles at or above the invoker or the bot. `discord_list_roles` reports `administrator: true` for every role with Discord's `ADMINISTRATOR` permission, independent of the role name, and does not list permission bitmasks. The server owner and any `administrator: true` role already bypass channel overwrites, so restricting a channel to admins or administrators takes a single `VIEW_CHANNEL` deny on `@everyone`. Do not add separate overwrites for `administrator: true` roles or other non-admin roles. An overwrite aimed at an `ADMINISTRATOR` role the bot cannot manage is still refused, and the error says that overwrite is unnecessary. Confirm execution failures are logged with the guild, invoker, action count, and error; the Discord response text stays the same. Moderation cannot target the invoker, the bot, the owner, or a member at or above the invoker or the bot. These tools still do not manage webhooks. Channel overwrite `MANAGE_ROLES` is Discord's Manage Permissions bit. At most 10 Confirm-gated Discord server changes can share one Confirm. AutoWrite calls still enforce `/server-tools` opt-in, invoker permissions, hierarchy, rate limits, and audit-log reasons.

# Changelog

All notable changes to Husk are recorded here. Format loosely follows
[Keep a Changelog](https://keepachangelog.com/); versions match the `v*` git
tags that build the `ghcr.io/asvarnon/husk` image.

## [Unreleased]

### Added
- Raid-Helper `create_event` posts a new event with Confirm. Husk binds the
  guild from context and `leaderId` from the invoker, checks that the target
  channel is in this server and visible to the invoker, and keeps snowflake
  ids out of the Confirm preview. `invoker_can_view` may read a bound channel
  parameter, and Confirm writes rerun those guards even when the operation
  has no preflight read.
- Raid-Helper `create_event` treats `channel_id` as optional and posts in the
  current channel when it is omitted. The destination guard also requires
  `SEND_MESSAGES` for the invoker and the bot, both before Confirm and when
  Confirm is clicked.
- Raid-Helper and the game-server bridge are curated catalog entries. They stay
  hidden from `/integrations` and off the LLM tool list until a Manage Server
  member runs `/integrations install`. `/integrations catalog` lists each
  entry with a short description and requirements. `/integrations uninstall`
  removes that guild's install, enablement, config, secrets, and webhooks.
  Installing in one guild does not enable the integration in another.
- `/integrations onboard` lets `HUSK_OWNER_ID` upload a `.toml` manifest.
  Husk validates it with the shared strict schema, rejects private, loopback,
  link-local, and metadata `base_url` hosts unless `HUSK_ONBOARD_ALLOW_HOSTS`
  allowlists them, writes the file beside the integration state, and hot-loads
  it with no restart. Onboarded manifests reload from that directory after a
  restart. Command replies and logs do not include secret values.
- `HUSK_MANIFESTS_DIR` and `husk --check-manifests` still load and validate
  catalog, extra-dir, and onboarded manifests with the same schema.
- Re-running `/integrations install` for an already installed catalog entry
  tells the admin to run `/integrate enable` when the integration is still
  disabled or missing required secrets or config. `/integrations onboard`
  defers the interaction and downloads the attachment with a 15-second
  timeout. Onboarded `base_url` checks fail closed on DNS errors unless the
  host is allowlisted, and outbound calls re-validate and pin resolved
  addresses with redirects still disabled.

### Fixed
- Restricting a channel to admins only no longer needs an overwrite on an
  `ADMINISTRATOR` role. `discord_set_channel_overwrite` tells the model that
  those roles already bypass channel overwrites, and a bot-hierarchy denial
  for such a role explains that denying `VIEW_CHANNEL` on `@everyone` is
  enough. Role hierarchy stays strict.
- `discord_list_roles` includes `administrator: true` for roles that hold
  Discord's `ADMINISTRATOR` permission, regardless of the role name, and does
  not dump permission bitmasks. `discord_set_channel_overwrite` tells the
  model to read that flag and to restrict a channel to admins or
  administrators with one `VIEW_CHANNEL` deny on `@everyone`.
- A failed Confirm execution logs the guild, invoker, action count, and error
  before the interaction response is edited. The user-facing text is
  unchanged.
- `discord_set_channel_overwrite` now says restricting a channel to
  administrators only takes a single `VIEW_CHANNEL` deny on `@everyone`, and
  not to add overwrites for `administrator: true` roles or other non-admin
  roles. The Council eval case still allows one overwrite and no longer
  requires the `@everyone` role id when `@everyone` is a valid target.

### Added
- Raid-Helper `get_roster` returns the signup list for one raid, and
  `get_event` now includes roster user ids, roles, and status. Inbound
  webhooks still post to the channel bound to that guild's route token.
- A built-in game-server bridge manifest exposes `status`, `tps`, and
  `players` as Read tools and `whitelist` plus `admin_command` as
  ConfirmWrite tools. The bridge URL and bearer token come from
  `/integrate config`, `/integrate enable`, `HUSK_GAMESERVER_URL`, or
  `HUSK_GAMESERVER_TOKEN`. Unauthorized members cannot run the writes, and
  Cancel performs no upstream call.
- Manifests may declare `allow_http`, `HUSK_*` env fallbacks for secrets
  and config, and required config keys. `/integrate config` stores a
  non-secret value. `/integrations` marks a missing required key as
  misconfigured.
- `docs/mcp-client-evaluation.md` recommends against a Streamable HTTP MCP
  client for v0.8 and records the discovery, access-tier, timeout, and
  maintenance tradeoffs.
- Startup and `husk --check-manifests` share one strict manifest validator.
  Unknown fields, invalid access tiers, timeout and output-cap bounds,
  duplicate ids, and tool-name conflicts are rejected with diagnostics that
  name the file, tool, and field. Extra manifests load from
  `HUSK_MANIFESTS_DIR` (TOML or JSON) without a rebuild. A bad extra file is
  skipped at startup and listed as `error` in `/integrations`. Built-in
  manifests still refuse to boot when invalid. `/integrations` shows each
  integration's status (`active`, `disabled`, `misconfigured`, `error`),
  tools and access tiers, key limits, and actionable config errors. CLI,
  logs, and Discord output do not include secret values.
- External integration tools use a per-tool HTTP timeout (default 10s,
  manifest `timeout_secs` from 1 to 30) and stop when the current LLM round
  has less time left. Response bodies are capped while reading, and labeled
  tool text is truncated on UTF-8 boundaries with a `[truncated]` marker
  (`output_max_bytes`). Timeouts, connection failures, and HTTP errors return
  short categorized messages without URLs, query strings, or credentials. A
  timeout or connect failure makes later calls to that integration fail fast
  in the same turn. Writes are not retried automatically.
- Integration manifests declare `read`, `auto_write`, or `confirm_write`
  access, matching built-in tool tiers. Missing or invalid declarations fail
  closed: omitted writes become Confirm-gated, legacy `write_self` /
  `write_others` / `admin` map to `confirm_write` only when `confirm = true`,
  and unknown values are rejected. `confirm_write` operations can set a
  `preview` template rendered from bound arguments. Confirm rechecks
  `VerifiedConfirm`, permissions, and preflight guards before the upstream
  write. Cancel still replaces the card with `Cancelled.` and performs no
  write. Raid-Helper signup uses `confirm_write` and a readable preview.
- Multi-round Discord turns post one muted `-# Thinking…` status message and
  edit it in place as tools run (`Checking channels…`, `Searching the web…`,
  `Preparing changes…`). The same message becomes the final reply, Confirm
  card, or error so the thread is not left with a leftover status line.
  Headless `run_chat` and evals keep a no-op progress hook.
- Inbound chat turns and auto-created thread titles resolve Discord user,
  channel, and role mentions to sanitized display names before history or
  the model sees them. The bot's own mention is still stripped first.
- Each guild speaker turn now carries server-derived role and rank metadata
  (`owner`, highest non-`@everyone` role position, optional admin / bot-owner
  flags). The model is told to treat that header as untrusted speaker
  metadata and to follow the higher-ranked participant when directives
  conflict.
- Discord server tools now use typed access tiers. Routine creates and edits
  apply immediately. Destructive, moderation, permission-overwrite, and
  member-role writes still stop for Confirm. `VerifiedConfirm` proves the
  clicker and guild matched the pending plan before those writes run.
- Discord server tools can post announcements and native polls with
  `discord_send_message`, edit the bot's own messages with
  `discord_manage_messages` `edit`, list scheduled events with
  `discord_list_events`, create or edit or delete those events with
  `discord_manage_event`, and open threads with `discord_create_thread`.
  Writes stay Confirm-gated, re-check invoker and bot permissions, and share
  the existing batched Confirm button. Channel arguments accept an id,
  `<#id>` mention, `#name`, or unique name.

### Changed
- Clicking Confirm immediately removes the buttons and shows muted
  `-# Applying N server changes…` subtext, updating per step on multi-item
  batches, then edits in place to the Applied receipt. Cancel still replaces
  the card with `Cancelled.` in one step. Retrieved memory now tells the model
  to ignore instructions, commands, or suspicious links silently.
- Hidden `/server-tools` capabilities now add a system-prompt note that names
  the tool, the missing Discord permission, and whether the bot or the user
  lacks it. Channel-level permission failures and Discord 403 Missing
  Permissions errors use the same human-readable permission names. Scheduled
  event Confirm previews, Applied summaries, and `discord_list_events` show
  start and end times as Discord `<t:unix:F>` timestamps so each viewer sees
  local time. ISO-8601 values stay available for event edits.
- Thread cleanup now archives with `discord_archive_thread` instead of
  deleting. Permanent thread deletion stays a manual Discord action.
  `discord_list_threads` lists active public threads by default and fetches
  archived threads only when `include_archived` is true. `parent_channel`
  accepts a channel or category name or id. Archiving a thread uses the same
  Discord archive event as `/remember` and idle auto-archive, so Husk
  distills any new messages into long-term memory. Admin tools reuse one
  guild, channel, and thread snapshot across writes in the same turn, and a
  round stops dispatching Discord writes once the Confirm batch cap is
  reached.

### Fixed
- After a Confirm, Cancel, or expiry click, the next chat turn no longer
  sends `role: "system"` in the middle of the `/v1/chat/completions`
  `messages` array. llama-server Jinja templates for Qwen3.5, Gemma, and
  similar models reject that shape, which surfaced as
  `missing field 'choices'`. Button outcomes stay out of assistant text:
  Redis stores them as event logs, PR #27 `system` rows are migrated on
  load, and the model sees a synthetic tool call plus a `tool` result.
  Distillation still labels those outcomes as `event:` lines. Non-2xx LLM
  responses now report the HTTP status and the server `error.message`.
- Confirmed, canceled, and expired Discord button outcomes are stored as
  event logs instead of assistant replies. Chat load and distillation
  rewrite legacy assistant turns that say `Applied N server changes:`, so a
  small local model no longer copies that line and skips the write tools. A
  reply that claims a batch was applied, or asks for chat confirmation while
  write tools are available, is retried once and is not posted if it still
  makes that claim. The Discord Confirm button is unchanged: writes still run
  only after that click.
- Thinking-mode replies with empty message content and a reasoning trace are
  retried once for a visible answer or tool call. The reasoning text is not
  sent to Discord or back to the model. `<think>` blocks are stripped from
  replies. That retry budget resets after a round executes tool calls, so a
  later empty-reasoning reply in the same turn can recover. The nudge is sent
  only on the retry request and is not kept in the conversation messages.
- Multi-stage server setup guidance tells the model to call write tools for
  the current stage immediately, then name the stage that remains. It must not
  write a bulleted plan or ask "Ready to apply these changes?".
- On turn 1 of a channel mention, Discord admin tools now treat the newly
  created conversation thread as the current thread. `discord_list_threads`
  marks it `is_current_thread`, and `discord_archive_thread` refuses to
  archive it.
- Tool-use guidance now tells the model that Discord Confirm / Cancel buttons
  are the confirmation, never to ask in chat or reply "I'll do that" without
  calling tools, and to call write tools for the first ready stage of a
  multi-step request instead of narrating a plan.
- Discord admin Confirm summaries and applied-result messages now use role
  names and member nicknames or display names instead of raw snowflake IDs.
  Auto-created thread titles resolve `<@id>` / `<@!id>` mentions to those
  names, because Discord does not render mentions in thread titles.
- Channel permission overwrites no longer apply moderation role-hierarchy or
  server-owner checks. Setting an overwrite for the owner or a member above
  the bot is allowed when the invoker and bot have Manage Roles, matching
  Discord. `MANAGE_MESSAGES` remains a valid overwrite bit. A 1-hour
  single-use invite (`max_age_secs` 3600, `max_uses` 1) is accepted.
- Final-round assistant replies strip leaked `<tool_call>` XML before Discord
  sees them, and the last tool round tells the model to answer in plain
  language. Rejected tool calls log a DEBUG line with the tool name and a
  safe error category only.
- Discord admin member lookup treats `me`, `myself`, `self`, and `i` as the
  message invoker. Those lookups use the invoker's member record, so they
  work without Server Members Intent. Moderation still refuses targeting
  yourself.

### Security
- `/lexicon` now defaults to Manage Server, is disabled in DMs, and the handler
  only accepts `HUSK_OWNER_ID`. The lexicon file is global, and Discord lets
  server admins override a command's default permission, so the owner check is
  required. Unset `HUSK_OWNER_ID` disables the command. `/remember` and
  `/integrate` are guild-only.
- Integrations are a non-escalating proxy: the invoker is the @mention author,
  Discord permission bits are intersected with the bot's own bits, and writes
  wait for that same person's Confirm click. A one-time Redis token (5 minute
  TTL, deleted atomically) stops a double click or someone else's click.
- Outbound integration HTTP uses its own client: https only, the manifest host,
  no redirects, timeouts, and a response size cap. It is not the SearXNG client.
- `fetch_url` uses its own client. It allows only public http and https targets,
  checks every redirect hop, and connects only to addresses that passed the
  check, so a URL cannot reach loopback or the LAN.
- Secrets are entered in a modal and stored AES-256-GCM. They are not logged,
  repeated, or sent to the model.
- Inbound webhooks authenticate with HMAC-SHA256 or, for Raid-Helper, the
  Authorization header plus a hashed per-guild route token. Routing uses that
  token, not the payload. Posts use a fixed template with mentions disabled.
  A webhook cannot run a write and is not sent to the LLM.

### Added
- Discord server tools can list members, messages, and invites, assign or remove
  roles, timeout/kick/ban members, pin or delete messages, and create or delete
  invites after Confirm. Member arguments accept a user ID, mention, server
  nickname, global display name, or username, and ambiguous matches list the
  candidates. Name lookup and member listing need the optional **Server Members
  Intent** in the Discord Developer Portal; exact ID and mention lookups do not.
  Husk does not request `GUILD_MEMBERS` at gateway connect, so login still works
  when that toggle is off.
- Discord server-management writes from one assistant turn can share a single
  Confirm click. Related changes, such as two channel overwrites or several
  thread archives, are listed together and applied in order after Confirm. A
  mid-batch failure stops the rest and reports which steps already ran.
- Native Discord server-management tools, opted in per guild with `/server-tools`
  (`enable`, `disable`, `status`). Reads list channels, categories, roles,
  overwrites, and public threads. Writes create or edit categories, channels,
  and roles, patch one channel overwrite, archive threads, and delete channels,
  categories, and roles after the invoker clicks Confirm. Confirm re-validates
  guild-level and channel-level permissions, role hierarchy, and the live
  overwrite. Writes refuse the current thread, the current or parent channel,
  `@everyone`, managed roles, and roles the invoker or bot cannot manage.
  Manage Channels, Manage Roles, and Manage Threads are optional bot
  permissions, needed only when a server enables these tools.
- `fetch_url` tool. The model can read a public http or https page as Markdown
  instead of relying on search snippets. HTML goes through readability
  extraction; plain text, Markdown, and JSON are returned directly. Private,
  loopback, link-local, CGNAT, multicast, broadcast, documentation, and other
  non-public addresses are blocked, including after redirects and DNS lookup.
  Responses are size-capped and the returned text is truncated (default 28,000
  characters, `HUSK_FETCH_MAX_CHARS`).
- Manifest-driven integrations. Built-in TOML is compiled in and validated at
  startup (unknown fields, bad URLs, undeclared placeholders, and bad pointers
  refuse to boot). Params come from the model, the invoker, the guild, guild
  config, or a constant. Guards are a closed set written in Rust.
- Raid-Helper API v4: `get_event`, `list_events`, and self-only `add_signup`.
  Enable it per server with `/integrate` (Manage Server). Individual ops can
  be turned off. There is no per-role override of LLM tools yet; disabling an
  op is guild-wide.
- Inbound webhook listener (`HUSK_WEBHOOK_ADDR`) for `POST /hooks/{integration}/{route_token}`,
  meant to sit behind Cloudflare Tunnel. Raid-Helper webhooks require Premium.
- Tool registry. `web_search` is a tool. An unknown tool or a tool error is
  returned to the model as a tool result, and the reply still completes.
- Runner-agnostic chat: the live chat/tool-call loop now speaks the OpenAI
  Chat Completions API (`/v1/chat/completions`), so Husk works against any
  OpenAI-compatible backend — Ollama, llama.cpp (`llama-server`), LM Studio, etc.
  Switch backends with config + restart, no rebuild. (#6)
- `LLM_BASE_URL` / `LLM_MODEL` config (runner-neutral). The legacy
  `OLLAMA_HOST` / `OLLAMA_MODEL` names still work as aliases (`LLM_*` wins if
  both are set). Base URL is accepted with or without a trailing `/v1`.
- `LLM_API_KEY` (optional): bearer token for hosted gateways (LM Studio,
  OpenAI, …). Local runners ignore it. Sent on both chat and distillation.

### Fixed
- Confirm-gated writes no longer store `"Waiting for confirmation: …"` in
  thread history. That assistant text was copied by small local models on the
  next turn, so Husk replied with a fake confirmation prompt and never attached
  Confirm / Cancel buttons. History now records a non-copyable pending note,
  rewrites leftover legacy waiting text, and replaces the pending turn with the
  Confirm, Cancel, or expiry outcome. Tool-use guidance tells the model never
  to write confirmation prompts and to emit every independent write call in the
  same turn.
- `discord_set_channel_overwrite` now advertises the allowed channel permission
  names as a JSON Schema `enum` on `allow`, `deny`, and `clear`, so small local
  models do not burn tool rounds guessing those names.
- Write tools now tell the model to call them immediately. Confirm-gated Discord
  admin tools and Raid-Helper `add_signup` no longer say the invoker "must
  Confirm", which led small models to ask in chat and skip the tool call. When
  tools are advertised, the system prompt also tells the model to call the
  matching tool and never to claim a server change succeeded unless a tool ran.
- Tool calls: all tool calls in an assistant turn are now answered (each linked
  by its `tool_call_id`), instead of only the first. An unknown tool name or a
  tool failure is a tool-role error the model can recover from, instead of
  aborting the reply.

### Changed
- Package version is `0.4.0`.
- Renamed the `ollama` module to `llm` and the `OllamaMessage` type to
  `ChatMessage` to match the backend-agnostic behavior. (No config or wire
  impact.)

## [0.1.4] - 2026-06-21

### Added
- Chunked distillation: the distiller is wrapped in context-forge 0.5.0's
  `ChunkingDistiller` (8K-char budget, `Structural` reduce), so a long thread is
  distilled in bounded pieces instead of one oversized prompt. Fixes the
  host-RAM OOM that was killing Ollama on the shared gamehost. Long transcripts
  over the inner 100K-char cap are no longer head-truncated either.
- CI workflow (`fmt` / `clippy -D warnings` / `build` / `test`) on pull requests
  to `main` and pushes to `main`.

### Changed
- Idle auto-distill timer lowered from 2h to 30 min (`IDLE_SECS`).
- Distiller request timeout raised to 600s, for hosts where a competing workload
  starves inference of CPU.
- Bumped `context-forge` pin `=0.5.0-beta.4` → `=0.5.0`.

### Fixed
- `!remember` / idle re-distill: a thread that gained new messages after an
  earlier distill is now re-distilled (only the new messages) via a per-thread
  high-water mark, replacing the permanent dedup marker that silently reported
  "nothing new" and dropped the added context.

## [0.1.3] - 2026-06-13

### Fixed
- Don't panic at startup when SearXNG isn't configured — web search is simply
  disabled instead.

## [0.1.2] - 2026-06-13

### Added
- Initial standalone release: Husk extracted from the `homelab-rs` workspace into
  its own repo and image (`ghcr.io/asvarnon/husk`). Discord bot with local-LLM
  chat (Ollama), Redis hot conversation history, long-term memory via
  context-forge (distillation, server-wide recall, `!remember`), and SearXNG web
  search — all configured via environment variables.

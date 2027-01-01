# Integrations

Raid-Helper and the game-server bridge are curated catalog manifests compiled into the binary. They stay hidden from `/integrations status` and off the LLM tool list until a guild installs them. Extra `.toml` or `.json` manifests load from `HUSK_MANIFESTS_DIR` at startup, so a host-provided integration does not need a rebuild. The bot owner can also upload a custom `.toml` manifest with `/integrations onboard`; Husk validates it, stores it in the data directory, and hot-loads it with no restart. A guild turns an installed or host-provided integration on with `/integrate` (Manage Server, not available in DMs). The [README](../README.md) has the overview and the Compose quick start.

Catalog manifests are Raid-Helper and the game-server bridge. Raid-Helper covers `list_events`, `get_event`, `get_roster`, signing yourself up, and creating an event. The game-server bridge covers `status`, `tps`, and `players` as reads, plus `whitelist` and `admin_command` as Confirm writes. The model only sees arguments it is allowed to choose. Your Discord user id is filled in by Husk, and a signup, event create, or game-server write waits for a Confirm button that only you can press. Permission checks use Discord's own bits for you and for the bot, in the parent channel when the conversation is a thread. There is no per-role override of model-triggered tools yet; `/integrate op` turns an operation off for the whole server.

```
/integrations catalog
/integrations install id:raidhelper
/integrations status
/integrations status integration:raidhelper
/integrations uninstall id:raidhelper
/integrations onboard manifest:<file.toml>
/integrate list
/integrate enable integration:raidhelper
/integrate op integration:raidhelper op:add_signup enabled:false
/integrate webhook integration:raidhelper event:event.create channel:#raids
/integrate config integration:gameserver key:base_url value:https://bridge.example
/integrate disable integration:raidhelper
```

`/integrations` is Manage Server and guild-only. `/integrations catalog` lists each curated entry with a short description, requirements (secret names and required config keys), and whether this server has installed it. `/integrations install` makes that catalog entry visible to this guild with no restart. `/integrations uninstall` removes the install plus that guild's enablement, config, secrets, and webhooks. Installing in one guild does not enable the integration or its tools in another. `/integrations status` lists each integration available to this guild as `active`, `disabled`, `misconfigured`, or `error`, then the tools, access tiers, timeout and output caps, and any configuration errors. Secret values are never shown. A missing API key on an enabled integration is `misconfigured`. A manifest that failed validation is `error` and names the file, tool, and field.

`/integrations onboard` is restricted to the Discord user id in `HUSK_OWNER_ID`. Unset `HUSK_OWNER_ID` refuses the command for everyone. The attachment must be a `.toml` file. Husk defers the interaction, downloads the attachment with a 15-second timeout, runs the shared strict validator, writes `{id}.toml` beside `HUSK_STATE_PATH` in `husk-onboarded/`, and loads it into the live registry immediately. A restart reloads that directory. An onboarded `base_url` may not point at a private, loopback, link-local, or metadata address unless the host is listed in `HUSK_ONBOARD_ALLOW_HOSTS` (comma-separated hosts, IPs, or CIDRs) for a local homelab bridge. DNS lookup failures are rejected unless the host is allowlisted. The same check runs again for `/integrate config` `base_url` overrides and at request time, and the outbound client pins the vetted addresses with redirects disabled. If `/integrations install` is re-run before the integration is enabled and configured, Husk replies with `/integrate enable` as the next step.

## Manifest files and validation

Startup and `husk --check-manifests` use the same validator. It rejects malformed TOML or JSON, unknown fields, invalid `access` values, `timeout_secs` outside `1`–`30`, `output_max_bytes` outside `1`–`1048576`, duplicate integration ids, tool names that collide with each other or with built-in tools (`web_search`, `fetch_url`, and `discord_*`), and the other invariants already required of a manifest (HTTPS `base_url` unless `allow_http` is set, declared secrets, path placeholders, response pointers, and so on).

```bash
husk --check-manifests
husk --check-manifests ./manifests
```

The check does not connect to Discord, Redis, or an LLM. With no path it validates the catalog manifests, `HUSK_MANIFESTS_DIR` when set, and any manifests already onboarded beside `HUSK_STATE_PATH`. A path argument validates that file or directory as well. Exit status is `0` when every checked file is valid and nonzero otherwise. Diagnostics name the file, integration, tool, and field. Parse errors omit source snippets so a misplaced secret is not printed.

Startup behavior:

- A bad catalog manifest refuses to boot. The compiled-in set must stay valid.
- A bad file in `HUSK_MANIFESTS_DIR` is skipped. Husk still starts, logs the diagnostic, and `/integrations status` shows that file as `error`.
- A directory file whose `id` matches a catalog entry replaces that catalog manifest when the file is valid. An invalid replacement is skipped and the compiled-in manifest stays loaded. The replacement stays a catalog entry, so a guild still installs it before use.
- If `HUSK_MANIFESTS_DIR` is set and the path is missing, startup fails.
- A bad onboarded file is skipped the same way as a bad extra-dir file.

`enable` opens a modal for the API key (`/apikey` in the Raid-Helper server) and, if you use webhooks, the Premium webhook key (`/webhooks show`). The game-server bridge asks for its bearer token the same way. The reply names the fields that were stored and does not repeat the values. Set `HUSK_SECRETS_KEY` first (`openssl rand -base64 32`). The variable is documented in [Configuration](configuration.md).

Non-secret settings use `/integrate config`. A manifest may also declare a `HUSK_*` environment fallback for a secret or config key. Guild storage wins when both are set. `/integrations` reports a missing required key as `misconfigured` and never prints the value.

## Raid-Helper

From Discord, ask for upcoming raids or a roster. `raidhelper__list_events` lists posted events for this guild. `raidhelper__get_event` and `raidhelper__get_roster` return the raid and its signups (name, Discord user id, class, spec, role, status). Only events whose `serverId` matches this guild are returned, and the invoker must be able to view the event channel.

`raidhelper__create_event` posts a new Raid-Helper event with `POST /servers/{guild_id}/channels/{channel_id}/event`. Husk fills `guild_id` from this Discord server and `leaderId` from the person who asked. The model chooses `title`, `date`, and `time`, and may add `channel_id`, `description`, or `templateId`. Omit `channel_id` to post in the current channel, including when the user says here. A public thread uses its parent channel. If the model passes a `channel_id`, Husk still requires `^[0-9]{5,25}$`. The live v4 docs require only `leaderId`; Husk also requires title, date, and time so the Confirm card can stay readable without snowflake ids. `duration` is documented under `advancedSettings`, which this manifest does not send. The target channel must be in this server, and both you and the bot must be able to view it and send messages there. That check runs before Confirm and again when Confirm is clicked. The Confirm preview names the title, date, and time. It does not show channel, guild, or leader ids.

Inbound Premium webhooks stay on the hashed route token. `/integrate webhook` binds one event name to one guild channel. A delivery for guild A cannot post in guild B, even if the JSON body is copied. The notice is a fixed template and never reaches the model.

## Game-server bridge

Husk does not speak RCON or a vendor query protocol. It calls an operator-run HTTP JSON sidecar (or a plugin that implements the same contract):

| Method | Path | Access | Result |
| --- | --- | --- | --- |
| `GET` | `/status` | `read` | `online`, `motd`, `version` |
| `GET` | `/tps` | `read` | `tps`, `mspt` |
| `GET` | `/players` | `read` | `online`, `max`, `players[].name` |
| `POST` | `/whitelist` | `confirm_write` | body `player`, `action` (`add` or `remove`) |
| `POST` | `/command` | `confirm_write` | body `command` |

Auth is `Authorization: Bearer` with the token from `/integrate enable` or `HUSK_GAMESERVER_TOKEN`. Set the bridge URL with `/integrate config integration:gameserver key:base_url value:...` or `HUSK_GAMESERVER_URL`. HTTPS is preferred. The gameserver manifest sets `allow_http = true` so a trusted LAN sidecar may use HTTP. Other manifests stay HTTPS-only.

Reads need View Channel. Whitelist and admin commands need Manage Server, wait for Confirm, and do nothing if the card is cancelled. A member without Manage Server cannot run those writes.

The compiled-in `base_url` is the placeholder `https://gameserver.invalid`. Enable stays `misconfigured` until the real URL is set. Do not commit the token or a private bridge URL.

## Access tiers

Each manifest operation declares one of the same three tiers used by built-in tools:

- `access = "read"` — fetch data. The call runs immediately and returns labeled untrusted JSON to the model.
- `access = "auto_write"` — a routine write. The call runs immediately after the same permission, enablement, and guard checks as other integration tools.
- `access = "confirm_write"` — a write that posts a Confirm / Cancel card. Only the person who asked can press Confirm. Cancel replaces the card with `Cancelled.` and performs no upstream write.

The model cannot pass `access` or `confirm` as tool arguments, and it cannot downgrade a declared tier. Dispatch uses the manifest value.

### Fail-closed defaults and migration

Missing or invalid `access` never becomes an unconfirmed write:

- An unknown `access` value is rejected at startup.
- An omitted `access` on `GET` is treated as `read`.
- An omitted `access` on `POST`, `PUT`, `PATCH`, or `DELETE` is treated as `confirm_write`.
- Legacy `write_self`, `write_others`, and `admin` map to `confirm_write` when `confirm = true`. A legacy write with `confirm = false` is rejected.
- `confirm = true` on `read` or `auto_write` is rejected.
- Omitted `requires` uses `VIEW_CHANNEL` for reads, `VIEW_CHANNEL` and `SEND_MESSAGES` for `auto_write`, and `MANAGE_GUILD` for `confirm_write`.

Raid-Helper `add_signup` and `create_event` are `confirm_write`. Existing guild enablement is unchanged.

### Confirm previews

A `confirm_write` operation may set `preview`, a human-readable template. `{param}` is filled from the bound arguments after validation. Inserted values are mention-sanitized, backticks are neutralized, and missing optional params are omitted. When `preview` is absent, Husk builds a short fallback from the integration name, the operation name, and model arguments that are not internal ids.

Clicking Confirm removes the buttons and shows muted `-# Applying 1 server change…` subtext, matching Discord server-tool Confirm clicks. Before the upstream write, Husk rebuilds `VerifiedConfirm` from the clicker and guild, rechecks Discord permissions, and reruns guards. A guard may read a preflight response pointer or a bound parameter such as `channel_id`. A failed recheck does not apply the write. A successful Confirm edits the card to an `Applied:` receipt derived from the preview.

## Timeouts, size caps, and errors

Each integration HTTP call uses a per-tool timeout so a slow or offline API cannot consume the LLM round budget (`LLM_TIMEOUT_SECS`, default 120 seconds).

- Manifest `timeout_secs` defaults to `10`. An operation may override it. Values must be between `1` and `30`.
- The request also stops when the current round's remaining time is shorter than the tool timeout. Confirm clicks have no round budget and use the tool timeout alone.
- `response_max_bytes` (default `65536`, max `1048576`) caps the body while it is read. An oversized body is rejected; Husk does not buffer an unbounded upstream response.
- `output_max_bytes` (default `32768`, max `1048576`) caps the labeled text passed to the model. Oversized text is cut on a UTF-8 character boundary and ends with `[truncated]`. An operation may override either cap.

Timeouts, connection failures, and HTTP errors return short categorized tool text such as `error: timeout: …`, `error: connect: …`, or `error: http: upstream returned HTTP 503`. The text does not include the request URL, query string, auth headers, or API keys.

If a call times out or cannot connect, later calls to that same integration in the same turn fail immediately with `error: unavailable: …` instead of waiting through the timeout again. Write requests are never retried automatically.

## Webhooks and Cloudflare Tunnel

Set `HUSK_WEBHOOK_ADDR` (for example `0.0.0.0:8787` in Docker, `127.0.0.1:8787` on a host). Do not publish that port on the public internet. Point a Cloudflare Tunnel hostname at it:

```yaml
ingress:
  - hostname: hooks.example.com
    service: http://husk:8787
  - service: http_status:404
```

`/integrate webhook` prints a path once, `/hooks/raidhelper/<token>`. Give Raid-Helper the public URL `https://hooks.example.com/hooks/raidhelper/<token>` via `/webhooks set`. Husk stores only a hash of the token. Raid-Helper sends its webhook key in the `Authorization` header. The notice is a fixed template; mentions are disabled; the payload is not sent to the model and cannot sign anyone up. Webhooks require Raid-Helper Premium.

Details the official docs do not settle (rate limits, whether `/webhooks set` is one URL or one per event, retries) are marked in `manifests/raidhelper.toml`.

Whether Husk should also speak Streamable HTTP MCP is evaluated in [MCP client evaluation](mcp-client-evaluation.md). The recommendation is to keep HTTP manifests as the only outbound path for now.

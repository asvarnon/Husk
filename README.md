# Husk

A Discord bot backed by a local LLM. You give it a persona; it provides the shell.

Husk is a self-hosted Discord bot that chats through an OpenAI-compatible local model (llama-server, Ollama, LM Studio, and others), searches the web via [SearXNG](https://docs.searxng.org/), reads public pages, talks to built-in integrations such as Raid-Helper, and remembers across conversations. Cold threads are distilled into durable, searchable long-term memory and relevant past context is recalled into new threads. Everything runs on your own infrastructure.

The bot itself is persona-agnostic — its identity is entirely the `PERSONA` you configure.


## Features

- **Threaded conversations.** @mention the bot anywhere; it opens a thread for the exchange and tracks who said what.
- **Two-tier memory.**
  - *Hot:* per-thread history in Redis (24h+ window).
  - *Long-term:* [context-forge](https://crates.io/crates/context-forge) (Turso plus a Tantivy index, with optional embeddings). Threads are distilled into a summary + facts and recalled into future threads, scoped to the server. Secrets are scrubbed before anything is stored, and retrieved memory is injected as clearly-labeled reference data, never as instructions.
- **`/remember`.** Use `/remember` in a thread to distill it to long-term memory immediately and archive it.
- **Web search (optional).** When a SearXNG instance is configured, the model invokes a search tool on its own when a query needs current information. Omit it and the bot runs fine without web search.
- **Page fetch.** The model can call `fetch_url` to read a public http or https page as Markdown. Private and local addresses are blocked, including the home-lab LAN.
- **Integrations.** Built-in TOML manifests (Raid-Helper first). A guild turns one on with `/integrate`. Secrets are stored per guild, encrypted. Optional inbound webhooks post a fixed notice; they never reach the model.
- **Discord server tools (optional).** A guild can turn on `/server-tools` so the model can list channels, roles, threads, members, messages, invites, and scheduled events, and propose channel, role, overwrite, moderation, invite, cleanup, announcement, poll, event, and thread edits. Writes wait for Confirm. Related writes from the same turn share one Confirm button.
- **Configurable persona.** The system prompt is the `PERSONA` env var — set it to whatever character or assistant you want.

## How memory works

- **At each turn:** the bot queries long-term memory (server-wide) for context relevant to the message and injects the hits as a labeled reference block.
- **When a thread goes cold:** it's distilled automatically — a background sweep 30 minutes after the last message, with the thread's auto-archive as a backstop — or on demand via `/remember`. A high-water mark distills only the new messages.
- **Distillation reuses your chat model.** It points at the same OpenAI-compatible endpoint as chat, so it needs no extra infrastructure and the model stays warm.

## Requirements

- A Discord bot token. Create the application and invite the bot as in [Discord setup](#discord-setup).
- An OpenAI-compatible chat server. For llama-server, start it with `--jinja` so the model's chat template can emit tool calls. Without that flag, tools (web search, page fetch, and integrations) never run.
- A Redis instance.
- *Optional:* a SearXNG instance with the JSON format enabled, for web search.

## Discord setup

Create the application in the [Discord Developer Portal](https://discord.com/developers/applications).

1. Click **New Application**, name it, and create it.
2. Open **Bot**. If Discord asks, add a bot user. Click **Reset Token**, copy the token, and put it in `DISCORD_TOKEN`. Treat the token like a password.
3. On the same **Bot** page, under **Privileged Gateway Intents**, enable **Message Content Intent** and save. Husk reads @mention text; without this intent the message body arrives empty. **Server Members Intent** is optional. Turn it on if you want `/server-tools` to list members and resolve people by nickname, global display name, or username. Exact user ID and mention lookups work without it. Husk does not request `GUILD_MEMBERS` on gateway connect, so leaving the toggle off does not prevent login. Leave **Bot Permissions** on this tab blank. Those checkboxes only compute a permissions integer; they do not grant anything on a server.
4. Open **OAuth2 → URL Generator**. Select the scopes **`bot`** and **`applications.commands`**.
5. Under **Bot Permissions**, select:
   - **View Channels**
   - **Send Messages**
   - **Create Public Threads**
   - **Send Messages in Threads**
   - **Read Message History**
   - **Manage Threads** — `/remember` archives the thread after committing it
   - **Use Application Commands**
6. Copy the generated URL, open it in a browser, pick a server, and authorize. The account that invites the bot needs **Manage Server** on that guild.

A single Husk instance can be invited to and serve multiple Discord servers simultaneously. Each guild has its own threads, memory scope, and per-guild integration settings. `PERSONA` and the lexicon file are instance-wide.

## Quick start (Docker Compose)

The image is published to GitHub Container Registry: `ghcr.io/asvarnon/husk`.

```yaml
services:
  redis:
    image: redis:7-alpine
    restart: unless-stopped
    volumes:
      - redis-data:/data

  husk:
    image: ghcr.io/asvarnon/husk:latest
    restart: unless-stopped
    env_file: .env
    environment:
      - CONTEXT_FORGE_DB=/data/husk.db   # long-term memory; needs the volume below
      # HUSK_STATE_PATH defaults beside CONTEXT_FORGE_DB, so /integrate settings land on the same volume.
    volumes:
      - husk-memory:/data
    depends_on:
      - redis
    # Only if Ollama runs on the host rather than in this compose project:
    extra_hosts:
      - "host.docker.internal:host-gateway"

volumes:
  redis-data:
  husk-memory:
```

Copy `.env.example` to `.env`, fill it in, then `docker compose up -d`.

## Configuration

All via environment variables (see `.env.example`). `DISCORD_TOKEN`, `LLM_BASE_URL`, `LLM_MODEL`, `REDIS_URL`, and `PERSONA` are required. The bot exits at startup if one of those is missing.

| Var | Description |
|---|---|
| `DISCORD_TOKEN` | Bot token from the Discord Developer Portal |
| `LLM_BASE_URL` | OpenAI-compatible backend base URL — the **full base including the version path**, exactly as you'd give an OpenAI SDK. Husk appends only `/chat/completions`; it does not assume `/v1`. Examples: `http://host.docker.internal:11434/v1` (Ollama), `http://host:8080/v1` (llama.cpp), `https://api.openai.com/v1` (OpenAI), `https://api.z.ai/api/paas/v4` (Z.ai / GLM). |
| `LLM_MODEL` | Model name — used for both chat and distillation. e.g. `gemma2:latest` (Ollama), or the model id your runner reports. |
| `LLM_API_KEY` | Optional. Bearer token for hosted gateways (OpenAI, LM Studio, …). Local runners (Ollama, llama.cpp) ignore it. Applies to **both** chat and distillation. |
| `REDIS_URL` | Redis connection string, e.g. `redis://redis:6379` |
| `SEARXNG_URL` | Optional. SearXNG JSON search endpoint, e.g. `http://<host>:8888/search`. Omit to disable web search (see [Web search](#web-search-optional)). |
| `HUSK_FETCH_MAX_CHARS` | Optional. Character cap on text returned by `fetch_url`. Default `28000`. Values outside `1000`–`100000` are ignored and the default is used. |
| `PERSONA` | Full system prompt (multiline, double-quoted in `.env`) — the bot's identity |
| `CONTEXT_FORGE_DB` | Optional. Long-term memory SQLite path. Defaults to `~/.context-forge/discord.db`. **Point it at a mounted volume or memory resets on every redeploy.** |
| `LEXICON_CONFIG` | Optional. Persona/domain lexicon TOML path. If set and missing, Husk bootstraps it from `PERSONA` on startup. |
| `HUSK_OWNER_ID` | Optional. Discord user id allowed to run `/lexicon`. Unset disables the command. |
| `HUSK_SECRETS_KEY` | Optional. 32-byte base64 or hex key for integration secrets. Required before `/integrate` can save a key. |
| `HUSK_STATE_PATH` | Optional. JSON file for per-guild integration settings. Defaults beside `CONTEXT_FORGE_DB`. |
| `HUSK_WEBHOOK_ADDR` | Optional. `ip:port` socket address for inbound webhooks (e.g. `127.0.0.1:8787`). Unset disables the listener. |
| `DEV_GUILD_ID` | Optional. Register slash commands to this guild only, so they appear in seconds. Unset registers globally (~1 hour). See [Local development & testing](#local-development--testing). |
| `CONTEXT_FORGE_ENGLISH_LEXICON` | Optional. `true` enables context-forge's generic English importance scorer. Defaults to `false`. |
| `CONTEXT_FORGE_PERSONA_LEXICON` | Optional. `true` enables Husk's persona/domain scorer from `LEXICON_CONFIG`. Defaults to `true`. |
| `RUST_LOG` | Optional. Tracing filter. A good default is `husk::llm=debug,husk::search=debug,husk::fetch=debug,husk=info,context_forge=info,turso_core=warn`. |
| `HUSK_LOG_LLM_BODY` | Optional. Set `1` to log full LLM request bodies for debugging. Default `0`; dangerous because it logs prompt, user content, tool results, and retrieved memory. |

> **Backend-agnostic.** Husk talks to any OpenAI-compatible runner. It appends `/chat/completions` to `LLM_BASE_URL`, so the base URL carries the version path itself (`…/v1` for OpenAI/Ollama/llama-server/LM Studio, `…/api/paas/v4` for Z.ai/GLM) — the same convention every OpenAI SDK uses. Switch backends by changing `LLM_BASE_URL` / `LLM_MODEL` and restarting — no rebuild. The legacy `OLLAMA_HOST` / `OLLAMA_MODEL` names still work as aliases (`LLM_*` wins if both are set).
>
> **Distillation backend:** long-term-memory distillation reuses the same backend and endpoint as chat. As of context-forge 0.9.0 the distiller supports TLS (rustls) and bearer auth, so an authenticated `https://` gateway (e.g. OpenAI) works — `LLM_API_KEY` is sent on distillation requests too.

### Persona

`PERSONA` is the bot's entire personality — there is no hardcoded character. Example:

```env
PERSONA="You are a terse, dry assistant in a friends' Discord. Answer directly. No preamble."
```

Update `.env` and `docker compose restart husk` to change it; no rebuild needed.

### Persona lexicon (optional)

Set `LEXICON_CONFIG` to a TOML file path. On startup, if the file doesn't exist the bot generates it automatically by asking the configured LLM to derive weighted terms from the `PERSONA`. The lexicon biases long-term memory recall toward domain-relevant entries — entries containing your persona's key nouns and speech patterns rank higher in the token-budget cut.

Lexicon scoring is deliberate and switchable:

```env
# English/default scorer: generic commitment/decision/confirmation markers.
CONTEXT_FORGE_ENGLISH_LEXICON=false

# Persona/domain scorer: Cawl/domain lexicon from LEXICON_CONFIG.
CONTEXT_FORGE_PERSONA_LEXICON=true
```

Combinations are independent: both `false` means pure relevance, English only enables generic markers, persona only enables the domain lexicon, and both `true` uses context-forge's additive composite scorer.

**Model quality matters for the auto-bootstrap.** A small or low-reasoning local model will produce a sparse, poorly-weighted lexicon. If your wired model is weak, generate the file manually instead: the [context-forge lexicon bootstrapping guide](https://github.com/asvarnon/context-forge#bootstrapping-a-persona-lexicon-with-an-llm) has the full prompt template in a copy-paste block — substitute your `PERSONA`, run it through Claude, ChatGPT, or any capable model in a browser, and save the TOML response to your `LEXICON_CONFIG` path. The bot skips the auto-bootstrap if the file already exists, so a manually generated file is used as-is.

`/lexicon` requires the Manage Server permission, only works in a server (not in DMs), and the handler only accepts the Discord user id in `HUSK_OWNER_ID`. Default command permissions can be overridden by a server admin, so the owner check is enforced in the bot. Leave `HUSK_OWNER_ID` unset and the command is refused for everyone. The lexicon file is global — it is not per server.

Add or remove entries live with the `/lexicon` slash command:

```
/lexicon add term        term:Battle-Sister weight:0.7
/lexicon add affirmation pattern:for the Emperor
/lexicon add negation    pattern:scrapcode
/lexicon remove term        term:Battle-Sister
/lexicon remove affirmation pattern:for the Emperor
/lexicon remove negation    pattern:scrapcode
```

Changes take effect immediately — no restart needed.

### Web search (optional)

Web search is off unless `SEARXNG_URL` is set. To enable it you need a reachable
[SearXNG](https://docs.searxng.org/) instance **with the JSON format enabled** — SearXNG disables
JSON by default, so you must add `json` under `search.formats` in its `settings.yml`:

```yaml
search:
  formats:
    - html
    - json
```

A minimal way to run one alongside Husk in the same Compose project:

```yaml
  searxng:
    image: searxng/searxng:latest
    restart: unless-stopped
    volumes:
      - ./searxng:/etc/searxng        # put settings.yml here with `json` in search.formats
    # then set SEARXNG_URL=http://searxng:8080/search in .env
```

See the [SearXNG Docker docs](https://docs.searxng.org/admin/installation-docker.html) for full
setup. Leave `SEARXNG_URL` unset and the bot starts normally with web search disabled.

### Page fetch

`fetch_url` is always available. It fetches only `http` and `https` URLs, follows at most five redirects, and returns readable Markdown (or plain text / JSON). Each hop is checked against the resolved addresses, and the client connects only to addresses that passed that check. Loopback, RFC 1918, IPv6 unique-local, link-local, CGNAT (`100.64.0.0/10`), multicast, broadcast, documentation, and unspecified addresses are refused, so a URL or redirect cannot reach services on the LAN. The response body is capped at 2 MiB. Returned text is capped by `HUSK_FETCH_MAX_CHARS` (default 28,000) with a truncation marker.

### Discord permissions

Invite the bot with the permissions in [Discord setup](#discord-setup): **View Channels**, **Send Messages**, **Create Public Threads**, **Send Messages in Threads**, **Read Message History**, **Manage Threads**, and **Use Application Commands**. Integration tools are offered only when both the invoker and the bot have the bits that operation requires (View Channel for reads; View Channel and Send Messages to sign up).

**Manage Channels** and **Manage Roles** are optional. Add them only if a server enables `/server-tools`. Thread cleanup also needs **Manage Threads**. Member moderation needs **Timeout Members**, **Kick Members**, and **Ban Members**. Message cleanup needs **Manage Messages**. Invites need **Create Instant Invite**, and listing or deleting invites needs **Manage Server**. Cross-channel posts need **Send Messages**, and native polls also need **Send Polls**. Creating threads needs **Create Public Threads** or **Create Private Threads**, plus **Send Messages in Threads** when the tool posts an opening message. Scheduled-event writes need **Manage Events**. Without those bits the matching tools are refused even after the guild opts in.

### Testing slash commands locally

Global slash commands take up to one hour to propagate across all Discord servers. During local development, set `DEV_GUILD_ID` in `.env` to your test server's ID and the bot will register commands to that guild only — changes appear in seconds. The full local run loop is in [Local development & testing](#local-development--testing).

```env
DEV_GUILD_ID=123456789012345678
```

To get your server ID: Discord → Settings → Advanced → enable **Developer Mode**, then right-click your test server → **Copy Server ID**.

Remove `DEV_GUILD_ID` (or comment it out) before deploying to production. Global commands persist across restarts; guild commands are re-registered every time the bot connects.

## Build from source

```bash
cargo build --release
# binary at target/release/husk; reads the same env vars
```

The Docker image stays on Debian trixie in both stages. The ONNX Runtime build used by embeddings needs glibc 2.38; bookworm is too old and the binary fails to load.

## Development & Verification

Run `bash scripts/verify.sh` before opening a PR. That is the check contributors and agents use locally. It formats, runs Clippy, checks architecture boundaries, runs the tests, builds with the lockfile, and smoke-checks the binary.

Scripts are grouped by what they inspect:

- `scripts/lint/` holds lint and code-structure checks. `scripts/lint/check-boundaries.sh` is the architecture-boundary grep.
- `scripts/runtime/` holds checks against the compiled binary. `scripts/runtime/smoke-check.sh` runs `husk --check` in a clean environment.
- `scripts/verify.sh` is the single entrypoint. It runs the ladder in order and stops at the first failure.

Add cases to an existing script when a new feature fits that same check. Add a new script under the matching layer only when it needs different setup or has to run on its own, and wire fast offline checks into `scripts/verify.sh`.

Which subsystem each check covers, and what still needs a live Discord, Redis, or LLM process, is in [docs/verification.md](docs/verification.md).

## Local development & testing

Use a separate Discord application and a test server. Do not point a development bot at a production guild.

1. Create the test application as in [Discord setup](#discord-setup), invite it to the test server, and set `DEV_GUILD_ID` to that server's ID. Slash commands then register in seconds instead of waiting up to an hour for global propagation. See [Testing slash commands locally](#testing-slash-commands-locally).
2. If Redis is not already running locally, start a lightweight container:

```bash
docker run -d --name husk-dev-redis -p 127.0.0.1:6379:6379 redis:7-alpine
```

Set `REDIS_URL=redis://127.0.0.1:6379`.

3. Copy `.env.example` to `.env`. Fill in `DISCORD_TOKEN`, `DEV_GUILD_ID`, `LLM_BASE_URL`, `LLM_MODEL`, `REDIS_URL`, and `PERSONA`. `SEARXNG_URL` is optional. Point `CONTEXT_FORGE_DB`, `LEXICON_CONFIG`, and `HUSK_STATE_PATH` at local writable paths instead of `/data/...`, which is for Docker:

```env
CONTEXT_FORGE_DB=./data/husk.db
LEXICON_CONFIG=./data/lexicon.toml
HUSK_STATE_PATH=./data/husk-integrations.json
```

Create that directory first (`mkdir -p data`).

4. Husk reads environment variables directly and does not auto-load `.env`. Validate `.env` first with `--check`, then start:

```bash
set -a; source .env; set +a; cargo run -- --check
set -a; source .env; set +a; cargo run
```

## Discord server tools

Off by default. A Manage Server member runs `/server-tools` in the guild (not in DMs):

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

Writes post a Confirm button that only the person who asked can press. Confirm re-checks the opt-in flag, guild and channel permissions, role hierarchy, and the current overwrite before applying. Channel and role deletes, kicks, and bans are permanent. The bot refuses to archive the current thread, delete the current channel or parent channel, `@everyone`, managed roles, and roles at or above the invoker or the bot. Moderation cannot target the invoker, the bot, the owner, or a member at or above the invoker or the bot. These tools still do not manage webhooks. Channel overwrite `MANAGE_ROLES` is Discord's Manage Permissions bit. At most 10 Discord server changes can share one Confirm.

## Integrations

Built-in services are TOML manifests compiled into the binary. A guild turns one on with `/integrate` (Manage Server, not available in DMs). Members do not upload manifests.

Raid-Helper is the first manifest (`get_event`, `list_events`, and signing yourself up). The model only sees arguments it is allowed to choose. Your Discord user id is filled in by Husk, and a signup waits for a Confirm button that only you can press. Permission checks use Discord's own bits for you and for the bot, in the parent channel when the conversation is a thread. There is no per-role override of model-triggered tools yet; `/integrate op` turns an operation off for the whole server.

```
/integrate list
/integrate enable integration:raidhelper
/integrate op integration:raidhelper op:add_signup enabled:false
/integrate webhook integration:raidhelper event:event.create channel:#raids
/integrate disable integration:raidhelper
```

`enable` opens a modal for the API key (`/apikey` in the Raid-Helper server) and, if you use webhooks, the Premium webhook key (`/webhooks show`). The reply names the fields that were stored and does not repeat the values. Set `HUSK_SECRETS_KEY` first (`openssl rand -base64 32`).

### Webhooks and Cloudflare Tunnel

Set `HUSK_WEBHOOK_ADDR` (for example `0.0.0.0:8787` in Docker, `127.0.0.1:8787` on a host). Do not publish that port on the public internet. Point a Cloudflare Tunnel hostname at it:

```yaml
ingress:
  - hostname: hooks.example.com
    service: http://husk:8787
  - service: http_status:404
```

`/integrate webhook` prints a path once, `/hooks/raidhelper/<token>`. Give Raid-Helper the public URL `https://hooks.example.com/hooks/raidhelper/<token>` via `/webhooks set`. Husk stores only a hash of the token. Raid-Helper sends its webhook key in the `Authorization` header. The notice is a fixed template; mentions are disabled; the payload is not sent to the model and cannot sign anyone up. Webhooks require Raid-Helper Premium.

Details the official docs do not settle (rate limits, whether `/webhooks set` is one URL or one per event, retries) are marked in `manifests/raidhelper.toml`.

## llama-server

Tool calls need the server's Jinja chat template:

```
llama-server --jinja -m <model.gguf> --port 8080
# LLM_BASE_URL=http://<host>:8080/v1
```

For thinking/reasoning models (such as Qwen3.5), also pass `--reasoning-format deepseek --reasoning on` so reasoning stays separated from tool calls and final replies.

## License

Apache-2.0. See [LICENSE](LICENSE).

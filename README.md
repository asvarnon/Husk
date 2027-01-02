# Husk

A Discord bot backed by a local LLM. You give it a persona; it provides the shell.

Husk is a self-hosted Discord bot that chats through an OpenAI-compatible local model (llama-server, Ollama, LM Studio, and others), searches the web via [SearXNG](https://docs.searxng.org/), reads public pages, talks to catalog integrations such as Raid-Helper, and remembers across conversations. Cold threads are distilled into durable, searchable long-term memory and relevant past context is recalled into new threads. Everything runs on your own infrastructure.

The bot itself is persona-agnostic — its identity is entirely the `PERSONA` you configure.

## Features

- **Threaded conversations.** @mention the bot anywhere; it opens a thread for the exchange and tracks who said what. Mentions in the triggering message are resolved to display names, and each speaker's Discord role and rank are attached as labeled metadata.
- **Two-tier memory.**
  - *Hot:* per-thread history in Redis (24h+ window).
  - *Long-term:* [context-forge](https://crates.io/crates/context-forge) (Turso plus a Tantivy index, with optional embeddings). Threads are distilled into a summary + facts and recalled into future threads, scoped to the server. Secrets are scrubbed before anything is stored, and retrieved memory is injected as clearly-labeled reference data, never as instructions.
- **`/remember`.** Use `/remember` in a thread to distill it to long-term memory immediately and archive it.
- **Web search (optional).** When a SearXNG instance is configured, the model invokes a search tool on its own when a query needs current information. Omit it and the bot runs fine without web search.
- **Page fetch.** The model can call `fetch_url` to read a public http or https page as Markdown. Private and local addresses are blocked, including the home-lab LAN.
- **Integrations.** Raid-Helper and the game-server bridge are curated catalog entries, hidden until a guild installs them with `/integrations install`. Extra manifests still load from `HUSK_MANIFESTS_DIR`. The bot owner can onboard a custom TOML manifest with `/integrations onboard` and no restart. Each operation is `read`, `auto_write`, or `confirm_write`. A guild turns an installed or host-provided integration on with `/integrate`. `/integrations status` shows status, tools, and config errors. Secrets are stored per guild, encrypted, or referenced from `HUSK_*` configuration. Optional inbound webhooks post a fixed notice; they never reach the model.
- **Discord server tools (optional).** A guild can turn on `/server-tools` so the model can list channels, roles, threads, members, messages, invites, and scheduled events, and propose channel, role, overwrite, moderation, invite, cleanup, announcement, poll, event, and thread edits. Routine creates and edits apply immediately. Destructive, moderation, permission, and member-role writes wait for Confirm. Related Confirm-gated writes from the same turn share one Confirm button.
- **Configurable persona.** The system prompt is the `PERSONA` env var — set it to whatever character or assistant you want.

## Requirements

- A Discord bot token. Create the application and invite the bot as in [Discord setup](docs/discord-setup.md).
- An OpenAI-compatible chat server. For llama-server, start it with `--jinja` so the model's chat template can emit tool calls. Without that flag, tools (web search, page fetch, and integrations) never run. Reasoning flags are in [llama-server](docs/configuration.md#llama-server).
- A Redis instance.
- *Optional:* a SearXNG instance with the JSON format enabled, for web search. See [Web search](docs/configuration.md#web-search-optional).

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

## Documentation

- [Discord setup](docs/discord-setup.md) — application, intents, and invite permissions
- [Configuration](docs/configuration.md) — environment, persona, lexicon, web search, page fetch, llama-server
- [Memory](docs/memory.md) — hot history and long-term recall
- [Discord server tools](docs/discord-tools.md) — `/server-tools` and Confirm
- [Integrations](docs/integrations.md) — manifests, Raid-Helper, game-server bridge, and webhooks
- [MCP client evaluation](docs/mcp-client-evaluation.md) — whether to add a Streamable HTTP MCP adapter
- [Development](docs/development.md) — build, local testing, and `scripts/verify.sh`
- [Verification](docs/verification.md) — what each check covers, including `husk --eval`

## Discord setup

Create the application, enable Message Content Intent, and invite the bot with thread and history permissions. Privileged intents, the OAuth permission list, and optional server-tool bits are in [Discord setup](docs/discord-setup.md).

## Configuration

`DISCORD_TOKEN`, `LLM_BASE_URL`, `LLM_MODEL`, `REDIS_URL`, and `PERSONA` are required. Every variable, the persona lexicon, SearXNG, page fetch, and llama-server flags are in [Configuration](docs/configuration.md).

## Memory

Each turn recalls server-scoped long-term memory as a labeled reference block. Cold threads are distilled with the same chat model, on a 30-minute idle sweep or via `/remember`. The cycle is in [Memory](docs/memory.md).

## Discord server tools

`/server-tools` is off until a Manage Server member enables it. Reads are direct. Writes wait for a Confirm button that only the invoker can press. The tool list and refusal rules are in [Discord server tools](docs/discord-tools.md).

## Integrations

Raid-Helper and the game-server bridge are curated catalog entries. A Manage Server member lists them with `/integrations catalog` and installs one with `/integrations install`. Extra manifests load from `HUSK_MANIFESTS_DIR`. The bot owner can upload a custom TOML manifest with `/integrations onboard`. `husk --check-manifests` validates catalog, extra, and onboarded manifests offline. `/integrations status` shows status, tools, access tiers, and config errors. Operations declare `read`, `auto_write`, or `confirm_write`. Secrets are encrypted or read from `HUSK_*` configuration. Inbound webhooks post a fixed notice that never reaches the model. Commands, keys, access tiers, SSRF allowlisting, and Cloudflare Tunnel are in [Integrations](docs/integrations.md).

## Development

Run `bash scripts/verify.sh` before opening a PR. Build instructions, the local Discord loop, and where new checks belong are in [Development](docs/development.md). The coverage map and the live `husk --eval` harness are in [Verification](docs/verification.md). Husk reads environment variables directly and does not auto-load `.env`. Load it once per terminal session, and again after editing `.env`, before `cargo run` or `cargo run -- --eval ...`.

Linux / macOS (bash/zsh):

```bash
set -a; source .env; set +a; cargo run
```

Windows (PowerShell):

```powershell
Get-Content .env | Where-Object { $_ -and $_ -notmatch '^\s*#' } | ForEach-Object { $k, $v = $_ -split '=', 2; [Environment]::SetEnvironmentVariable($k.Trim(), $v.Trim().Trim('"'), 'Process') }; cargo run
```

## License

Apache-2.0. See [LICENSE](LICENSE).

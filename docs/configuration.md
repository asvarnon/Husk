# Configuration

All via environment variables (see `.env.example`). `DISCORD_TOKEN`, `LLM_BASE_URL`, `LLM_MODEL`, `REDIS_URL`, and `PERSONA` are required. The bot exits at startup if one of those is missing. The [README](../README.md) has the overview and the Compose quick start.

| Var | Description |
|---|---|
| `DISCORD_TOKEN` | Bot token from the Discord Developer Portal |
| `LLM_BASE_URL` | OpenAI-compatible backend base URL — the **full base including the version path**, exactly as you'd give an OpenAI SDK. Husk appends only `/chat/completions`; it does not assume `/v1`. Examples: `http://host.docker.internal:11434/v1` (Ollama), `http://host:8080/v1` (llama.cpp), `https://api.openai.com/v1` (OpenAI), `https://api.z.ai/api/paas/v4` (Z.ai / GLM). |
| `LLM_MODEL` | Model name — used for both chat and distillation. e.g. `gemma2:latest` (Ollama), or the model id your runner reports. |
| `LLM_API_KEY` | Optional. Bearer token for hosted gateways (OpenAI, LM Studio, …). Local runners (Ollama, llama.cpp) ignore it. Applies to **both** chat and distillation. |
| `LLM_MAX_TOKENS` | Optional. Max completion tokens per chat round. Default `4096`. `0` omits the cap. Values outside `256`–`65536` are ignored and the default is used. |
| `LLM_PRESENCE_PENALTY` | Optional. OpenAI `presence_penalty`, finite and in `-2.0`–`2.0`. Unset omits the field. Invalid values are ignored. A small value (`0.2`–`0.4`) helps small local thinking models avoid runaway `<think>` loops. |
| `LLM_TIMEOUT_SECS` | Optional. Per-round chat HTTP timeout in seconds. Default `120`. Valid range `10`–`600`; other values are ignored and the default is used. |
| `REDIS_URL` | Redis connection string, e.g. `redis://redis:6379` |
| `SEARXNG_URL` | Optional. SearXNG JSON search endpoint, e.g. `http://<host>:8888/search`. Omit to disable web search (see [Web search](#web-search-optional)). |
| `HUSK_FETCH_MAX_CHARS` | Optional. Character cap on text returned by `fetch_url`. Default `28000`. Values outside `1000`–`100000` are ignored and the default is used. |
| `PERSONA` | Full system prompt (multiline, double-quoted in `.env`) — the bot's identity |
| `CONTEXT_FORGE_DB` | Optional. Long-term memory SQLite path. Defaults to `~/.context-forge/discord.db`. **Point it at a mounted volume or memory resets on every redeploy.** |
| `LEXICON_CONFIG` | Optional. Persona/domain lexicon TOML path. If set and missing, Husk bootstraps it from `PERSONA` on startup. |
| `HUSK_OWNER_ID` | Optional. Discord user id allowed to run `/lexicon` and `/integrations onboard`. Unset disables those commands. |
| `HUSK_SECRETS_KEY` | Optional. 32-byte base64 or hex key for integration secrets. Required before `/integrate` can save a key. |
| `HUSK_STATE_PATH` | Optional. JSON file for per-guild integration settings. Defaults beside `CONTEXT_FORGE_DB`. Onboarded manifests are stored in `husk-onboarded/` next to this file. |
| `HUSK_MANIFESTS_DIR` | Optional. Directory of extra `.toml` or `.json` integration manifests. Loaded at startup with the same validator as `husk --check-manifests`. A bad extra file is skipped; a missing directory fails startup. |
| `HUSK_ONBOARD_ALLOW_HOSTS` | Optional. Comma-separated hosts, IPs, or CIDRs that `/integrations onboard` may use for a private, loopback, link-local, or metadata `base_url`. Unset rejects those addresses. |
| `HUSK_GAMESERVER_URL` | Optional. Game-server bridge base URL. Used when the guild has not set `base_url` with `/integrate config`. HTTPS is preferred; the gameserver manifest allows HTTP for a trusted LAN sidecar. |
| `HUSK_GAMESERVER_TOKEN` | Optional. Bearer token for the game-server bridge. Used when the guild has not stored `api_key`. Never logged. A stored guild secret wins over this variable. |
| `HUSK_WEBHOOK_ADDR` | Optional. `ip:port` socket address for inbound webhooks (e.g. `127.0.0.1:8787`). Unset disables the listener. |
| `DEV_GUILD_ID` | Optional. Register slash commands to this guild only, so they appear in seconds. Unset registers globally (~1 hour). See [Local development & testing](development.md#local-development--testing). |
| `CONTEXT_FORGE_ENGLISH_LEXICON` | Optional. `true` enables context-forge's generic English importance scorer. Defaults to `false`. |
| `CONTEXT_FORGE_PERSONA_LEXICON` | Optional. `true` enables Husk's persona/domain scorer from `LEXICON_CONFIG`. Defaults to `true`. |
| `RUST_LOG` | Optional. Tracing filter. A good default is `husk::llm=debug,husk::search=debug,husk::fetch=debug,husk=info,context_forge=info,turso_core=warn`. |
| `HUSK_LOG_LLM_BODY` | Optional. Set `1` to log full LLM request bodies for debugging. Default `0`; dangerous because it logs prompt, user content, tool results, and retrieved memory. |

> **Backend-agnostic.** Husk talks to any OpenAI-compatible runner. It appends `/chat/completions` to `LLM_BASE_URL`, so the base URL carries the version path itself (`…/v1` for OpenAI/Ollama/llama-server/LM Studio, `…/api/paas/v4` for Z.ai/GLM) — the same convention every OpenAI SDK uses. Switch backends by changing `LLM_BASE_URL` / `LLM_MODEL` and restarting — no rebuild. The legacy `OLLAMA_HOST` / `OLLAMA_MODEL` names still work as aliases (`LLM_*` wins if both are set).
>
> **Distillation backend:** long-term-memory distillation reuses the same backend and endpoint as chat. As of context-forge 0.9.0 the distiller supports TLS (rustls) and bearer auth, so an authenticated `https://` gateway (e.g. OpenAI) works — `LLM_API_KEY` is sent on distillation requests too.

## Persona

`PERSONA` is the bot's entire personality — there is no hardcoded character. Example:

```env
PERSONA="You are a terse, dry assistant in a friends' Discord. Answer directly. No preamble."
```

Update `.env` and `docker compose restart husk` to change it; no rebuild needed.

## Persona lexicon (optional)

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

## Web search (optional)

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

## Page fetch

`fetch_url` is always available. It fetches only `http` and `https` URLs, follows at most five redirects, and returns readable Markdown (or plain text / JSON). Each hop is checked against the resolved addresses, and the client connects only to addresses that passed that check. Loopback, RFC 1918, IPv6 unique-local, link-local, CGNAT (`100.64.0.0/10`), multicast, broadcast, documentation, and unspecified addresses are refused, so a URL or redirect cannot reach services on the LAN. The response body is capped at 2 MiB. Returned text is capped by `HUSK_FETCH_MAX_CHARS` (default 28,000) with a truncation marker.

## Discord permissions

Invite the bot with the permissions in [Discord setup](discord-setup.md): **View Channels**, **Send Messages**, **Create Public Threads**, **Send Messages in Threads**, **Read Message History**, **Manage Threads**, and **Use Application Commands**. Integration tools are offered only when both the invoker and the bot have the bits that operation requires (View Channel for reads; View Channel and Send Messages to sign up).

**Manage Channels** and **Manage Roles** are optional. Add them only if a server enables `/server-tools`. Thread cleanup also needs **Manage Threads**. Member moderation needs **Timeout Members**, **Kick Members**, and **Ban Members**. Message cleanup needs **Manage Messages**. Invites need **Create Instant Invite**, and listing or deleting invites needs **Manage Server**. Cross-channel posts need **Send Messages**, and native polls also need **Send Polls**. Creating threads needs **Create Public Threads** or **Create Private Threads**, plus **Send Messages in Threads** when the tool posts an opening message. Scheduled-event writes need **Manage Events**. Without those bits the matching tools are refused even after the guild opts in.

## Testing slash commands locally

Global slash commands take up to one hour to propagate across all Discord servers. During local development, set `DEV_GUILD_ID` in `.env` to your test server's ID and the bot will register commands to that guild only — changes appear in seconds. The full local run loop is in [Local development & testing](development.md#local-development--testing).

```env
DEV_GUILD_ID=123456789012345678
```

To get your server ID: Discord → Settings → Advanced → enable **Developer Mode**, then right-click your test server → **Copy Server ID**.

Remove `DEV_GUILD_ID` (or comment it out) before deploying to production. Global commands persist across restarts; guild commands are re-registered every time the bot connects.

## llama-server

Tool calls need the server's Jinja chat template:

```
llama-server --jinja -m <model.gguf> --port 8080
# LLM_BASE_URL=http://<host>:8080/v1
```

For thinking/reasoning models (such as Qwen3.5), also pass `--reasoning-format deepseek --reasoning on` so reasoning stays separated from tool calls and final replies. Small local thinking models can loop inside `<think>` without a token cap; keep `LLM_MAX_TOKENS` at the default `4096` (or set `LLM_PRESENCE_PENALTY` around `0.2`–`0.4`). Hosted models can raise `LLM_MAX_TOKENS` or set it to `0`. `LLM_TIMEOUT_SECS` drops a stalled round instead of hanging the turn.

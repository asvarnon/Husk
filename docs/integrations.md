# Integrations

Built-in services are TOML manifests compiled into the binary. A guild turns one on with `/integrate` (Manage Server, not available in DMs). Members do not upload manifests. The [README](../README.md) has the overview and the Compose quick start.

Raid-Helper is the first manifest (`get_event`, `list_events`, and signing yourself up). The model only sees arguments it is allowed to choose. Your Discord user id is filled in by Husk, and a signup waits for a Confirm button that only you can press. Permission checks use Discord's own bits for you and for the bot, in the parent channel when the conversation is a thread. There is no per-role override of model-triggered tools yet; `/integrate op` turns an operation off for the whole server.

```
/integrate list
/integrate enable integration:raidhelper
/integrate op integration:raidhelper op:add_signup enabled:false
/integrate webhook integration:raidhelper event:event.create channel:#raids
/integrate disable integration:raidhelper
```

`enable` opens a modal for the API key (`/apikey` in the Raid-Helper server) and, if you use webhooks, the Premium webhook key (`/webhooks show`). The reply names the fields that were stored and does not repeat the values. Set `HUSK_SECRETS_KEY` first (`openssl rand -base64 32`). The variable is documented in [Configuration](configuration.md).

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

Raid-Helper `add_signup` is `confirm_write`. Existing guild enablement is unchanged.

### Confirm previews

A `confirm_write` operation may set `preview`, a human-readable template. `{param}` is filled from the bound arguments after validation. Inserted values are mention-sanitized, backticks are neutralized, and missing optional params are omitted. When `preview` is absent, Husk builds a short fallback from the integration name, the operation name, and model arguments that are not internal ids.

Clicking Confirm removes the buttons and shows muted `-# Applying 1 server change…` subtext, matching Discord server-tool Confirm clicks. Before the upstream write, Husk rebuilds `VerifiedConfirm` from the clicker and guild, rechecks Discord permissions, and reruns preflight guards. A failed recheck does not apply the write. A successful Confirm edits the card to an `Applied:` receipt derived from the preview.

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

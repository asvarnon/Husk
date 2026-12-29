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

# Verification

`scripts/verify.sh` runs the local ladder in order: `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`, `scripts/lint/check-boundaries.sh`, `cargo test --locked`, `cargo build --locked`, and `scripts/runtime/smoke-check.sh`.

`husk --check` calls `StartupConfig::from_env()`, `integrations::load_builtin()`, and `integrations::Executor::new()`, logs success with `tracing::info!`, and returns before Context Forge, Redis, or Discord. Unknown arguments fail with `usage: husk [--check]`.

| Subsystem | Automated check | Live infrastructure |
| --- | --- | --- |
| Startup config | `StartupConfig` unit tests cover a valid config, a bad `REDIS_URL`, a bad `LLM_BASE_URL`, a bad `HUSK_WEBHOOK_ADDR`, and a bad `HUSK_OWNER_ID`. `scripts/runtime/smoke-check.sh` runs the binary in a clean environment for a valid `--check`, a missing `DISCORD_TOKEN`, a bad `REDIS_URL`, a bad `HUSK_OWNER_ID`, a bad `HUSK_SECRETS_KEY`, and an unknown flag. | A full process still needs Discord to accept the token, an LLM at `LLM_BASE_URL`, and Redis at `REDIS_URL`. |
| Manifests | `--check` loads the built-in manifests. Parse tests live in `src/integrations/validate.rs`. | A guild enables an integration and the executor calls the upstream API. |
| Integrations executor | `--check` builds the production client (timeouts, no redirects, HTTPS-only). Behavior tests live in `src/integrations/executor.rs`. | An outbound call to a real integration host. |
| Webhook server | Handler tests live in `src/integrations/webhook.rs`. When `HUSK_WEBHOOK_ADDR` is set, `--check` requires it to parse as an `ip:port` socket address. | A normal run binds the listener and needs a signed inbound POST. |
| discord_admin policy and tools | Policy and tool tests. `scripts/lint/check-boundaries.sh` rejects Serenity HTTP and `Context` / `Http` imports in `policy`, `actions`, `tools`, `cache`, and `members`. | A confirmed action against a real guild runs through `gateway.rs`. |
| Redis, Context Forge, Discord gateway | `--check` returns before these start. | A normal process needs a reachable `REDIS_URL`, a writable context-forge database path, and a Discord gateway session. |

CI runs the boundary script, `cargo fmt`, Clippy, a Linux build followed by `scripts/runtime/smoke-check.sh`, tests on Linux and Windows, and `cargo audit`. Rust jobs use `dtolnay/rust-toolchain@master` and install the `channel` from `rust-toolchain.toml`, including `rustfmt` or `clippy` on the jobs that need them.

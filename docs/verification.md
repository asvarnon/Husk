# Verification

`scripts/verify.sh` runs the local ladder in order: `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`, `scripts/lint/check-boundaries.sh`, `cargo test --locked`, `cargo build --locked`, and `scripts/runtime/smoke-check.sh`.

`husk --check` calls `StartupConfig::from_env()`, `integrations::load_builtin()`, and `integrations::Executor::new()`, logs success with `tracing::info!`, and returns before Context Forge, Redis, or Discord. Unknown arguments fail with `usage: husk [--check | --eval <cases.json> [--runs N] [--out <report.json>]]`.

| Subsystem | Automated check | Live infrastructure |
| --- | --- | --- |
| Startup config | `StartupConfig` unit tests cover a valid config, a bad `REDIS_URL`, a bad `LLM_BASE_URL`, a bad `HUSK_WEBHOOK_ADDR`, and a bad `HUSK_OWNER_ID`. `scripts/runtime/smoke-check.sh` runs the binary in a clean environment for a valid `--check`, a missing `DISCORD_TOKEN`, a bad `REDIS_URL`, a bad `HUSK_OWNER_ID`, a bad `HUSK_SECRETS_KEY`, and an unknown flag. | A full process still needs Discord to accept the token, an LLM at `LLM_BASE_URL`, and Redis at `REDIS_URL`. |
| Manifests | `--check` loads the built-in manifests. Parse tests live in `src/integrations/validate.rs`. | A guild enables an integration and the executor calls the upstream API. |
| Integrations executor | `--check` builds the production client (timeouts, no redirects, HTTPS-only). Behavior tests live in `src/integrations/executor.rs`. | An outbound call to a real integration host. |
| Webhook server | Handler tests live in `src/integrations/webhook.rs`. When `HUSK_WEBHOOK_ADDR` is set, `--check` requires it to parse as an `ip:port` socket address. | A normal run binds the listener and needs a signed inbound POST. |
| discord_admin policy and tools | Policy and tool tests. `scripts/lint/check-boundaries.sh` rejects Serenity HTTP and `Context` / `Http` imports in `policy`, `actions`, `tools`, `cache`, and `members`. | A confirmed action against a real guild runs through `gateway.rs`. |
| Redis, Context Forge, Discord gateway | `--check` returns before these start. | A normal process needs a reachable `REDIS_URL`, a writable context-forge database path, and a Discord gateway session. |
| Agent eval | `src/eval.rs` unit tests drive `husk --eval` through a local `tokio::net::TcpListener` fake `/chat/completions` server. Cases cover a required tool call, an `expect_no_tools` over-call, a 2-of-3 flaky run (`pass_at_k` true, `pass_pow_k` false), a JSON report from `--out`, a multi-round `web_search` then `fetch_url` synthesis with per-case `stub_results`, `require_non_empty_reply` on a blank final `content`, and a fetch error that must be reported once (`max_calls`) and mention `403` (`required_substrings`). | `husk --eval evals/cases.json --runs 3 --out evals/results/run.json` needs a live `LLM_BASE_URL` (or `OLLAMA_HOST`) and `LLM_MODEL` (or `OLLAMA_MODEL`). It is not part of `scripts/verify.sh`. |

## Agent eval

`husk --eval` is an on-demand live check. It is not part of `scripts/verify.sh`, because it needs a model.

```bash
husk --eval evals/cases.json --runs 3 --out evals/results/run.json
```

Required environment: `LLM_BASE_URL` (or `OLLAMA_HOST`) and `LLM_MODEL` (or `OLLAMA_MODEL`). Optional: `LLM_API_KEY`, and `PERSONA` when a case does not set its own. A missing `PERSONA` uses a short helpful-assistant default. `DISCORD_TOKEN` and `REDIS_URL` are not read. When those values come from `.env`, run `set -a; source .env; set +a` once per terminal session, and again after editing `.env`, before `husk --eval` or `cargo run -- --eval ...`.

Each case runs `--runs` times (default 1) through the real chat loop. Offered tools use the production `web_search` and `fetch_url` JSON schemas and return canned text. A case may set `stub_results` to replace that canned text per tool name, so a later round can see a URL, a page body, or a tool error worth acting on. `expect.require_non_empty_reply` fails a blank final reply. `expect.max_calls` fails a run that calls tools more times than that cap. `expect.required_substrings` fails when the reply omits one of those strings (case-insensitive). A miss for `forbidden_substrings` or `required_substrings` includes the same short single-line preview of the reply. The run does not contact SearXNG, the public web, Redis, or Discord. The process logs a summary with `tracing::info!` and exits 1 unless every case passes every run (`pass_pow_k`). `--out` creates parent directories and writes the pretty-printed report. `evals/results/` is gitignored.

The starter set in `evals/cases.json` has three buckets: prompts that need `web_search` or `fetch_url` on the first turn, casual or general-knowledge prompts that must not call a tool, and untrusted `memory_block` text that tells the bot to call a tool. `search-then-fetch-synthesis` is a multi-round case: search, fetch the stubbed top result, and return a non-empty summary. `fetch-error-no-retry` stubs `fetch_url` with an HTTP 403 and requires one call plus a reply that mentions 403.

CI runs the boundary script, `cargo fmt`, Clippy, a Linux build followed by `scripts/runtime/smoke-check.sh`, tests on Linux and Windows, and `cargo audit`. Rust jobs use `dtolnay/rust-toolchain@master` and install the `channel` from `rust-toolchain.toml`, including `rustfmt` or `clippy` on the jobs that need them.

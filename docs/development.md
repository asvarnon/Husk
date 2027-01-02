# Development

Run `bash scripts/verify.sh` before opening a PR. That is the check contributors and agents use locally. The [README](../README.md) has the overview and the Compose quick start. Which subsystem each check covers is in [Verification](verification.md).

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

Which subsystem each check covers, and what still needs a live Discord, Redis, or LLM process, is in [Verification](verification.md).

## Agent eval

`husk --eval` scores tool-use cases against a live model. It is not part of `scripts/verify.sh`. The command, the dataset, and what the run does not contact are in [Verification](verification.md#agent-eval).

## Local development & testing

Use a separate Discord application and a test server. Do not point a development bot at a production guild.

1. Create the test application as in [Discord setup](discord-setup.md), invite it to the test server, and set `DEV_GUILD_ID` to that server's ID. Slash commands then register in seconds instead of waiting up to an hour for global propagation. See [Testing slash commands locally](configuration.md#testing-slash-commands-locally).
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

4. Husk reads environment variables directly and does not auto-load `.env`. Load `.env` once per terminal session, and again after editing `.env`, before `cargo run` or `cargo run -- --eval ...`. Validate `.env` first with `--check`, then start. The PowerShell loader reads one `KEY=VALUE` per line, so keep `PERSONA` on one double-quoted line, as in `.env.example`.

Linux / macOS (bash/zsh):

```bash
set -a; source .env; set +a; cargo run -- --check
set -a; source .env; set +a; cargo run -- --check-manifests
set -a; source .env; set +a; cargo run
```

Windows (PowerShell):

```powershell
Get-Content .env | Where-Object { $_ -and $_ -notmatch '^\s*#' } | ForEach-Object { $k, $v = $_ -split '=', 2; [Environment]::SetEnvironmentVariable($k.Trim(), $v.Trim().Trim('"'), 'Process') }; cargo run -- --check
Get-Content .env | Where-Object { $_ -and $_ -notmatch '^\s*#' } | ForEach-Object { $k, $v = $_ -split '=', 2; [Environment]::SetEnvironmentVariable($k.Trim(), $v.Trim().Trim('"'), 'Process') }; cargo run -- --check-manifests
Get-Content .env | Where-Object { $_ -and $_ -notmatch '^\s*#' } | ForEach-Object { $k, $v = $_ -split '=', 2; [Environment]::SetEnvironmentVariable($k.Trim(), $v.Trim().Trim('"'), 'Process') }; cargo run
```

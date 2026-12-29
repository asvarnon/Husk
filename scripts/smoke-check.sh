#!/usr/bin/env bash
# Binary smoke checks for `husk --check`. Clean environment, then fail fast.
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

bin="${HUSK_BIN:-target/debug/husk}"
if [[ ! -x "$bin" ]]; then
  printf 'fail: binary not executable: %s\n' "$bin" >&2
  exit 1
fi

pass() {
  printf 'pass: %s\n' "$1"
}

fail() {
  printf 'fail: %s\n' "$1" >&2
  exit 1
}

# `want` is 0 for success and 1 for any non-zero exit. Remaining args are
# NAME=value pairs, then the binary and its arguments.
expect() {
  local want="$1"
  local name="$2"
  shift 2
  local status
  set +e
  env -i PATH="$PATH" "$@"
  status=$?
  set -e
  if [[ "$want" == "0" && "$status" -eq 0 ]]; then
    pass "$name"
    return 0
  fi
  if [[ "$want" == "1" && "$status" -ne 0 ]]; then
    pass "$name"
    return 0
  fi
  if [[ "$want" == "0" ]]; then
    fail "$name (expected exit 0, got $status)"
  fi
  fail "$name (expected non-zero exit, got $status)"
}

common=(
  DISCORD_TOKEN=smoke-token
  LLM_BASE_URL=http://127.0.0.1:9/v1
  LLM_MODEL=smoke-model
  REDIS_URL=redis://127.0.0.1:6379
  PERSONA=smoke-persona
)

expect 0 "valid env --check" "${common[@]}" "$bin" --check

expect 1 "missing DISCORD_TOKEN" \
  LLM_BASE_URL=http://127.0.0.1:9/v1 \
  LLM_MODEL=smoke-model \
  REDIS_URL=redis://127.0.0.1:6379 \
  PERSONA=smoke-persona \
  "$bin" --check

expect 1 "invalid REDIS_URL" \
  DISCORD_TOKEN=smoke-token \
  LLM_BASE_URL=http://127.0.0.1:9/v1 \
  LLM_MODEL=smoke-model \
  REDIS_URL=not-a-url \
  PERSONA=smoke-persona \
  "$bin" --check

expect 1 "invalid HUSK_OWNER_ID" \
  "${common[@]}" \
  HUSK_OWNER_ID=notanumber \
  "$bin" --check

expect 1 "invalid HUSK_SECRETS_KEY" \
  "${common[@]}" \
  HUSK_SECRETS_KEY=bad \
  "$bin" --check

expect 1 "unknown flag --bogus" "$bin" --bogus

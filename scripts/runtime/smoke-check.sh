#!/usr/bin/env bash
# Binary smoke checks for `husk --check`. Clean environment, then fail fast.
# Negative cases must exit 1 and mention the field they rejected. A panic
# (101) or a missing binary (127) is a failure even though both are non-zero.
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$repo_root"

bin="${HUSK_BIN:-target/debug/husk}"
if [[ ! -x "$bin" ]]; then
  printf 'fail: binary not executable: %s\n' "$bin" >&2
  exit 1
fi

pass() {
  printf 'pass: %s\n' "$1"
}

show_output() {
  local log="$1"
  printf '----- captured output -----\n' >&2
  if [[ -s "$log" ]]; then
    cat "$log" >&2
  else
    printf '(no output)\n' >&2
  fi
  printf '----- end output -----\n' >&2
}

# Run argv in a clean environment. Combined stdout/stderr goes to $1.
# Prints the exit code on stdout.
run_clean() {
  local log="$1"
  shift
  local rc
  set +e
  env -i PATH="$PATH" "$@" >"$log" 2>&1
  rc=$?
  set -e
  printf '%s\n' "$rc"
}

expect_ok() {
  local name="$1"
  shift
  local log status
  log="$(mktemp)"
  status="$(run_clean "$log" "$@")"
  if [[ "$status" -eq 0 ]]; then
    rm -f "$log"
    pass "$name"
    return 0
  fi
  printf 'fail: %s (expected exit 0, got %s)\n' "$name" "$status" >&2
  show_output "$log"
  rm -f "$log"
  exit 1
}

# Negative case: exit code must be 1, and the captured output must contain
# $needle as a fixed string.
expect_err() {
  local name="$1"
  local needle="$2"
  shift 2
  local log status
  log="$(mktemp)"
  status="$(run_clean "$log" "$@")"
  if [[ "$status" -ne 1 ]]; then
    printf 'fail: %s (expected exit 1, got %s)\n' "$name" "$status" >&2
    show_output "$log"
    rm -f "$log"
    exit 1
  fi
  if ! grep -F -q -- "$needle" "$log"; then
    printf 'fail: %s (exit 1 but output missing %q)\n' "$name" "$needle" >&2
    show_output "$log"
    rm -f "$log"
    exit 1
  fi
  rm -f "$log"
  pass "$name"
}

common=(
  DISCORD_TOKEN=smoke-token
  LLM_BASE_URL=http://127.0.0.1:9/v1
  LLM_MODEL=smoke-model
  REDIS_URL=redis://127.0.0.1:6379
  PERSONA=smoke-persona
)

expect_ok "valid env --check" "${common[@]}" "$bin" --check

expect_err "missing DISCORD_TOKEN" "DISCORD_TOKEN" \
  LLM_BASE_URL=http://127.0.0.1:9/v1 \
  LLM_MODEL=smoke-model \
  REDIS_URL=redis://127.0.0.1:6379 \
  PERSONA=smoke-persona \
  "$bin" --check

expect_err "invalid REDIS_URL" "REDIS_URL" \
  DISCORD_TOKEN=smoke-token \
  LLM_BASE_URL=http://127.0.0.1:9/v1 \
  LLM_MODEL=smoke-model \
  REDIS_URL=not-a-url \
  PERSONA=smoke-persona \
  "$bin" --check

expect_err "invalid HUSK_OWNER_ID" "HUSK_OWNER_ID" \
  "${common[@]}" \
  HUSK_OWNER_ID=notanumber \
  "$bin" --check

expect_err "invalid HUSK_SECRETS_KEY" "HUSK_SECRETS_KEY" \
  "${common[@]}" \
  HUSK_SECRETS_KEY=bad \
  "$bin" --check

expect_ok "built-in manifests --check-manifests" "$bin" --check-manifests

expect_err "unknown flag --bogus" "usage: husk [--check | --check-manifests [path] | --eval <cases.json> [--runs N] [--out <report.json>]]" "$bin" --bogus

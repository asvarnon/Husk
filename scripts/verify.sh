#!/usr/bin/env bash
# Full local verification ladder. Stops at the first failure.
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

run() {
  printf '\n==> %s\n' "$*"
  "$@"
}

run cargo fmt --all --check
run cargo clippy --all-targets -- -D warnings
run bash scripts/lint/check-boundaries.sh
run cargo test --locked
run cargo build --locked
run bash scripts/runtime/smoke-check.sh

printf '\nverify: all checks passed\n'

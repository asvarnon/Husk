#!/usr/bin/env bash
# Architecture boundaries. grep -En only, so Linux CI needs no extra packages.
# All three rules run. The script exits non-zero after every hit is reported.
set -euo pipefail

export LC_ALL=C

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

violations=0

# Print path:line:text for each match. grep -n omits the path for one file.
# Returns 1 when any file matches so the caller can print the remediation.
report_matches() {
  local pattern="$1"
  shift
  local file matches line
  local found=0
  for file in "$@"; do
    if [[ ! -f "$file" ]]; then
      printf '%s: missing file\n' "$file"
      violations=1
      continue
    fi
    matches="$(grep -En "$pattern" "$file" || true)"
    if [[ -z "$matches" ]]; then
      continue
    fi
    found=1
    while IFS= read -r line; do
      [[ -z "$line" ]] && continue
      printf '%s:%s\n' "$file" "$line"
    done <<< "$matches"
  done
  return "$found"
}

report_rule() {
  local pattern="$1"
  local why="$2"
  local fix="$3"
  shift 3
  if [[ "$#" -eq 0 ]]; then
    return 0
  fi
  if ! report_matches "$pattern" "$@"; then
    printf '%s\n%s\n\n' "$why" "$fix"
    violations=1
  fi
}

discord_files=(
  src/discord_admin/policy.rs
  src/discord_admin/actions.rs
  src/discord_admin/tools.rs
  src/discord_admin/cache.rs
  src/discord_admin/members.rs
)

integration_files=()
while IFS= read -r file; do
  integration_files+=("$file")
done < <(find src/integrations -type f -name '*.rs' ! -path 'src/integrations/executor.rs' | sort)

src_files=()
while IFS= read -r file; do
  src_files+=("$file")
done < <(find src -type f -name '*.rs' | sort)

report_rule \
  'serenity::http|serenity::client::Context|serenity::prelude::Context|serenity::all::Context' \
  'These modules must stay decoupled from live Discord I/O so caching and unit-test fakes work.' \
  'Add a method on the GuildAdmin trait and implement the Serenity call in src/discord_admin/gateway.rs (or wire it in src/discord_admin/mod.rs).' \
  "${discord_files[@]}"

report_rule \
  'reqwest' \
  'Outbound integration HTTP must stay centralized in executor.rs so redirect, HTTPS-only, timeout, and body-cap guards cannot be bypassed.' \
  'Route HTTP calls through Executor / integration_client in src/integrations/executor.rs.' \
  "${integration_files[@]}"

report_rule \
  'allow\(clippy::(unwrap_used|expect_used|dbg_macro|print_stdout|print_stderr)\)' \
  'Production panic/debug lints are enforced repo-wide.' \
  'Handle the error with Result/`?`, pattern matching, or unwrap_or_else instead of suppressing Clippy.' \
  "${src_files[@]}"

if [[ "$violations" -ne 0 ]]; then
  exit 1
fi

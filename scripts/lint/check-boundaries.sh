#!/usr/bin/env bash
# Architecture boundaries. Line matches use grep -En. Multi-line `use` statements
# and attributes are joined with awk (both ship with Linux CI) so a hit cannot
# hide by wrapping. All three rules run. The script exits non-zero after every
# hit is reported.
set -euo pipefail

export LC_ALL=C

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$repo_root"

violations=0

# Prefix grep -n output (LINE:TEXT) with the path. grep -n omits the path for one file.
prefix_grep() {
  local file="$1"
  local pattern="$2"
  local line
  local hits=""
  local raw
  raw="$(grep -En "$pattern" "$file" || true)"
  [[ -z "$raw" ]] && return 0
  while IFS= read -r line; do
    [[ -z "$line" ]] && continue
    hits+="${file}:${line}"$'\n'
  done <<< "$raw"
  printf '%s' "$hits"
}

# Print unique hit lines, path hits first, then extra hits not already shown.
merge_hits() {
  local first="$1"
  local extra="$2"
  local chunk hit
  local -A seen=()
  local out=""
  for chunk in "$first" "$extra"; do
    [[ -z "$chunk" ]] && continue
    while IFS= read -r hit; do
      [[ -z "$hit" ]] && continue
      if [[ -n "${seen[$hit]+x}" ]]; then
        continue
      fi
      seen[$hit]=1
      out+="${hit}"$'\n'
    done <<< "$chunk"
  done
  printf '%s' "$out"
}

# serenity::http and serenity::{client,prelude,all}::{Context,Http}, plus braced
# `use serenity::...{ Context, Http }` even when the import spans lines.
# `ToolContext` and `anyhow::Context` do not match: the ident must be exactly
# Context or Http, and only inside a `use serenity` brace list (or the path forms).
scan_discord_io() {
  local file hits path_hits brace_hits found=0
  for file in "$@"; do
    if [[ ! -f "$file" ]]; then
      printf '%s: missing file\n' "$file"
      violations=1
      continue
    fi
    path_hits="$(prefix_grep "$file" \
      'serenity::http([^A-Za-z0-9_]|$)|serenity::(client|prelude|all)::(Context|Http)([^A-Za-z0-9_]|$)')"
    brace_hits="$(awk '
      function strip(s) {
        sub(/\/\/.*/, "", s)
        return s
      }
      function has_ident(s, ident,    n, i, parts) {
        n = split(s, parts, /[^A-Za-z0-9_]+/)
        for (i = 1; i <= n; i++) if (parts[i] == ident) return 1
        return 0
      }
      function flush(    i, stmt, line) {
        if (!collecting) return
        stmt = ""
        for (i = 1; i <= nlines; i++) stmt = stmt strip(text[i]) "\n"
        if (index(stmt, "{") > 0 && (has_ident(stmt, "Context") || has_ident(stmt, "Http"))) {
          for (i = 1; i <= nlines; i++) {
            line = strip(text[i])
            if (has_ident(line, "Context") || has_ident(line, "Http")) {
              printf "%s:%d:%s\n", file, num[i], text[i]
            }
          }
        }
        collecting = 0
        nlines = 0
      }
      BEGIN { collecting = 0; nlines = 0 }
      {
        raw = $0
        stripped = strip(raw)
        if (!collecting) {
          if (stripped ~ /(^|[^A-Za-z0-9_])use[[:space:]]+serenity::/) {
            collecting = 1
            nlines = 1
            text[1] = raw
            num[1] = NR
            if (stripped ~ /;/) flush()
          }
        } else {
          nlines++
          text[nlines] = raw
          num[nlines] = NR
          if (stripped ~ /;/) flush()
        }
      }
      END { flush() }
    ' file="$file" "$file")"
    hits="$(merge_hits "$path_hits" "$brace_hits")"
    if [[ -n "$hits" ]]; then
      found=1
      printf '%s\n' "$hits"
    fi
  done
  return "$found"
}

# #[allow]/#[expect]/#![allow]/#![expect], including comma-separated lists and
# attributes that span lines. Other clippy allows are ignored.
lint_re='clippy::(unwrap_used|expect_used|dbg_macro|print_stdout|print_stderr)([^A-Za-z0-9_]|$)'
attr_re='#!?\[([^]]*)(allow|expect)[[:space:]]*\(([^]]*)'"$lint_re"

scan_lint_escapes() {
  local file hits line_hits block_hits found=0
  for file in "$@"; do
    if [[ ! -f "$file" ]]; then
      printf '%s: missing file\n' "$file"
      violations=1
      continue
    fi
    line_hits="$(prefix_grep "$file" "$attr_re")"
    block_hits="$(awk -v file="$file" -v lint_re="$lint_re" '
      function strip(s) {
        sub(/\/\/.*/, "", s)
        return s
      }
      function flush(    i, buf, line) {
        if (!collecting) return
        buf = ""
        for (i = 1; i <= nlines; i++) buf = buf strip(text[i]) "\n"
        if (buf ~ /(^|[^A-Za-z0-9_])(allow|expect)[[:space:]]*\(/ && buf ~ lint_re) {
          for (i = 1; i <= nlines; i++) {
            line = strip(text[i])
            if (line ~ lint_re) printf "%s:%d:%s\n", file, num[i], text[i]
          }
        }
        collecting = 0
        nlines = 0
      }
      BEGIN { collecting = 0; nlines = 0 }
      {
        raw = $0
        stripped = strip(raw)
        if (!collecting && stripped ~ /^[[:space:]]*#!?\[/ && stripped !~ /\]/) {
          collecting = 1
          nlines = 1
          text[1] = raw
          num[1] = NR
        } else if (collecting) {
          nlines++
          text[nlines] = raw
          num[nlines] = NR
          if (stripped ~ /\]/) flush()
        }
      }
      END { flush() }
    ' "$file")"
    hits="$(merge_hits "$line_hits" "$block_hits")"
    if [[ -n "$hits" ]]; then
      found=1
      printf '%s\n' "$hits"
    fi
  done
  return "$found"
}

report_failure() {
  printf '%s\n%s\n\n' "$1" "$2"
  violations=1
}

discord_files=(
  src/discord_admin/policy.rs
  src/discord_admin/actions.rs
  src/discord_admin/tools.rs
  src/discord_admin/cache.rs
  src/discord_admin/members.rs
  src/discord_admin/confirm.rs
)

integration_files=()
while IFS= read -r file; do
  integration_files+=("$file")
done < <(find src/integrations -type f -name '*.rs' ! -path 'src/integrations/executor.rs' | sort)

src_files=()
while IFS= read -r file; do
  src_files+=("$file")
done < <(find src -type f -name '*.rs' | sort)

if ! scan_discord_io "${discord_files[@]}"; then
  report_failure \
    'These modules must stay decoupled from live Discord I/O so caching and unit-test fakes work.' \
    'Add a method on the GuildAdmin trait and implement the Serenity call in src/discord_admin/gateway.rs (or wire it in src/discord_admin/mod.rs).'
fi

if [[ "${#integration_files[@]}" -gt 0 ]]; then
  integration_hits=""
  for file in "${integration_files[@]}"; do
    integration_hits+="$(prefix_grep "$file" 'reqwest')"
  done
  if [[ -n "$integration_hits" ]]; then
    printf '%s\n' "$integration_hits"
    report_failure \
      'Outbound integration HTTP must stay centralized in executor.rs so redirect, HTTPS-only, timeout, and body-cap guards cannot be bypassed.' \
      'Route HTTP calls through Executor / integration_client in src/integrations/executor.rs.'
  fi
fi

if ! scan_lint_escapes "${src_files[@]}"; then
  report_failure \
    'Production panic/debug lints are enforced repo-wide.' \
    'Handle the error with Result/`?`, pattern matching, or unwrap_or_else instead of suppressing Clippy.'
fi

if [[ "$violations" -ne 0 ]]; then
  exit 1
fi

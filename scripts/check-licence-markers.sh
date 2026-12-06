#!/usr/bin/env bash
# Looks for the marks that code or text copied from elsewhere tends to bring along (a licence
# notice, a copyright line, a link to a snippet site, a "copied from" note) in the repository's
# files, and checks the record of third-party code (ADR-526).
#
# A file listed in the record (docs/third-party-code.md) as `adopted` or `mention` is skipped; any
# other file with such a mark fails the check. The check also validates the record itself: every
# row names a tracked file, has a known kind, and an `adopted` row's licence is on deny.toml's
# licence allow-list.
#
# This check sees marks only. Code copied without any mark is the snippet scan's job
# (scripts/snippet-scan.sh).
#
# Usage:
#   scripts/check-licence-markers.sh            check every tracked file and the record
#   scripts/check-licence-markers.sh FILE...    check only the given files
#   scripts/check-licence-markers.sh --hook     Claude Code PostToolUse hook mode: read the hook
#                                               JSON from stdin and check the edited file; exit 2
#                                               reports to Claude
set -euo pipefail

cd "$(dirname "$0")/.."

record=docs/third-party-code.md

# The marks, matched case-insensitively. Kept as one extended regular expression so that the hook
# and the full run see the same thing.
pattern='SPDX-License-Identifier'
pattern+='|\b(A|L)?GPL(-?[0-9v]|\b)|GNU (Affero |Lesser |Library )?General Public'
pattern+='|Mozilla Public Licen[cs]e|\bMPL-?2|Eclipse Public Licen[cs]e|\bEPL-?[12]'
pattern+='|Creative Commons|\bCC[ -]BY'
pattern+='|Licen[cs]ed under|All rights reserved|Copyright ?(\(c\)|©|[0-9]{4})|©'
pattern+='|stackoverflow\.com|stackexchange\.com|superuser\.com|serverfault\.com|gist\.github\.com'
pattern+='|\b(copied|adapted|taken|ported|borrowed|lifted) (verbatim )?from (https?://|[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+)'

# Files never scanned: generated code, lockfiles, the project's own licence, and the files that
# define this check, which have to spell the marks out.
is_skipped_path() {
  case "$1" in
    target/*|.git/*|Cargo.lock|*/Cargo.lock|LICENSE) return 0 ;;
    crates/*/src/bindings/*|crates/diag-ir/src/generated/*) return 0 ;;
    "$record"|scripts/check-licence-markers.sh|scripts/test-check-licence-markers.sh) return 0 ;;
    scripts/snippet-scan.sh|scripts/test-snippet-scan.sh) return 0 ;;
  esac
  return 1
}

# Prints the record's rows as tab-separated path, source, licence, kind. A row is a line of the
# table under the "## Record" heading whose first cell is a path in backticks.
record_rows() {
  [ -f "$record" ] || return 0
  awk -F'|' '
    /^## / { in_record = ($0 ~ /^## Record[[:space:]]*$/) }
    in_record && /^\|[[:space:]]*`[^`]+`[[:space:]]*\|/ {
      path = $2; gsub(/^[[:space:]]*`|`[[:space:]]*$/, "", path)
      src = $3; gsub(/^[[:space:]]+|[[:space:]]+$/, "", src)
      lic = $4; gsub(/^[[:space:]]+|[[:space:]]+$/, "", lic)
      kind = $5; gsub(/^[[:space:]]+|[[:space:]]+$/, "", kind)
      print path "\t" src "\t" lic "\t" kind
    }' "$record"
}

# Whether the record exempts a file from this check (kind `adopted` or `mention`).
is_exempt() {
  local f="$1"
  awk -F'\t' -v f="$f" '$1 == f && ($4 == "adopted" || $4 == "mention") { found = 1 } END { exit !found }' <<<"$rows"
}

# Prints the marks found in one file as path:line:text.
scan() {
  local f="$1"
  [ -f "$f" ] || return 0
  is_skipped_path "$f" && return 0
  local hits
  hits="$(grep -nIiE "$pattern" "$f" 2>/dev/null | cut -c1-200)" || true
  [ -n "$hits" ] || return 0
  is_exempt "$f" && return 0
  sed "s|^|$f:|" <<<"$hits"
}

# The licences deny.toml allows, one per line.
allowed_licences() {
  awk '
    /^\[licenses\]/ { in_section = 1; next }
    /^\[/ { in_section = 0 }
    in_section && /^allow[[:space:]]*=/ { in_list = 1 }
    in_list { while (match($0, /"[^"]+"/)) { print substr($0, RSTART + 1, RLENGTH - 2); $0 = substr($0, RSTART + RLENGTH) } }
    in_list && /\]/ { in_list = 0 }
  ' deny.toml
}

# Prints a problem line for each record row that is not valid.
check_record() {
  [ -f "$record" ] || return 0
  local allowed path src lic kind ok side
  allowed="$(allowed_licences)"
  while IFS=$'\t' read -r path src lic kind; do
    [ -n "$path" ] || continue
    if ! git ls-files --error-unmatch -- "$path" >/dev/null 2>&1; then
      echo "$record: row for \`$path\`: no such tracked file"
    fi
    case "$kind" in
      adopted)
        # An `A OR B` licence passes when one side is allowed, as cargo-deny treats it.
        ok=0
        while IFS= read -r side; do
          side="${side#"${side%%[![:space:]]*}"}"
          side="${side%"${side##*[![:space:]]}"}"
          if grep -qxF -- "$side" <<<"$allowed"; then ok=1; fi
        done < <(sed 's/ OR /\n/g' <<<"$lic")
        if [ "$ok" -ne 1 ]; then
          echo "$record: row for \`$path\`: licence \`$lic\` is not on deny.toml's allow-list"
        fi
        if [ -z "$src" ] || [ "$src" = "-" ]; then
          echo "$record: row for \`$path\`: an adopted row names its source"
        fi
        ;;
      false-match)
        if [ -z "$src" ] || [ "$src" = "-" ]; then
          echo "$record: row for \`$path\`: a false-match row names the matched component"
        fi
        ;;
      mention) ;;
      *) echo "$record: row for \`$path\`: unknown kind \`$kind\` (adopted, false-match or mention)" ;;
    esac
  done <<<"$rows"
}

# The record's rows, read once.
rows="$(record_rows)"

advice() {
  echo "Write the code yourself instead of copying it. If third-party code under a licence on"
  echo "deny.toml's allow-list is taken in on purpose, or the file only names a licence, add a row"
  echo "to $record (ADR-526)."
}

if [ "${1:-}" = "--hook" ]; then
  input="$(cat)"
  if command -v jq >/dev/null 2>&1; then
    file="$(printf '%s' "$input" | jq -r '.tool_input.file_path // empty')"
  else
    file="$(printf '%s' "$input" | grep -oE '"file_path"[[:space:]]*:[[:space:]]*"[^"]*"' | head -n1 | sed -E 's/.*"([^"]*)"$/\1/')"
  fi
  [ -n "$file" ] || exit 0
  root="$(pwd)"
  file="${file#"$root"/}"
  # Files outside the repository are not ours to check.
  case "$file" in /*) exit 0 ;; esac
  hits="$(scan "$file")"
  if [ "$file" = "$record" ]; then
    hits="$(check_record)"
  fi
  if [ -n "$hits" ]; then
    {
      echo "Licence or copy marks found (third-party code, ADR-526):"
      echo "$hits"
      advice
    } >&2
    exit 2
  fi
  exit 0
fi

if [ "$#" -gt 0 ]; then
  files=("$@")
  problems=""
else
  mapfile -t files < <(git ls-files)
  problems="$(check_record)"
fi

# One grep over all the files, then the record's exemptions per file with a hit.
status=0
mapfile -t hit_files < <(
  for f in "${files[@]}"; do
    if [ -f "$f" ] && ! is_skipped_path "$f"; then printf '%s\0' "$f"; fi
  done | xargs -0 -r grep -lIiE "$pattern" -- 2>/dev/null || true
)
for f in "${hit_files[@]}"; do
  hits="$(scan "$f")"
  if [ -n "$hits" ]; then
    echo "$hits"
    status=1
  fi
done
if [ -n "$problems" ]; then
  echo "$problems"
  status=1
fi

if [ "$status" -ne 0 ]; then
  advice >&2
fi
exit "$status"

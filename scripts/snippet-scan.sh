#!/usr/bin/env bash
# Matches the repository's source files against public open-source code with SCANOSS (ADR-526),
# so that code copied from elsewhere, or reproduced from memory by an AI assistant, is found
# even when it carries no licence mark. A match fails the scan unless docs/third-party-code.md
# records it for that file and component (kind `adopted` or `false-match`).
#
# The scan sends fingerprints of the files (not the files themselves) to the free SCANOSS
# knowledge base at api.osskb.org; the repository is public, so nothing private leaves it. A
# service that cannot be reached fails the scan after scanoss-py's retries and a few repeats of
# the whole scan minutes apart: a run that did not scan is never a pass.
#
# Usage:
#   scripts/snippet-scan.sh BASE          scan the source files changed since BASE (a commit);
#                                         every source file when the record or this script
#                                         changed since BASE
#   scripts/snippet-scan.sh --all         scan every tracked source file
#   scripts/snippet-scan.sh --list BASE   print the files the scan of BASE would cover, scan
#                                         nothing (the CI `changes` job uses it)
#   scripts/snippet-scan.sh --list-all    print every file --all would cover
#   scripts/snippet-scan.sh --evaluate RESULT.json
#                                         check a scanoss-py result against the record only
#
# Needs git and jq; a scan also needs scanoss-py on PATH (CI installs the version below).
set -euo pipefail

cd "$(dirname "$0")/.."

record=docs/third-party-code.md

# Source files, by extension. Data (CSV, JSON), configuration and prose are left to
# scripts/check-licence-markers.sh and review; generated code is never scanned.
is_source() {
  case "$1" in
    crates/*/src/bindings/*|crates/diag-ir/src/generated/*) return 1 ;;
    *.rs|*.sh|*.bash|*.py|*.star|*.proto|*.h|*.c|*.cc|*.cpp|*.hpp) return 0 ;;
    *.js|*.mjs|*.ts|*.tsx|*.css|*.html|*.sql|*.ps1|*.go) return 0 ;;
  esac
  return 1
}

list_all() {
  local f
  while IFS= read -r f; do
    if is_source "$f"; then printf '%s\n' "$f"; fi
  done < <(git ls-files)
}

list_changed() {
  local base="$1" changed f
  # On its own line so that a failing diff fails the script instead of reading as "no files".
  changed="$(git diff --name-only --diff-filter=ACMRT "$base" HEAD)"
  if grep -qxE "$record|scripts/snippet-scan\.sh" <<<"$changed"; then
    list_all
    return
  fi
  while IFS= read -r f; do
    if [ -n "$f" ] && is_source "$f"; then printf '%s\n' "$f"; fi
  done <<<"$changed"
}

# Prints the record's rows as tab-separated path, source, kind, for the kinds that accept a
# scan match.
match_rows() {
  [ -f "$record" ] || return 0
  awk -F'|' '
    /^## / { in_record = ($0 ~ /^## Record[[:space:]]*$/) }
    in_record && /^\|[[:space:]]*`[^`]+`[[:space:]]*\|/ {
      path = $2; gsub(/^[[:space:]]*`|`[[:space:]]*$/, "", path)
      src = $3; gsub(/^[[:space:]]+|[[:space:]]+$/, "", src)
      kind = $5; gsub(/^[[:space:]]+|[[:space:]]+$/, "", kind)
      if (kind == "adopted" || kind == "false-match") print path "\t" src "\t" kind
    }' "$record"
}

# Checks a scanoss-py result file: every file or snippet match needs a record row naming the
# file and one of the matched component's package URLs.
evaluate() {
  local result="$1" rows path id purls lines oss_lines matched licences url status=0 p ok
  rows="$(match_rows)"
  while IFS=$'\t' read -r path id purls lines oss_lines matched licences url; do
    path="${path#./}"
    path="${path#"$PWD"/}"
    ok=0
    for p in $purls; do
      if awk -F'\t' -v f="$path" -v p="$p" '$1 == f && index($2, p) { found = 1 } END { exit !found }' <<<"$rows"; then
        ok=1
      fi
    done
    if [ "$ok" -ne 1 ]; then
      echo "$path: $id match, lines $lines, $matched of the file"
      echo "  component: $purls"
      echo "  licences:  ${licences:-unknown}"
      echo "  matched:   $url (lines $oss_lines)"
      status=1
    fi
  done < <(jq -r '
    to_entries[] | .key as $path | .value[]
    | select(.id == "file" or .id == "snippet")
    | [ $path, .id, ((.purl // []) | join(" ")), (.lines // "all"), (.oss_lines // "all"),
        (.matched // "?"), (([.licenses[]?.name] | unique) | join(", ")), (.url // "?") ]
    | @tsv' "$result")
  if [ "$status" -ne 0 ]; then
    {
      echo "Code matching public open-source code was found (ADR-526). Rewrite it in your own"
      echo "words, or, if it is taken in on purpose under a licence on deny.toml's allow-list or"
      echo "the match is false, add a row naming the file and the component's package URL to"
      echo "$record."
    } >&2
  fi
  return "$status"
}

# Attempts of a whole scan, and the wait before each repeat. The free service answers "at
# capacity" at busy times; scanoss-py's own retries come seconds apart, so a scan that still fails
# is repeated after a longer wait before the scan is given up as failed.
attempts="${NGR_SNIPPET_SCAN_ATTEMPTS:-4}"
wait_seconds="${NGR_SNIPPET_SCAN_WAIT:-120}"

scan() {
  local list="$1" out attempt=1
  if [ ! -s "$list" ]; then
    echo "No source files to scan."
    return 0
  fi
  echo "Scanning $(wc -l <"$list") source files."
  out="$(mktemp)"
  # One request at a time, to spare the shared service; a failed request is retried by
  # scanoss-py, and a failed scan is repeated here. When the service stays unreachable the scan
  # fails: a run that did not scan is never a pass.
  until scanoss-py scan --files-from "$list" --skip-settings-file --threads 1 \
      --retry 5 --timeout 180 --output "$out"; do
    if [ "$attempt" -ge "$attempts" ]; then
      echo "The SCANOSS service could not be reached after $attempts attempts; re-run the job later." >&2
      return 1
    fi
    echo "Scan attempt $attempt failed; repeating in $wait_seconds seconds." >&2
    sleep "$wait_seconds"
    attempt=$((attempt + 1))
  done
  evaluate "$out"
}

case "${1:-}" in
  --list) list_changed "${2:?usage: snippet-scan.sh --list BASE}" ;;
  --list-all) list_all ;;
  --evaluate) evaluate "${2:?usage: snippet-scan.sh --evaluate RESULT.json}" ;;
  --all)
    list="$(mktemp)"
    list_all >"$list"
    scan "$list"
    ;;
  ''|-*) echo "usage: snippet-scan.sh BASE | --all | --list BASE | --list-all | --evaluate RESULT.json" >&2; exit 64 ;;
  *)
    list="$(mktemp)"
    list_changed "$1" >"$list"
    scan "$list"
    ;;
esac

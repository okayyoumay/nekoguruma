#!/usr/bin/env bash
# Reserves the next ADR number through .github/workflows/adr-reserve-number.yml
# (ADR-119, ADR-577) and prints it (three digits, e.g. 578) on stdout.
#
# Usage: scripts/reserve-adr-number.sh [holder]
#   holder  a label unique to this request (default: the current branch, the
#           time and a random number). The workflow run is named after it,
#           which is how this script finds its own run among parallel ones.
#
# Needs `gh` with access to the repository. Exit status: 0 reserved,
# 2 the workflow could not be started (use the skill's fallback), 1 any other
# failure (the run's address is printed; the number may still be reserved, so
# look at the run before trying again).
set -euo pipefail

repo="${NGR_REPO:-okayyoumay/nekoguruma}"
workflow="adr-reserve-number.yml"
timeout="${NGR_RESERVE_TIMEOUT:-300}"

holder="${1:-$(git branch --show-current 2>/dev/null || echo session)-$(date -u +%Y%m%dT%H%M%S)-$RANDOM}"
holder="$(printf '%s' "$holder" | tr -c 'A-Za-z0-9._/-' '-' | cut -c1-100)"
title="ADR number for ${holder}"

if ! gh api -X POST "repos/${repo}/actions/workflows/${workflow}/dispatches" \
     -f ref=main -f "inputs[holder]=${holder}" > /dev/null; then
  echo "could not start ${workflow}" >&2
  exit 2
fi
echo "started ${workflow} for ${holder}" >&2

deadline=$(( $(date +%s) + timeout ))
run_id=""
finished=""
while [ "$(date +%s)" -lt "$deadline" ]; do
  sleep 5
  if [ -z "$run_id" ]; then
    run_id="$(gh api "repos/${repo}/actions/workflows/${workflow}/runs?event=workflow_dispatch&per_page=30" \
      --jq ".workflow_runs[] | select(.display_title == \"${title}\") | .id" | head -n1)" || run_id=""
    [ -n "$run_id" ] || continue
  fi
  status="$(gh api "repos/${repo}/actions/runs/${run_id}" --jq '.status + " " + (.conclusion // "")')" || status=""
  case "$status" in
    "completed success") finished=1; break ;;
    completed*)
      echo "the run ended as ${status#completed }: https://github.com/${repo}/actions/runs/${run_id}" >&2
      exit 1 ;;
  esac
done

if [ -z "$finished" ]; then
  echo "no finished run after ${timeout} s${run_id:+: https://github.com/${repo}/actions/runs/${run_id}}" >&2
  exit 1
fi

check_run="$(gh api "repos/${repo}/actions/runs/${run_id}/jobs" --jq '.jobs[0].check_run_url')" || check_run=""
message=""
if [ -n "$check_run" ]; then
  message="$(gh api "${check_run#https://api.github.com/}/annotations" \
    --jq '.[] | select(.title == "ADR number reserved") | .message' | head -n1)" || message=""
fi
number="$(printf '%s' "$message" | sed -n "s|^ADR-\([0-9][0-9]*\) for ${holder}\$|\1|p")"
if [ -z "$number" ]; then
  echo "the run succeeded but no number could be read from it: https://github.com/${repo}/actions/runs/${run_id}" >&2
  exit 1
fi
echo "$number"

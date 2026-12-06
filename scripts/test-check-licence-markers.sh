#!/usr/bin/env bash
# Tests scripts/check-licence-markers.sh (ADR-526) in a scratch repository holding a copy of the
# script, a deny.toml licence allow-list and a record: which marks fail, which files the record
# or the built-in skips exempt, how the record itself is validated, and the hook mode.
#
# Usage: scripts/test-check-licence-markers.sh
set -euo pipefail

script="$(cd "$(dirname "$0")" && pwd)/check-licence-markers.sh"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

repo="$tmp/repo"
mkdir -p "$repo/scripts" "$repo/docs" "$repo/src" "$repo/crates/x-sys/src/bindings"
cp "$script" "$repo/scripts/"
cd "$repo"
git init -q
git config user.email test@example.invalid
git config user.name test

cat >deny.toml <<'TOML'
[licenses]
allow = [
    "MIT",
    "Apache-2.0",
]

[bans]
allow = ["not-a-licence"]
TOML

# Writes the record with the given table rows (one per argument).
write_record() {
  {
    echo '# Third-party code'
    echo
    echo '## Kinds'
    echo
    echo '| Kind | Meaning |'
    echo '|---|---|'
    echo '| `adopted` | not a row of the record |'
    echo
    echo '## Record'
    echo
    echo '| Path | Source | Licence | Kind | Note |'
    echo '|---|---|---|---|---|'
    for row in "$@"; do echo "$row"; done
  } >docs/third-party-code.md
}

failures=0
pass() { echo "ok: $1"; }
fail() { echo "FAIL: $1"; failures=$((failures + 1)); }

# Runs the full check; expects exit status $1 and, when given, output matching $2.
expect_full() {
  local want="$1" grep_for="${2:-}" name="$3" out rc=0
  git add -A
  out="$(scripts/check-licence-markers.sh 2>&1)" || rc=$?
  if [ "$rc" -ne "$want" ]; then
    fail "$name: exit $rc, wanted $want"; echo "$out"; return
  fi
  if [ -n "$grep_for" ] && ! grep -qE -- "$grep_for" <<<"$out"; then
    fail "$name: output lacks /$grep_for/"; echo "$out"; return
  fi
  pass "$name"
}

write_record
echo 'fn main() {} // spec copyright rule: cite the clause' >src/clean.rs
expect_full 0 '' 'clean tree passes; the word copyright alone is no mark'

echo '// SPDX-License-Identifier: GPL-3.0-or-later' >src/spdx.rs
expect_full 1 '^src/spdx.rs:1:' 'SPDX line fails with file and line'
rm src/spdx.rs

printf 'fn a() {}\n// Taken from https://stackoverflow.com/a/12345\n' >src/so.rs
expect_full 1 '^src/so.rs:2:' 'snippet-site note fails'
rm src/so.rs

echo '/* Copyright (c) 2019 Someone */' >src/c.rs
expect_full 1 '^src/c.rs:1:' 'foreign copyright line fails'
rm src/c.rs

echo 'This guide is under CC BY-SA 4.0.' >docs/guide.md
expect_full 1 '^docs/guide.md:1:' 'Creative Commons mark in prose fails without a record row'
write_record '| `docs/guide.md` | - | - | mention | Names a licence. |'
expect_full 0 '' 'mention row exempts the file'
rm docs/guide.md
write_record

echo '// Licensed under the GNU General Public License' >crates/x-sys/src/bindings/x.rs
expect_full 0 '' 'generated bindings are skipped'
rm crates/x-sys/src/bindings/x.rs

echo '// SPDX-License-Identifier: MIT' >src/adopted.rs
write_record '| `src/adopted.rs` | https://example.invalid/x (pkg:github/a/b) | MIT | adopted | Taken in on purpose. |'
expect_full 0 '' 'adopted row with an allowed licence exempts the file'
write_record '| `src/adopted.rs` | https://example.invalid/x | GPL-3.0-only | adopted | x |'
expect_full 1 'not on deny.toml' 'adopted row with a licence off the allow-list fails'
write_record '| `src/adopted.rs` | https://example.invalid/x | GPL-3.0-only OR Apache-2.0 | adopted | x |'
expect_full 0 '' 'an OR licence passes when one side is allowed'
write_record '| `src/adopted.rs` | - | MIT | adopted | x |'
expect_full 1 'names its source' 'adopted row without a source fails'
write_record '| `src/adopted.rs` | https://example.invalid/x | not-a-licence | adopted | x |'
expect_full 1 'not on deny.toml' 'only the [licenses] allow-list counts'
rm src/adopted.rs

write_record '| `src/clean.rs` | - | - | borrowed | x |'
expect_full 1 'unknown kind' 'unknown kind fails'
write_record '| `src/gone.rs` | - | - | mention | x |'
expect_full 1 'no such tracked file' 'row for a missing file fails'
write_record

# Hook mode.
hook() {
  local rc=0
  printf '{"tool_input":{"file_path":"%s"}}' "$1" | scripts/check-licence-markers.sh --hook 2>/dev/null || rc=$?
  echo "$rc"
}
echo '// All Rights Reserved.' >src/arr.rs
[ "$(hook "$repo/src/arr.rs")" = 2 ] && pass 'hook reports a mark with exit 2' || fail 'hook reports a mark with exit 2'
[ "$(hook "$repo/src/clean.rs")" = 0 ] && pass 'hook passes a clean file' || fail 'hook passes a clean file'
[ "$(hook /elsewhere/file.rs)" = 0 ] && pass 'hook ignores files outside the repository' || fail 'hook ignores files outside the repository'
write_record '| `src/nothing.rs` | - | - | mention | x |'
[ "$(hook "$repo/docs/third-party-code.md")" = 2 ] && pass 'hook validates the record when it is edited' || fail 'hook validates the record when it is edited'

if [ "$failures" -ne 0 ]; then
  echo "$failures case(s) failed" >&2
  exit 1
fi
echo "all cases passed"

#!/usr/bin/env bash
# Tests scripts/snippet-scan.sh (ADR-526) without the network: which files a pull request's scan
# covers (--list), and how a scanoss-py result is judged against the record (--evaluate), in a
# scratch repository holding a copy of the script.
#
# Usage: scripts/test-snippet-scan.sh
set -euo pipefail

script="$(cd "$(dirname "$0")" && pwd)/snippet-scan.sh"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

repo="$tmp/repo"
mkdir -p "$repo/scripts" "$repo/docs" "$repo/src" "$repo/crates/x-sys/src/bindings"
cp "$script" "$repo/scripts/"
cd "$repo"
git init -q
git config user.email test@example.invalid
git config user.name test

write_record() {
  {
    echo '# Third-party code'
    echo
    echo '## Kinds'
    echo
    echo '| Kind | Meaning |'
    echo '|---|---|'
    echo '| `false-match` | not a row of the record |'
    echo
    echo '## Record'
    echo
    echo '| Path | Source | Licence | Kind | Note |'
    echo '|---|---|---|---|---|'
    for row in "$@"; do echo "$row"; done
  } >docs/third-party-code.md
}

write_record
echo 'fn a() {}' >src/a.rs
echo 'fn b() {}' >src/b.rs
echo '# notes' >docs/notes.md
echo 'pub fn gen() {}' >crates/x-sys/src/bindings/x.rs
git add -A
git commit -qm base
base="$(git rev-parse HEAD)"

failures=0
check() {
  if [ "$2" = "$3" ]; then echo "ok: $1"; else echo "FAIL: $1"; echo "  got:    $(tr '\n' ' ' <<<"$2")"; echo "  wanted: $(tr '\n' ' ' <<<"$3")"; failures=$((failures + 1)); fi
}

check 'list-all covers source files and leaves out generated code and prose' \
  "$(scripts/snippet-scan.sh --list-all)" "scripts/snippet-scan.sh
src/a.rs
src/b.rs"

echo 'fn a2() {}' >>src/a.rs
echo 'more' >>docs/notes.md
echo 'pub fn gen2() {}' >>crates/x-sys/src/bindings/x.rs
git commit -qam change
check 'a pull request scans the source files it changes, only' \
  "$(scripts/snippet-scan.sh --list "$base")" "src/a.rs"

git rm -q src/b.rs
git commit -qm delete
check 'a deleted file is not scanned' "$(scripts/snippet-scan.sh --list "$base")" "src/a.rs"

base2="$(git rev-parse HEAD)"
echo 'more' >>docs/notes.md
git commit -qam docs
check 'a prose-only change scans nothing' "$(scripts/snippet-scan.sh --list "$base2")" ""

write_record '| `src/a.rs` | pkg:github/x/y | MIT | false-match | x |'
git commit -qam record
check 'a change of the record scans every source file' \
  "$(scripts/snippet-scan.sh --list "$base2")" "scripts/snippet-scan.sh
src/a.rs"

if scripts/snippet-scan.sh --list not-a-commit >/dev/null 2>&1; then
  check 'a bad base fails instead of listing nothing' pass fail
else
  check 'a bad base fails instead of listing nothing' fail fail
fi

# --evaluate on hand-written results in scanoss-py's format.
cat >"$tmp/none.json" <<'JSON'
{"src/a.rs": [{"id": "none"}]}
JSON
cat >"$tmp/match.json" <<'JSON'
{"src/a.rs": [{"id": "snippet", "lines": "1-20", "oss_lines": "5-24", "matched": "40%",
  "purl": ["pkg:github/some/project"], "url": "https://github.com/some/project",
  "licenses": [{"name": "GPL-2.0-only"}, {"name": "GPL-2.0-only"}]}]}
JSON
cat >"$tmp/file.json" <<'JSON'
{"./src/a.rs": [{"id": "file", "purl": ["pkg:github/other/thing", "pkg:npm/thing"],
  "url": "https://github.com/other/thing", "licenses": []}]}
JSON

evaluate() {
  local rc=0
  scripts/snippet-scan.sh --evaluate "$1" >"$tmp/out" 2>&1 || rc=$?
  echo "$rc"
}

write_record
check 'no match passes' "$(evaluate "$tmp/none.json")" 0
check 'an unrecorded snippet match fails' "$(evaluate "$tmp/match.json")" 1
check 'the failure names the file, component and licence' \
  "$(grep -c -e '^src/a.rs: snippet match, lines 1-20' -e 'pkg:github/some/project' -e 'licences:  GPL-2.0-only$' "$tmp/out")" 3
write_record '| `src/a.rs` | pkg:github/some/project | GPL-2.0-only | false-match | Written here. |'
check 'a false-match row for the file and component passes' "$(evaluate "$tmp/match.json")" 0
write_record '| `src/a.rs` | https://example.invalid (pkg:github/some/project) | MIT | adopted | x |'
check 'an adopted row naming the package URL passes' "$(evaluate "$tmp/match.json")" 0
write_record '| `src/b.rs` | pkg:github/some/project | GPL-2.0-only | false-match | x |'
check 'a row for another file does not pass the match' "$(evaluate "$tmp/match.json")" 1
write_record '| `src/a.rs` | pkg:github/some/project | GPL-2.0-only | mention | x |'
check 'a mention row does not pass a match' "$(evaluate "$tmp/match.json")" 1
write_record '| `src/a.rs` | pkg:npm/thing | MIT | false-match | x |'
check 'any of the matched package URLs counts, and ./ is stripped' "$(evaluate "$tmp/file.json")" 0

# A scan that fails is repeated; one that keeps failing fails. A stand-in scanoss-py fails until
# its counter reaches FAIL_TIMES, then writes a result with no match.
mkdir -p "$tmp/bin"
cat >"$tmp/bin/scanoss-py" <<'FAKE'
#!/usr/bin/env bash
n=$(( $(cat "$COUNTER" 2>/dev/null || echo 0) + 1 ))
echo "$n" >"$COUNTER"
[ "$n" -gt "$FAIL_TIMES" ] || exit 1
while [ "$#" -gt 0 ]; do
  if [ "$1" = --output ]; then echo '{"src/a.rs": [{"id": "none"}]}' >"$2"; fi
  shift
done
FAKE
chmod +x "$tmp/bin/scanoss-py"
fake_scan() {
  local rc=0
  rm -f "$tmp/counter"
  PATH="$tmp/bin:$PATH" COUNTER="$tmp/counter" FAIL_TIMES="$1" NGR_SNIPPET_SCAN_ATTEMPTS=3 \
    NGR_SNIPPET_SCAN_WAIT=0 scripts/snippet-scan.sh --all >/dev/null 2>&1 || rc=$?
  echo "$rc $(cat "$tmp/counter")"
}
write_record
check 'a failed scan is repeated and then passes' "$(fake_scan 2)" "0 3"
check 'a scan that keeps failing fails after the last attempt' "$(fake_scan 5)" "1 3"

if [ "$failures" -ne 0 ]; then
  echo "$failures case(s) failed" >&2
  exit 1
fi
echo "all cases passed"

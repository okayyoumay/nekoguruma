#!/usr/bin/env bash
# Checks docs/adr/: no duplicate ADR numbers, INDEX.md links every ADR file
# and nothing else, its table rows have the five columns, its classification lists
# one existing ADR per line in numeric order under each part (###) or theme (####)
# heading, and every ADR has at least one entry there (one line per ADR keeps two pull requests that add to the
# same theme from editing the same line). A duplicate number never conflicts in git (the two
# files have different slugs), so this is the backstop for the number
# reservation procedure (.claude/skills/adr-number-reservation/SKILL.md).
set -euo pipefail

cd "$(dirname "$0")/.."

status=0
dups="$(
  ls docs/adr \
    | sed -n 's/^ADR-\([0-9][0-9]*\)-.*\.md$/\1/p' \
    | while IFS= read -r n; do echo "$((10#$n))"; done \
    | sort -n | uniq -d
)"
if [ -n "$dups" ]; then
  echo "duplicate ADR number(s) in docs/adr/:" $dups >&2
  status=1
fi
for f in docs/adr/ADR-*.md; do
  base="${f##*/}"
  if ! grep -qF "($base)" docs/adr/INDEX.md; then
    echo "docs/adr/INDEX.md has no row linking $base" >&2
    status=1
  fi
done
while IFS= read -r link; do
  if [ ! -f "docs/adr/$link" ]; then
    echo "docs/adr/INDEX.md links nonexistent file $link" >&2
    status=1
  fi
done < <(grep -o 'ADR-[0-9][0-9]*-[A-Za-z0-9-]*\.md' docs/adr/INDEX.md | sort -u)
theme_errors="$(
  awk '
    /^## Classification by Part of the System$/ { in_themes = 1; next }
    !in_themes { next }
    /^## / { in_themes = 0; next }
    /^### / { theme = substr($0, 5); prev = 0; next }
    /^#### / { theme = substr($0, 6); prev = 0; next }
    /^[[:space:]]*$/ { next }
    /^- ADR-[0-9][0-9][0-9]( \(.*\))?$/ && theme == "" {
      printf "%s is listed before any part heading\n", $2
      next
    }
    /^- ADR-[0-9][0-9][0-9]( \(.*\))?$/ {
      n = substr($2, 5, 3) + 0
      if (n <= prev) printf "theme \"%s\": ADR-%03d is not after ADR-%03d (keep numeric order, one entry per ADR)\n", theme, n, prev
      prev = n
      print "ADR " $2
      next
    }
    theme == "" { next }
    { printf "theme \"%s\": not one ADR per line: %s\n", theme, substr($0, 1, 80) }
  ' docs/adr/INDEX.md
)"
while IFS= read -r line; do
  [ -n "$line" ] || continue
  case "$line" in
    "ADR "*)
      adr="${line#ADR }"
      if ! compgen -G "docs/adr/$adr-*.md" >/dev/null; then
        echo "docs/adr/INDEX.md classification entry names $adr, which has no file (an unused number)" >&2
        status=1
      fi
      ;;
    *)
      echo "docs/adr/INDEX.md $line" >&2
      status=1
      ;;
  esac
done <<<"$theme_errors"
if ! grep -q '^## Classification by Part of the System$' docs/adr/INDEX.md; then
  echo "docs/adr/INDEX.md has no \"Classification by Part of the System\" section" >&2
  status=1
fi
while IFS= read -r row; do
  echo "docs/adr/INDEX.md row does not have the five columns (ADR, Title, Status, Primary Affected Scope, Current Design): ${row:0:80}" >&2
  status=1
done < <(awk -F'|' '/^\| \[ADR-[0-9]/ && NF != 7' docs/adr/INDEX.md)
# An accepted ADR whose Status names five or more other ADRs says where its current design
# is described (ADR-613).
while IFS= read -r adr; do
  echo "docs/adr/INDEX.md: $adr is amended by five or more ADRs but its Current Design cell is empty" >&2
  status=1
done < <(awk -F'|' '
  /^\| \[ADR-[0-9]/ && NF == 7 {
    match($2, /ADR-[0-9][0-9][0-9]/); self = substr($2, RSTART, RLENGTH)
    if ($4 !~ /^ *Accepted/) next
    s = $4; delete seen; n = 0
    while (match(s, /ADR-[0-9][0-9][0-9]/)) {
      a = substr(s, RSTART, RLENGTH); s = substr(s, RSTART + RLENGTH)
      if (a != self && !(a in seen)) { seen[a] = 1; n++ }
    }
    cur = $6; gsub(/[[:space:]]/, "", cur)
    if (n >= 5 && cur == "") print self
  }' docs/adr/INDEX.md)
for f in docs/adr/ADR-*.md; do
  adr="$(sed -n 's/^\(ADR-[0-9][0-9]*\)-.*/\1/p' <<<"${f##*/}")"
  if ! grep -q "^ADR $adr\$" <<<"$theme_errors"; then
    echo "docs/adr/INDEX.md has no classification entry for $adr" >&2
    status=1
  fi
done
exit "$status"

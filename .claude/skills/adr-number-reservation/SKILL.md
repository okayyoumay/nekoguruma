---
name: adr-number-reservation
description: Atomically reserve a unique ADR number before writing any ADR in nekoguruma by running scripts/reserve-adr-number.sh, which starts the adr-reserve-number workflow that creates the adr-reservation/{NNN} branch (422 on collision means taken, so it takes the next). Use BEFORE creating an ADR file, adding its INDEX.md row, or writing its number into code or docs, including ADRs that supersede or amend earlier ones.
---

# ADR number reservation

The design and its alternatives are recorded in ADR-119; ADR-577
moves the branch creation into a workflow.

Two parallel sessions computing "max + 1 over `docs/adr/`" pick the same
number, and the duplicate merges silently: the files have different slugs, so
git never conflicts on them. ADR numbers are cited from code and documents,
so a merged duplicate cannot simply be renumbered. The number has to be
exclusive before it is first written down.

## Step 1: reserve the number

Sessions cannot create refs through the GitHub API (the session proxy
refuses the write with 403) or push any branch but their own, so the
reservation runs in a workflow (ADR-577):

```sh
scripts/reserve-adr-number.sh
```

The script starts `.github/workflows/adr-reserve-number.yml` on `main` with a
holder label unique to this request, waits for the run named after that
label (up to five minutes) and prints the reserved number. The workflow does
what ADR-119 describes: it takes the maximum of the highest
`docs/adr/ADR-{NNN}-*.md` on `main` and the highest `adr-reservation/{NNN}`
branch, adds 1, creates `adr-reservation/{NNN}` from `main` through the REST
API, takes the next number on `422 Reference already exists`, and after a
successful create checks `main` again for an `ADR-{NNN}-*.md` that merged in
between.

- Exit 0: the printed number is yours.
- Exit 1: the run failed or timed out, or its number could not be read. The
  script prints the run's address when it found the run. Look at the run (the
  Actions tab, "ADR number reservation", the run named after the holder) before
  trying again: a run that created the branch has used the number, and its
  summary names it.
- Exit 2: the workflow could not be started. Use the fallback below.

Rules:

- `{NNN}` is the exact digit string the file name uses (three digits,
  zero-padded, until ADR-999).
- Never commit to the reservation branch; it is only a lock.
- One reservation per ADR.
- A person can reserve a number from the Actions tab ("ADR number
  reservation", Run workflow); the run's summary names the number.

## Step 2: write the ADR

Create `docs/adr/ADR-{NNN}-{short-slug}.md` from `docs/adr/TEMPLATE.md`, add
the `INDEX.md` row in numeric order (Current Design left empty) and an entry
under each part of the system it decides for, in that part's theme, in
"Classification by Part of the System" (its own `- ADR-{NNN}` line, in
numeric order), and run `scripts/check-adr-index.sh`. An amended ADR whose
Status comes to name five or more other ADRs gets its Current Design cell
filled (ADR-613).

Parallel ADR pull requests produce ordinary line conflicts in `INDEX.md`:
all append at the bottom of the table, and two that add to the same part and
theme both append at its end. These conflicts are accepted (CLAUDE.md, "Index
conflicts"). Resolve them when they appear by merging `main`, keeping both
sides' lines in numeric order, then run `scripts/check-adr-index.sh`.

## Cleanup

- After merge: `.github/workflows/adr-reservation-cleanup.yml` deletes every
  reservation branch whose ADR is on `main`.
- If the ADR is abandoned: sessions cannot delete branches. Tell the user to
  delete `adr-reservation/{NNN}` on GitHub. Until then the number stays
  used; never reuse a number you did not reserve yourself.

## Fallback: the workflow cannot be started

Run the script once more. If it still exits 2 and the work must go ahead:

1. take max + 1 from a fresh `origin/main` fetch and
   `git ls-remote --heads origin 'adr-reservation/*'`;
2. say prominently in the PR body that the number is UNRESERVED;
3. just before merge, fetch `origin/main` and list `adr-reservation/*`
   again; if the number was taken, renumber within your own diff.

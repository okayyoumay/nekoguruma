# ADR-577: A Workflow Creates the ADR Reservation Branch

**Date:** 2026-12-26
**Status:** Accepted
**Affects:** `.github/workflows/adr-reserve-number.yml`, `scripts/reserve-adr-number.sh`, `.claude/skills/adr-number-reservation/`, `.github/workflows/adr-reservation-cleanup.yml` (comment), `CLAUDE.md`; amends ADR-119 items 1, 4 and 6 and its Consequences

## Context

ADR-119 reserves an ADR number by creating the branch `adr-reservation/{NNN}` through the
GitHub API, with the GitHub MCP server's `create_branch` tool. Since early December 2026 the
sessions have no GitHub MCP server, and the session proxy refuses `POST .../git/refs` with
403 (writes to that API path are not permitted). The git relay still accepts pushes only to
the session's own branch. No session could reserve a number any more, and every ADR pull
request fell back to ADR-119's unreserved max + 1, which leaves parallel sessions free to take
the same number until the check before merge.

The session can still start a workflow (`POST .../actions/workflows/{file}/dispatches`) and read
runs, jobs and check-run annotations. A workflow's `GITHUB_TOKEN` can create refs.

Alternatives considered:

- **Keep the unreserved fallback.** Detection only: a collision costs a renumber, and the
  check before merge narrows the window without closing it. Rejected as the normal path.
- **Push the reservation branch with git.** The relay refuses other branches, and a push that
  fast-forwards an existing ref would overwrite a reservation instead of failing. Rejected.
- **A workflow started by a `/reserve-adr` comment**, as in the predecessor repository. A
  session would have to post a comment on some issue or pull request for every number, and
  the trigger would need a permission check of its commenter. Rejected in favour of a manual
  dispatch, which only accounts with write access can start.

## Decision

1. **`.github/workflows/adr-reserve-number.yml` creates the reservation branch.** It runs on
   `workflow_dispatch` only, checks out `main`, and does what ADR-119 items 1 and 4 describe:
   candidate = the higher of the highest `ADR-{NNN}-*.md` on `main` and the highest
   `adr-reservation/{NNN}` branch, plus 1; create the ref from `main` through the REST API; on
   `422 Reference already exists` take the next number; after a create, fetch `main` again and
   take the next number if `ADR-{NNN}-*.md` merged meanwhile. It gives up after 25 attempts.
2. **The run names its requester.** The dispatch takes a required `holder` input (letters,
   digits and `._/-`, at most 100 characters), and the run is named `ADR number for {holder}`.
   The reserved number is written as a notice annotation titled `ADR number reserved`, with the
   message `ADR-{NNN} for {holder}`, and in the run's summary. A requester finds its own run by
   name among parallel ones, and checks that the annotation names its holder.
3. **`scripts/reserve-adr-number.sh` is the session's side.** It starts the workflow with a
   holder made of the current branch, the time and a random number, waits up to five minutes
   for the run, reads the annotation and prints the number. Exit status 2 means the workflow
   could not be started, and only then does ADR-119's unreserved fallback apply; exit status 1
   means the run failed or named no number, and the run is examined before a retry, since a
   run that created the branch has used the number.
4. **The skill calls the script.** The `adr-number-reservation` skill no longer computes the
   candidate or creates the ref itself; the procedure has one implementation, the workflow.

## Consequences

- Reservation is atomic again for sessions, at the cost of one workflow run (well under a
  minute of Actions time) per ADR.
- The workflow has to be on `main` before it can be started, so the pull request that adds it
  takes its own number unreserved.
- A workflow run that never starts, or a GitHub Actions outage, sends sessions back to the
  unreserved fallback.
- Nothing stops another account from creating a reservation branch: sessions cannot create
  one, and a person who creates one by hand in the GitHub UI still takes a number atomically.
- The reservation logic now lives in a workflow file; a change to the protocol changes the
  workflow, the script's reading of its annotation, and the skill's description of both.

# ADR-556: Dependabot Auto-Merge Runs on `pull_request` With Raised Permissions

**Date:** 2026-12-21
**Status:** Accepted
**Affects:** `.github/workflows/dependabot-auto-merge.yml`, `.github/instructions/ci.instructions.md`; revises ADR-248 item 3

## Context

ADR-248 turns GitHub auto-merge on for Dependabot's `cargo-minor-patch` group pull request
through `dependabot-auto-merge.yml`, which ran on `pull_request_target`. Its reason was that a
`pull_request` run started by Dependabot gets a read-only token that the `permissions` key cannot
raise.

From 2026-12-02 every run of the workflow ended in `startup_failure`, with no job started, while
the file stayed as it was. The last successful run was on 2026-11-29. The failed runs carry one
annotation: GitHub now blocks `pull_request_target` on public repositories by default and allows
it only where an Actions event policy permits it. So the group pull request no longer got
auto-merge and waited for the maintainer.

GitHub's documentation on Dependabot and Actions now gives these rules:

- A `pull_request` run started by Dependabot gets a token that is read-only *by default*, and only
  Dependabot's own secrets.
- The job's `permissions` can raise that token, and the documentation's own auto-merge example
  runs on `pull_request` with `contents: write` and `pull-requests: write`.
- For `pull_request_target`, the token is read-only only when the pull request's base branch was
  created by Dependabot.

So ADR-248's premise no longer holds.

The alternative was to keep `pull_request_target` and have the maintainer allow it in the
repository's Actions event policy. It was not taken: it reopens, for every present and future
workflow of the repository, the trigger that GitHub blocks because it runs with a write token on
untrusted pull requests, and this workflow does not need it.

## Decision

1. **The workflow runs on `pull_request`.** The job keeps its `permissions` (`contents: write`,
   `pull-requests: write`) and everything else ADR-248 items 3 and 4 give it:
   - its condition on the pull request's author;
   - turning auto-merge off after a push by anyone but Dependabot;
   - selection by group;
   - binding to the commit Dependabot pushed;
   - one run at a time per pull request.
2. **The run uses the pull request's copy of the file**, not main's. This adds no new way to write
   to the repository:
   - A fork's pull request gets a read-only token and no secrets whatever its copy says, so it
     cannot turn auto-merge on.
   - A pull request from a branch of this repository comes from someone who can push already.
   - Dependabot's own pull requests change only manifests, lock files and the versions in
     workflows' `uses:` lines. A Cargo group pull request therefore runs the workflow as it is on
     main. A GitHub Actions update may move this workflow's `fetch-metadata` version, but that pull
     request is not in the Cargo group and gets no auto-merge.
3. **The job still never checks out or runs code from the pull request** (ADR-248 item 4), since
   its token can write.

## Consequences

- The workflow starts again on every pull request. For a pull request whose author is not
  Dependabot the job is skipped, and this is visible on the pull request that changes the
  workflow.
- Whether a group pull request gets auto-merge shows only when Dependabot opens the next one.
- A Dependabot GitHub Actions update that moves this workflow's `fetch-metadata` runs the new
  version with the job's write token in its own pull request, before the maintainer has merged
  it; under `pull_request_target` main's version ran. The 7-day cooldown in `dependabot.yml`
  limits how fresh such a release can be.
- A pull request can now try a change to the workflow before it reaches main, which ADR-248's
  consequences ruled out. It cannot turn auto-merge on unless Dependabot opened the pull request.

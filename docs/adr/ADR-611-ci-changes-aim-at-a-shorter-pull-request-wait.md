# ADR-611: CI Changes Aim at a Shorter Pull-Request Wait

**Date:** 2027-01-01
**Status:** Accepted
**Affects:** `.github/instructions/ci.instructions.md` ("PR wait time", "Coverage kept")

## Context

The review guidelines for CI asked for fewer GitHub Actions minutes, not a shorter wall-clock
time, and flagged any change that raised the total: new parallel jobs, matrix entries, or a
main-only job run on pull requests. That rule came from a time when the repository's minutes
were billed, Windows minutes at twice the Linux rate (ADR-227 gives that as one of its reasons).

Two later rules pull the other way. The backlog counts work that shortens the pull-request CI
run as a development-process item (`work/README.md`), and the maintainer asked for pull-request
CI to finish in about five minutes. The repository is now public, and GitHub does not bill
minutes on its standard runners for public repositories, so the minutes rule guarded a cost that
no longer exists while it blocked changes that would shorten the wait.

## Decision

1. The goal of CI changes is a shorter wait on pull requests: the time from a push until every
   required check has ended. The longest required job of the run decides it.
2. A review finding on CI cost is a change that lengthens that wait: a step added to the longest
   job, a new job or matrix entry expected to run longer than it, a job that newly runs on pull
   requests that skipped it and is expected to run longer than their longest job, losing the
   documentation-only skip, or dropping build caching. Adding jobs or minutes is not a finding
   by itself.
3. The steps that keep the longest job (`core-windows` today) narrow on pull requests stay, and
   widening them stays a finding. Jobs that run on main only are a finding on pull requests only
   when they would outlast the longest job.
4. What keeps a check that is the only run of its kind (the `vcan` step, the `serialized-calls`
   run, `agent-release`, `fuzz`, `miri`, `web-e2e`) is a coverage rule of its own, not a cost
   rule: dropping or narrowing such a check is still a finding.
5. Widening the pull-request trigger of `deps-audit` (ADR-509) is no longer a finding: the job
   compiles nothing and ends well before the longest job. Building the workspace in it still is,
   since that would make it a long job.

## Consequences

- Earlier ADRs that name Actions minutes as a reason (ADR-227 and the CI ADRs after it) keep
  their decisions, which rest on other reasons as well; their minutes reasoning no longer
  guides new CI changes.
- Which job is longest comes from measured run times, so a reviewer reads it from the pull
  request's own run, or from a recent one when the change adds the run.
- If the repository becomes private again, minutes are billed again and this goal is to be
  judged anew.

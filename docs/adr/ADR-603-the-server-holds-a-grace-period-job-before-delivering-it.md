# ADR-603: The Server Holds a `gracePeriod` Job Before Delivering It

**Date:** 2026-12-30
**Status:** Accepted
**Affects:** design 5.1, 5.3, 6.3; `db/migrations/0036_confirmation_grace.sql`, `db/README.md`; `crates/server` (`jobs`, `job_queue`), `crates/server/docs/ngr-server.md`; `api/openapi.yaml` (`Job.graceEndsAt`, `START_DEADLINE_WITHIN_GRACE`); `web/` (the job view's countdown); supersedes part of ADR-477; annotates ADR-476, ADR-487 and ADR-488

## Context

A job's confirmation level was recorded at creation and nothing acted on `gracePeriod` (ADR-477):
a configuration value write was delivered at once, with no time in which the person who asked for
it could stop it. On-site approval is held by the agent after delivery (ADR-559, ADR-564), but a
grace period asks nobody at the vehicle for anything.

## Decision

1. **The server holds the job.** A job whose level is `gracePeriod` is not delivered before its
   grace period ends. The agent learns nothing of the period, and a job cancelled during it never
   reaches an agent.
2. **The period is a product value beside the level.** `confirmation_defaults.grace_seconds` is
   60 for each `gracePeriod` row (`runSequence`, `writeSettings`) and null for every other level,
   which a `CHECK` keeps. Nothing else changes it.
3. **It is counted from creation on the database's clock.** The creating transaction reads the
   seconds with the level and writes `jobs.deliver_after` as the statement's time plus them. The
   queue's take leaves a job whose `deliver_after` is ahead, so it stays `received` with no
   attempt and no mark, and the hold is kept over a restart with no state in the server. The period
   counts from the start of the creation's statement that reads the level (`statement_timestamp`),
   so a slow signature or a wait for a lock later in the same transaction shortens the window
   slightly.
4. **The start deadline still runs from creation.** The period is inside it. A request whose
   start deadline is less than 10 seconds after the end of the period
   (`GRACE_DELIVERY_MARGIN_SECS`) is refused with 422 and `START_DEADLINE_WITHIN_GRACE`, with
   nothing written and the key free. A deadline just after the period would be accepted and then
   almost never met: the queue looks for work every 2 seconds, and the agent refuses a deadline
   its own clock, which may differ from the database's, has reached. The margin covers several
   queue periods and that difference. The default deadline, 900 seconds, is well past it; a
   request that names the least allowed deadline, 60 seconds, for such a job is refused.
5. **Only a cancel ends the period early.** A held job was never put on a connection, so the
   cancel's existing branch for such a job ends it `cancelled` (ADR-568, ADR-569). There is no
   route or setting that skips the wait.
6. **No new state.** The job is `received`, as any job not yet delivered is. The `Job` document
   gains `graceEndsAt`, present on a job that had a period, also after it has passed.

A new job state was not taken: the states are what the agent reports and what ends a job, and
every reader of them would have to learn one that only changes what the queue does. A timer in
the server was not taken: it would lose the hold at a restart and need a second delivery path.

## Consequences

- A configuration value write starts at least 60 seconds after it is created; delivery follows
  the end of the period within one period of the queue (2 seconds).
- The vehicle lock of a job that names a VIN is held during the period, as for any open job
  (ADR-480).
- Jobs created before the migration have no `deliver_after` and are not held. Adding the nullable
  column changes the catalog only and rewrites no row, so the migration is safe in one
  transaction.
- A test that runs a `gracePeriod` job end to end moves `deliver_after` into the past in the
  database.

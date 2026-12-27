# ADR-589: An Hourly Pass Removes a Job's Failure Detail and Events Past Its Retention Date

**Date:** 2026-12-27
**Status:** Accepted (items 2, 3 and 7 extended by ADR-590: the job batch also removes the job's objects, log requests and dataset, and the mark covers them)
**Affects:** design 4.3, 5.3 and 8.11; `crates/server` (`job_retention`, `retention_pass`, `dataset_retention`, `retention_settings`, `agent_events`, `audit`, `lib`), `db/migrations/0031_job_detail_retention.sql`, `db/README.md`, `crates/server/docs/ngr-server.md`

## Context

Design 4.3 names a second retention pass, apart from the dataset pass of ADR-588. It nulls a job's failure detail (`jobs.failure_detail`, ADR-481) and deletes the agent events stored for the job (`agent_events`, ADR-479) once the job's retention date has passed. ADR-557 puts the job's `result` and `commLog` objects and its log request rows in the same step; this ADR does not cover them. Until now no pass removed the detail or the events, so both stayed for ever.

Several facts shape the pass:

- **Job rows stay.** Nothing deletes a job's row, so the set of ended jobs grows without limit. An hourly query that probed every ended job would grow with it.
- **An ended job can change again.** An agent's report can reopen a job that a deadline ended (ADR-520 item 6) or move one that the agent's `needsOnSiteRecovery` ended (ADR-569). A terminal report can end such a job a second time without a reopen between. The end writes a failure detail and a new date.
- **Some events have no dated job.** The event table keeps an event whose job ID is not a canonical UUID, and one that names a job the server does not know (job IDs are chosen by the client). An agent that was offline past a job's date can still deliver its events.
- **The cursor is fixed.** It names the highest number stored, and a repeat of a deleted row is answered with the cursor (ADR-479).

## Decision

1. **The pass.** One task on every server instance runs a pass when the server starts and then hourly, beside the dataset pass. Like that pass, it judges a job by its `retain_until` against the database's UTC date, `(now() AT TIME ZONE 'UTC')::date`: a job is kept through its date, and a job without a date is kept.
2. **Job batches.** For each tenant, the pass works in READ COMMITTED transactions with the 5-second lock and statement timeouts. Each transaction does the following:
   - It takes the tenant's retention-setting lock in its shared form, as a statement of its own (ADR-587 item 4).
   - It locks at most 1000 jobs whose date has passed and that carry no mark, with `FOR NO KEY UPDATE SKIP LOCKED`, in the order of their end: a later end never has an earlier date, so the oldest date comes first.
   - A partial index over the unmarked ended jobs, keyed on the tenant and `finished_at`, serves the search. The query bounds `finished_at` from the setting's months, and `retain_until` before the date still decides. The index is not on `retain_until`, because the recomputation of dates (ADR-587) rewrites that column for every ended job. With an index on it, none of those updates could stay in their page without new index entries (a HOT update), and the recomputation over 200,000 ended jobs took about three times as long where pages had room (1.4 s against 3.6 s). The recomputation never writes `finished_at`.
   - It deletes their events by tenant and job ID, whichever agent sent them, nulls their failure detail and sets the mark `jobs.details_removed_at`.
   - It commits whenever it marked a job, even when it removed nothing. A job with no events and no detail, such as a cancel that was never sent, is marked so that it is not locked again every hour ahead of the jobs behind it.
   - The tenant's part goes on while a transaction was full and marked at least one job.
3. **The mark.** A marked job is never a candidate again. A change of the retention setting rewrites the dates of ended jobs and leaves the mark. A CHECK limits the mark to a job that has ended and has no failure detail.
   - Only the event store's three writes that change an ended job clear the mark, in the same statements: the move after `needsOnSiteRecovery`, the reopen after a deadline's end, and an end. These run under the job's row lock, which conflicts with the batch's lock.
   - A job those writes open or end again is removed once more at its new date.
   - The server's own ends (expiry, key sweep, refusals, `reconcile`, an unsent cancel) touch only jobs that have not ended, so they never meet a mark.
4. **Events dated by their receipt.** Some events have no unmarked job row of the tenant:
   - an event with no job ID;
   - an event that names no job of the tenant;
   - an event that names a marked job: the mark's batch deleted the job's events, so such an event was stored after it.

   These are kept until the UTC date of `received_at` plus the tenant's months, computed as a job's date is, and go from the day after. Without a setting they are kept. An event of a job that exists, carries no mark and has no date (the job has not ended) stays until the job has a date. The test of "no unmarked job row" is made at deletion time, so an event of a job that is reopened goes with that job again. Each tenant's receipt-dated events are deleted after its job batches:
   - in transactions of their own, with the same shared lock;
   - at most 1000 events per transaction, locked with `FOR UPDATE SKIP LOCKED`, and repeated while full.

   The event store does not lock or update stored events, so a deletion between its read and its answer changes nothing.
5. **The cursor.** No deletion moves `agent_event_cursor`. A repeat of a deleted event, whatever its text, is answered with the cursor.
6. **The audit row.** Each committed transaction that removed something writes one `retentionJobDetailsRemoved` row. It holds no operator, agent, job or VIN, and its detail holds counts and dates only.
   - Every row has the same five keys: `events` (of the batch's jobs), `eventsWithoutJob`, `failureDetails` (nulled), `oldestRetainUntil` and `newestRetainUntil`.
   - **Job batch:** `eventsWithoutJob` is 0, and the dates are those of the jobs it marked.
   - **Receipt-dated batch:** `events` and `failureDetails` are 0, and the dates are the dates computed from the events' receipt.
   - A transaction that removes nothing, a job batch that only marks included, writes no row.
7. **What stays.** This pass leaves the job's row, its codes and every other column, its objects and their rows, its request rows, its dataset (which ADR-588's pass handles), and every audit row stay. The `Job` document does not change: it never showed the failure detail (ADR-481 item 8), and it does not show the mark.

### Locks

- **The pass waits for the setting's lock while it holds nothing, and for nothing that waits for it.** It skips held job rows, and a receipt-dated batch skips held event rows. A job batch's delete of its jobs' events can wait for an event row that a receipt-dated batch of another instance holds; that batch waits for no job row, so no cycle forms.
- **The event store waits for a batch that holds its job's row.** The store locks the agent's cursor row and then the job row, so it waits until the batch ends, within its own 5-second lock timeout. The batch waits for nothing the store holds, so no cycle forms.
- **A change of the setting excludes the pass.** It takes the setting's lock in the exclusive form.
- **Other passes skip each other's rows.** The dataset pass and a second instance of this pass skip what the other holds. A job and its dataset share a date, so one pass can skip a job the other holds, and that job waits for the next hour.

## Consequences

- **The failure detail and events go at the date even when the job can still change.** This includes a job left waiting for on-site recovery past its date. If it is reopened later, it runs on without them, and its new events are its own again.
- **A late event of a job already cleaned stays one full period from its receipt.** Deleting it at the next pass would need a job-row lock for every stored event that names a job, and two agents naming each other's old jobs could then deadlock.
- **Events of a job that never ends stay as long as the job is open.** The receipt rule does not reach them.
- **A very large job can block its tenant.** A job whose events take longer than the 5-second statement timeout to delete fails its batch every hour, and as the oldest job it holds up its tenant's removal. This is measured and left for later, as the dataset pass's slow batches are (ADR-588).
- **A change of the setting costs a little more where pages are full.** The partial index on `finished_at` leaves the recomputation's in-page updates possible. Where pages are already full, so that no update stays in its page anyway, the recomputation over 200,000 ended jobs took about 0.3 s longer (4.5 s against 4.2 s), close to its 5-second limit (ADR-587).

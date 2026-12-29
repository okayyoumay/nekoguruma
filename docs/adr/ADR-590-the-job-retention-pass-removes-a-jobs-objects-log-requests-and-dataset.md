# ADR-590: The Job Retention Pass Removes a Job's Objects, Log Requests and Dataset

**Date:** 2026-12-27
**Status:** Accepted (item 1 extended by ADR-597: the dataset removal also deletes the datasets' change-feed rows)
**Affects:** design 4.3, 8.11 and 14.3; `crates/server` (`job_retention`, `dataset_retention`, `uploads`, `upload_cleanup`, `comm_log_uploads`, `job_results`, `datasets`, `jobs`, `audit`, `lib`), `db/migrations/0032_job_object_retention.sql`, `db/README.md`, `api/openapi.yaml`; amends ADR-589 items 2, 3 and 7, ADR-557 item 2, ADR-533 item 2, ADR-531 item 1 and ADR-508 items 2 and 3

## Context

ADR-557 makes a job's result a record kind. Once the job's date has passed, a retention pass removes three things together, in the step that nulls the job's failure detail and deletes its events (ADR-589):

- the job's `result` and `commLog` objects;
- its communication-log request rows;
- its `procedure` dataset, whose chunk names the `result` object (ADR-583 item 8), when ADR-588's pass has not removed it already.

Three things make this harder than ADR-589's step:

- **The object store is outside the database.** A transaction cannot delete a row and its object together. ADR-533's cleanup aborts only unfinished uploads whose key no row names, so a finished object whose row is gone would never be removed.
- **Some writers add rows without the job's row lock.** A data-channel begin inserts an upload row, and an operator's log request inserts a request row. Neither takes a lock that conflicts with the batch's, so either could add a row to a job the batch has just marked.
- **Upload rows have states that are still in flight.** An `open` row that its agent abandoned is touched by nothing: the cleanup protects its key, and the completion pass reads only `completing` rows.

## Decision

1. **The job batch.** ADR-589's job batch keeps its transaction, its lock on the setting and its candidates. After it locks the jobs, it runs these statements in order:
   1. Moves to `removing` the `open` upload rows of those jobs that are more than 24 hours old. The move commits only with the batch, so when no job is kept it waits for a later batch.
   2. Keeps the jobs that have no `open` or `completing` row left. A job with a younger `open` row or with a `completing` row is left for a later pass. Its other rows stay as they are, and the job stays unmarked.
   3. Locks the kept jobs' `procedure` datasets, waiting for them rather than skipping them, so that this pass and the dataset pass cannot each keep leaving the other's rows.
   4. Moves the kept jobs' `finished` and `failed` upload rows to `removing`, clearing `finished_at` and the result's verdict.
   5. Deletes their communication-log request rows.
   6. Removes their datasets with the dataset pass's own statement. This cascades to chunks, work records and annotations, clears `jobs.dataset_id` and sets `jobs.dataset_removed_at`.
   7. Runs ADR-589's removal of events and failure detail, sets the mark, and writes the audit row.

   The dataset removal and the mark are separate statements, because one statement cannot write a job's row twice. The batch commits whenever it kept a job. Within a pass, each batch starts after the last job the one before it locked (by end time and ID), and the tenant's job batches go on while a batch was full, whether or not it kept a job. Jobs that wait can therefore never hold up the due jobs behind them.
2. **`removing` is the durable intent to delete.** A `removing` row is absent to every reader:
   - the result and dataset reads;
   - the upload routes, which answer 404 as for an unknown upload;
   - the completion task, the status route and the per-slot upload count (ADR-531);
   - the scope of a log request;
   - the partial unique index of live rows, so that a job opened again can begin a new upload in the same slot.

   ADR-533's cleanup no longer treats a `removing` row's key as named, so it also aborts that key's unfinished upload. A read that finds the row and then finds the object gone reads the row once more and answers 404, not a damaged object.
3. **The sweep.** After commit, the pass's own task works through the `removing` rows, at the start of each pass and again after its batches:
   - It goes in keyset pages of 500.
   - For each row, it deletes the store object, which also aborts its uploads; an object already gone counts as deleted. Then it deletes the row.
   - A cut at any point is safe to repeat, because the row is written before the store is called.
   - It keeps its place across passes in the server's memory, so the next pass starts after the row where the last one stopped and goes round once; a restart starts from the first row.
   - It ends after three store failures in a row, warning under a gate of its own, and the pass then counts as failed.
   - With no store configured, the rows wait.

   The stop ends the sweep with the task.
4. **The mark now covers everything.** `jobs.details_removed_at` now means that everything this pass removes of the job is gone or is in a `removing` row.
   - Migration 0032 clears the mark on jobs that ADR-589 marked and that still have an upload row, a request row or a `procedure` dataset, so the pass takes them again.
   - Their late events, now the job's again, go with that batch rather than at their receipt date.
   - An instance of the earlier build must be stopped before the first instance of this build starts: an older instance would mark jobs with the earlier meaning.
5. **No new row on a marked job.** A transaction that adds a removable row to a job takes the job's row in a mode that conflicts with the batch's lock, and refuses a marked job:
   - **The data-channel begin** locks the job `FOR SHARE` in its insert transaction. For a marked job it answers 404, as for an unknown job, and aborts the upload it began.
   - **The log-request POST** locks the named jobs `FOR SHARE` in ID order before it writes, and judges their end and their mark from that locked read. For a marked job it answers 422 with `JOB_RETENTION_PASSED`.
   - **The scope document** (the GET, which writes nothing and locks nothing) shows such a job as not requestable.
   - The three writes that clear the mark (ADR-589 item 3) make the job a candidate again, so the refusal keys on the mark and not on the date, which a change of the setting moves.
6. **The audit row.** `retentionJobDetailsRemoved` gains counts of `objects`, `commLogRequests`, `datasets`, `workRecords` and `annotations`. An `open` row moved to `removing` in a batch that kept another job is counted in `objects`, even though its own job is left.
7. **`retainUntil`.** The `Job` and `Dataset` documents show their date as `retainUntil` (`YYYY-MM-DD`). The record is kept through that day. The field is absent when there is no date, and from a marked job: a change of the setting rewrites a marked job's date too, and the date would then promise a result that is gone.

## Consequences

- **An object can outlive its row's state change.** It stays in the store for as long as the sweep takes, and longer while the store fails.
- **The sweep can delay the batches.** It is sequential, and each delete is a store round trip: about 12 ms per object on the local object server. A large backlog waits for the sweep that starts a pass.
- **The agent keeps a refused upload.** The agent keeps a begin that was refused with 404 in its ledger for good. 404 is still the right answer, because a begin can arrive before the report that reopens the job.
- **Some jobs wait.** A job with a young `open` row or a `completing` row waits for a later pass. One whose `open` row is never used goes once that row is 24 hours old.
- **Both passes can remove a job's dataset.** Each audit row says which pass removed it.
- **The two passes tick together.** A dataset batch that holds the datasets close to the 5-second lock timeout makes the job batch's wait time out. That tenant's job batch then fails for the hour, with a warning, and goes on at a later pass.
- **Request rows are locked in one order.** The batch's delete of request rows and the request task's updates of several rows lock them in the order of tenant, job and generation, so they wait for each other instead of deadlocking.

# ADR-588: An Hourly Pass Removes Datasets Past Their Retention Date

**Date:** 2026-12-27
**Status:** Accepted (item 5 extended by ADR-597: the removal also deletes the change-feed rows of the datasets)
**Affects:** design 4.3 and 4.3.1; `crates/server` (`dataset_retention`, `datasets`, `jobs`, `audit`), `db/migrations/0030_dataset_retention.sql`, `db/README.md`, `api/openapi.yaml`; amends ADR-557 item 2 and ADR-583 item 8

## Context

Design 4.3 gives every record kind a retention period, and ADR-587 writes the date on a job and on its `procedure` dataset, but nothing removes an expired dataset or what is made about it. ADR-583 item 8 ties the dataset's removal to that of the `result` object, which has no pass of its own. `dataset_chunks` had no foreign key, so removing a dataset would have left its chunk rows.

The pass runs beside the writers of the same rows: a creation of a work record or annotation holds its dataset, an item write holds its record, the ingest and the job's ends hold the job's row, and a change of the retention setting rewrites jobs and then datasets (ADR-587). The server elects no leader, so every instance runs every pass.

## Decision

1. **The pass.** One task on every server instance passes when the server starts and then hourly. It removes the datasets, of any kind, whose `retain_until` is before the database's UTC date, `(now() AT TIME ZONE 'UTC')::date`: a dataset is kept through its date, whatever the session's time zone, and one without a date is kept. The server process's clock only paces the task.
2. **Transactions.** The pass reads, without locks, the tenants with such a dataset, and removes each tenant's in READ COMMITTED transactions of at most 1000 datasets, oldest date first, with the 5-second lock and statement timeouts. It goes on for a tenant while a transaction locked 1000 candidates and removed at least one of them, so a candidate it leaves (item 3) does not end the tenant's part early. A transaction that fails is undone whole, ends that tenant's part of the pass and is warned about at most once a minute; the other tenants are not affected and the next pass tries again.
3. **Locks.** A batch takes the tenant's retention-setting lock in the shared form, as a statement of its own, so that no change of the setting runs beside it and the dates it judges are the committed ones (ADR-587 item 4). It then locks the candidate datasets (`FOR UPDATE SKIP LOCKED`) and their jobs' rows (`FOR NO KEY UPDATE SKIP LOCKED`), and leaves a dataset whose job row it did not get. The row of a dataset so left stays locked until the transaction ends: a writer that wants it, such as the creation of a work record, waits for the rest of the batch, under its own 5-second lock timeout, and no cycle forms, since the batch never waits for the holder of that job's row. The batch waits only for the setting's lock, while it holds nothing, and for record rows, which an item write holds while it waits for nothing the batch has. Waiting for datasets and then jobs would cycle with the recomputation, which locks jobs and then datasets, and with a transaction that holds several jobs' rows (ADR-487 skips held rows for the same reason).
4. **The mark.** The removal clears `jobs.dataset_id` where it named the removed dataset and sets `jobs.dataset_removed_at`, in the same statement. A CHECK keeps the mark from a row with `dataset_id` or `dataset_error`. The ingest leaves a marked job alone in every one of its statements' conditions; the CHECK alone would fail the agent's event, which it sends again for good (ADR-583 item 5). Without the mark a removed job would look like one whose dataset was never made. The `Job` document shows it as `datasetRemovedAt`.
5. **What goes and what stays.** Chunks (by the foreign key migration 0030 adds), work records with their items and history, and annotations go by cascade. The job's row and its other columns, its stored objects and their rows, its request rows, its events and every audit row stay, those of a job that wrote to the vehicle included.
6. **The audit row.** Each committed batch writes one `retentionRecordsRemoved` row in its transaction, with no operator, agent, job or VIN, and a detail of `datasets`, `workRecords`, `annotations`, `oldestRetainUntil` and `newestRetainUntil`: no ID and nothing that was removed. A batch that removes nothing writes none.

### Cases

| Case | Outcome |
|---|---|
| `retain_until` is today (UTC) | Kept |
| `retain_until` is earlier | Removed with everything under it; the job is marked |
| No date (no setting, or the setting removed) | Kept |
| A job without a dataset, however old | Untouched; no mark, no audit row |
| A dataset of another kind, or of no job | Removed on its own date |
| A result that finishes after the job's date has passed | The dataset is made with that date and removed by the next pass |
| The end or the upload of a marked job | No dataset and no `dataset_error`; the transaction succeeds |
| A record or annotation is being made | The dataset is left for the next pass; the creation succeeds |
| The batch holds the dataset first | A creation or item write waits, then 404; if the batch rolls back, it succeeds |
| An item is being written | The batch waits for it, and then removes the record; the write succeeds |
| The job's row is held | The dataset is left for the next pass, locked until the batch ends; the pass goes on to the other datasets |
| A change of the setting runs | The batch and the change wait for each other; what was removed stays removed |
| Two instances pass at once | They take different datasets |
| A batch fails or the server stops | The open batch rolls back; committed ones stay |

## Consequences

- A wrong `PUT` of the retention setting, or a first setting that moves old jobs' dates into the past, removes datasets, work records and annotations within about an hour, and nothing restores them.
- The run's values stay readable at `GET /v1/jobs/{jobId}/result` after the dataset is gone, for as long as the `result` object stays.
- A dataset whose row or job row is held at the time of a pass waits an hour. If every candidate of a transaction is left, the tenant's part of the pass ends there, so as many held jobs as the limit at the oldest dates hold back the newer datasets until they are released.
- A batch must finish inside the 5-second statement timeout; one that always exceeds it removes nothing for its tenant, every hour, and only the warning says so. In one measurement on a throwaway test cluster (`fsync` off, on a development machine), batches of 1000 datasets with about 100 child rows each (10 records with 4 items and 4 history rows each, 9 annotations and one chunk) took 0.17 to 0.20 seconds.
- A pass reads `datasets` sequentially for the tenants and for each batch. No index on `retain_until` is added, since a change of a setting would write an index entry for every dataset, inside the same 5 seconds. A pass with nothing to remove over a million datasets took 44 to 70 milliseconds in the same measurement.
- A change of a setting that waits behind a batch holds back the ends of that tenant's jobs for as long (ADR-587).
- A later removal of datasets, such as a VIN deletion, gets the chunk rows by the cascade but must set the mark itself.

Rejected: a waiting `DELETE` (the cycles of item 3); one transaction for all tenants, where one tenant's failure would stop every other; a leader or a pass-wide advisory lock, which skipping held rows makes unnecessary; one audit row for a whole pass, written apart from the removal it records.

# ADR-604: A VIN Deletion Erases What Was Held When It Was Requested, Job by Job in the Background

**Date:** 2026-12-30
**Status:** Accepted
**Affects:** design 4.3, 15.2 and 16.2; `db/migrations/0037_vin_deletion.sql`, `db/README.md`; `api/openapi.yaml`; `crates/server` (`vin_deletion`, `job_retention`, `uploads`, `comm_log_uploads`, `job_results`, `jobs`, `job_state`, `agent_events`, `job_queue`, `audit`, `lib`), `crates/server/docs/ngr-server.md`; `docs/glossary.md`; settles ADR-557 item 3 and revises ADR-480 item 7; revises ADR-520 item 6 (a redacted job is not reopened); annotates ADR-477, ADR-484 and ADR-567; `api/asyncapi.yaml`, design 5.1, 5.3, 5.6, 6.8 and 8.8

## Context

Design 4.3 and 16.2 require that a VIN can be deleted on request while job execution records are kept with only the VIN redacted. ADR-481, ADR-557 and ADR-583 say what goes with a job (its events, failure detail, objects, log requests and dataset, before its VIN is redacted); ADR-557 item 3 left the route to be designed with the handling.

The server holds a VIN in `jobs.vin`, `audit_log.vin`, `datasets.vin`, `job_checkpoints.vin` and `vehicle_locks.vin`, and in two values derived from it: `jobs.request_hash`, against which a known VIN can be tested, and `jobs.signed_job`, the signed instruction, which carries it. A vehicle's jobs may be running when the request arrives, and new work on the same vehicle may be created while it is being carried out.

## Decision

1. **The routes.** An administrator with no scope asks with `POST /api/v1/vin-deletions` for its own tenant and reads the request with `GET /api/v1/vin-deletions/{id}`. The answer is 202 with an ID, a state (`pending`, `waiting`, `completed`), counts and times, and never the VIN. Making a request writes `vinDeletionRequested` (requester, request ID, number of targets). Neither a log line nor an audit row holds it or a value derived from it.
2. **A request targets what is held when it is made.** Its transaction records the tenant's jobs that name the VIN (`vin_deletion_jobs`) and the time. A job created afterwards with the same VIN is created normally and is not a target; it needs a request of its own. While a request is in progress, another for the same tenant and VIN answers it, so later jobs can be targeted only once it has completed. (The maintainer's decision: the request erases what was held when it was asked.) "Afterwards" means after the request's transaction: the request takes a transaction advisory lock of the tenant and VIN exclusively before it reads the jobs, and a creation of a job with a VIN takes it shared before it inserts, while it holds no row lock, and keeps it to its commit. A creation that began before the request is therefore targeted, and the two cannot deadlock. The key is a hash that PostgreSQL holds in memory while the lock is held; nothing derived from the VIN is stored.
3. **A target that has not ended is waited for** (the maintainer's decision). The request is accepted, the job is left whole, and the request is `waiting`. A job with an upload that may still finish is left too, by the retention pass's rule (ADR-590), so that no object arrives after its job is redacted.
4. **Each job is redacted in a transaction of its own.** It removes the job's details with the function the retention pass uses (ADR-589, ADR-590), so the job is marked with `details_removed_at`, and then nulls the `vin` of the job's audit rows and the job's `vin`, `request_hash` and `signed_job`, and sets `jobs.vin_redacted_at`. The redaction is a null, not a placeholder (the maintainer's decision). `jobs.signed_job` becomes nullable, and a CHECK allows the null only beside `vin_redacted_at`.
5. **The request completes when nothing of its jobs is left**, the stored objects included: a request stays `pending` while a `removing` row of a target remains. The completion removes the datasets of the VIN that have no job and nulls the VIN of the audit rows without a job, both only where they were stored before the request, and of any audit row of a target that still holds it (a writer that ran beside the job's redaction can have copied it). It does so in batches, a transaction each, so that no statement grows with the number of rows; the transaction whose batches are not full nulls `job_checkpoints.vin` of the targets; deletes the vehicle's lock; writes `vinDeletionCompleted` (requester, request ID and time, counts of everything removed or redacted); and drops the VIN from the request's own row, which holds it until then so that the work can resume.
6. **The vehicle's lock is deleted unless a job that is not a target and has not ended holds it**, whether or not that lock has expired. A later job's lock is never removed.
7. **One task on every server passes at start and then every 10 seconds.** Everything it needs is in the rows. A job transaction takes its locks in the retention batch's order: the tenant's retention-setting lock (shared), the job's row (`FOR NO KEY UPDATE SKIP LOCKED`), then the dataset, log request, upload and event rows. It therefore forms no cycle with the retention passes, the event store or a second server; a held job is taken at a later pass.
8. **A redacted job stays readable without its instruction.** A read of its result answers `RESULT_NOT_AVAILABLE`, its communication-log scope shows the only ownership generation the server issues and is not requestable, and an upload for it is refused as for an unknown job.
9. **A redacted job is final** (the maintainer's decision). No later report opens or ends it, including the two ends ADR-520 item 6 lets a report replace: the vehicle lock is keyed by the VIN, so a reopened redacted job would run with no lock and no record of the conflict. A report other than `received` changes nothing of the job, writes a `jobReportAfterVinDeletion` audit row with the job ID and the reported state, and is warned about. While the reported state is not an end, the server queues `cancelCommand` for the job on the agent's connection, once per report: the job is finished, so the cancel delivery task (ADR-568) does not resend it, and the control protocol is unchanged. The agent judges the cancel as any other (design 5.6).

Rejected:

- **Refusing a request while a job of the VIN has not ended.** The caller would have to watch the jobs and ask again.
- **Targeting whatever names the VIN at each pass.** A vehicle in regular use could keep a request from ever completing, and work created after the request would be erased without being asked for.
- **Deleting inside the request.** The store's deletions are not part of a transaction and the work can exceed the statement timeout.
- **Reopening a redacted job without a lock.** The server would show a job as running on a vehicle it cannot name, and a second job could be created for that vehicle with no conflict recorded.
- **An index on `jobs.vin`.** Building it in the migration would block writes to `jobs` while it scans the table. The creating transaction reads the tenant's jobs instead.

## Consequences

- The request that created a redacted job no longer replays it: with no hash, the same key answers 422 as for another request.
- A target that never ends keeps the request `waiting` without limit, and keeps the VIN in the request's row.
- Events that name no job, or a job the server does not know, are out of reach, since only their text could say whose they are; retention removes them by date.
- An event that arrives for a redacted job afterwards is new data and is not deleted by the request; retention removes it by date. The job's row keeps the end it had, even when the agent goes on running the job, so the operator sees that only in the audit log and the server's warnings.
- A recovery run on a redacted `needsOnSiteRecovery` job is cancelled too, unlike one on a reopened job (ADR-569). A cancel that is not queued or is lost is sent again only at the job's next report.
- A request on a tenant with so many jobs that the read of its targets exceeds the statement timeout is 503.
- A store that keeps refusing a deletion, or a server without a store, keeps the request `pending`.
- The migration rewrites and scans no row of a growing table: the new column has no default, dropping `NOT NULL` changes the catalog, and the new CHECK is `NOT VALID`.
- The deletion covers what the server's database and object store hold, not their backups or the database's own logs.

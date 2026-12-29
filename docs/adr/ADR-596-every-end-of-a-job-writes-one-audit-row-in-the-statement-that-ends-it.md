# ADR-596: Every End of a Job Writes One Audit Row in the Statement That Ends It

**Date:** 2026-12-29
**Status:** Accepted
**Affects:** design 5.6, 8.2.3; `crates/server` (`audit`, `agent_events`, `job_expiry`, `job_queue`, `jobs`, `reconcile`), `crates/server/docs/ngr-server.md`, `db/README.md`; revises ADR-487 item 5; extends ADR-484 and ADR-568

## Context

A job's creation writes its audit row (ADR-484), and so does an operator's cancel request (ADR-568), but nothing records how a job ended. ADR-487 item 5 left the job-end rows as separate work, so the audit record of a job has nothing of its outcome: neither the end the server applies from an agent's report nor any of the ends the server makes itself (a start deadline or run limit, a cancel of a job never sent, a reconciliation, the retired-key sweep, an instruction too large to send, a command the agent refused).

## Decision

1. **One action.** Every end writes one `audit_log` row with the action `jobEnded`. Its `detail` holds the end state, the failure code when there is one, and `endedByServer` (`true` for an end the server made itself, `false` for one it applied from the agent's report). It never holds the VIN or the agent's failure detail.
2. **Copied from the job's row.** The tenant, agent, job, VIN column and confirmation level are those of the job's row, as for `jobCreated` (ADR-484). No operator ended the job, so `operator_id` is NULL; the audit schema has no actor kind, and `endedByServer` tells the two sources apart.
3. **In the statement that ends the job.** Each ending statement updates the job in a common table expression and inserts the row from it (`audit::insert_job_ended!`), so neither the end nor its row is committed without the other.
4. **Only a change of the end.** A report or a pass that leaves the job's end state as it was writes no row. An agent's `expired` after the server's own expiry keeps the server's row alone. A job that is reopened and ends again writes a row for each end.
5. **A sweep with nothing to end does not run.** The delivery pass runs the retired-key sweep only when a tenant has a job it may end. With none, the statement ended nothing before, and it no longer takes a lock on `audit_log` for each pass of the task it shares with the agent event store.

## Consequences

- An audit reader sees every outcome of a job, and which side made it, without reading the job.
- A cancel of a job never sent writes both `jobCancelRequested` and `jobEnded`.
- The rows grow with the number of ends, one per job in the common case; their retention is that of the other audit rows.
- ADR-487's consequence that no audit row tells anyone a job expired no longer holds; its other parts stand.

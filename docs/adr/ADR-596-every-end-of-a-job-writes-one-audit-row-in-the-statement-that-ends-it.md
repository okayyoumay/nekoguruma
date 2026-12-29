# ADR-596: Every End of a Job Writes One Audit Row in the Statement That Ends It

**Date:** 2026-12-29
**Status:** Accepted
**Affects:** design 5.6, 8.2.3; `crates/server` (`audit`, `agent_events`, `job_expiry`, `job_queue`, `jobs`, `reconcile`), `crates/server/docs/ngr-server.md`, `db/README.md`; revises ADR-487 item 5; extends ADR-484 and ADR-568

## Context

A job's creation writes its audit row (ADR-484), and so does an operator's cancel request (ADR-568), but nothing records how a job ended. ADR-487 item 5 left the job-end rows as separate work, so the audit record of a job has nothing of its outcome: neither the end the server applies from an agent's report nor any of the ends the server makes itself (a start deadline or run limit, a cancel of a job never sent, a reconciliation, the retired-key sweep, an instruction too large to send, a command the agent refused).

## Decision

1. **One action.** Every end writes one `audit_log` row with the action `jobEnded`. Its `detail` holds the end state, the failure code when there is one, and `endedByServer` (`true` for an end the server made itself, `false` for one it applied from the agent's report). It never holds the VIN or the agent's failure detail.
2. **Copied from the job's row.** The tenant, agent, job, VIN column and confirmation level are those of the job's row, as for `jobCreated` (ADR-484). An end applied from a report also holds the event's device time in `agent_reported_at` (design 16.3), as an on-site decision's row does; it is NULL for the server's own ends. No operator ended the job, so `operator_id` is NULL; the audit schema has no actor kind, and `endedByServer` tells the two sources apart.
3. **In the statement that ends the job.** Each ending statement updates the job in a common table expression and inserts the row from it (`audit::insert_job_ended!`), so neither the end nor its row is committed without the other.
4. **Only a change of the end.** A report or a pass that leaves the job's end as it was writes no row. An agent's `expired` after the server's own expiry writes a second row, since the end is now the agent's. A job that is reopened and ends again writes a row for each end.
5. **The sweep and the expiry pass do not run with no tenant to end.** The delivery pass runs the retired-key sweep, and the expiry pass its statement, only when a tenant has a job the pass may end (a retired key, or a large instruction). With none the statement would end nothing and still take its lock on `audit_log`, in the delivery queue's case on each pass of the task it shares with the agent event store. The statements of `reconcile` and of an agent's report that ends a job still run, and take that lock even when they write no row.

## Consequences

- An audit reader sees every outcome of a job, and which side made it, without reading the job.
- A cancel of a job never sent writes both `jobCancelRequested` and `jobEnded`, in that order.
- Ending a job depends on `audit_log`, as creating one does (ADR-484): a lock on the table, or an attach of a range partition that waits on the default partition, makes the ending statement wait and, past the 5 second lock timeout, fail. An end whose row cannot be written does not happen, and the pass or batch that holds it rolls back whole: a delivery pass marks and queues nothing and takes its jobs again, a batch of agent events is neither stored nor acknowledged, the answers written with a refusal stay unwritten, and an expiry pass, a `reconcile` or a cancel ends nothing. The statements of `reconcile` and of a report's end take their lock and wait in this way whenever they are reached, whether or not they end a job or write a row. The delivery pass ends its too-large jobs before it marks any delivery, so no mark waits on the table with them.
- The rows grow with the number of ends, one per job in the common case; their retention is that of the other audit rows.
- ADR-487's consequence that no audit row tells anyone a job expired no longer holds; its other parts stand.

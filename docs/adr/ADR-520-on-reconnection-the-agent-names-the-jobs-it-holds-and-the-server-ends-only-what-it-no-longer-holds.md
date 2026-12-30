# ADR-520: On Reconnection the Agent Names the Jobs It Holds, and the Server Ends Only What It No Longer Holds

**Date:** 2026-12-03
**Status:** Accepted (item 4 never ends an offline run, ADR-523 item 8; Decision items 2 and 4 amended by ADR-569: a poisoned ledger sends no reconcile, and it ends a cancelled unacknowledged job; item 6 does not apply to a job whose VIN was deleted, ADR-604)
**Affects:** design 5.3, 5.6; `api/asyncapi.yaml` (`reconcile`); `crates/shared-proto` (`AgentMessage::Reconcile`, `FailureCode`); `crates/agent` (`control`, `control/backoff`, `outcome_record`, `received_jobs`); `crates/server` (`job_expiry`, `job_state`, `agent_events`, `job_queue`, `db`), `crates/server/docs/ngr-server.md`; `db/migrations/`, `db/README.md`; `docs/glossary.md`; amends ADR-481 item 3 and ADR-487 item 3

## Context

Design 5.3 asks that, on reconnection, the agent and the server reconcile the incomplete jobs only, that the agent reconnects with exponential backoff and jitter, that a disconnection does not fail a job and that the server never reissues a write job by itself. The pieces before this decision cover most of it: every state the agent reports is a numbered `jobState` event in its durable outbox, sent again by the next connection until the server acknowledges it (ADR-478), and the server applies each stored report to the sender's own job (ADR-481). Three gaps remain.

- **The `reconcile` message had no defined use.** `api/asyncapi.yaml` gave it the open jobs with a state and a handover checkpoint, and the server dropped it. A state carried there as well as in the outbox reaches the server by two paths, and an older resend could then overwrite a newer state.
- **A job the agent started before its deadline can be expired while it runs (ADR-487 Consequences).** The expiry task knows only the server's view. When the agent's first report past `received` is still in its outbox, because the agent is disconnected or behind, the job becomes `expired` and its vehicle lock is deleted. The agent's later reports are stored and not applied, since an end the server wrote is final (ADR-481 item 3). A `writeSettings` row can then say `expired` for a write that happened, and the next job for the vehicle can take its lock.
- **Nothing ends a delivered job that the agent no longer holds.** If the agent's state is lost, the job stays open on the server until something else ends it.
- **The reconnection delay had no jitter** (`control/backoff.rs`), so the agents that one server restart disconnects all come back at the same moments.

The maintainer chose the design on 2026-12-03 from a summary of these options.

## Decision

1. **A job's state travels only in the outbox.** `jobState` events remain the one path for a job's state. `reconcile` carries only the IDs of the jobs the agent holds (`heldJobs`). Its earlier `openJobs`, with a state and a checkpoint, are gone. The handover checkpoint of design 8.2.5 is added back with the handover itself.
2. **What "held" means here, and the message's bound.** A job is listed when the received-jobs ledger has taken it (ADR-489) and the outcome record holds no `reported` record for its end (ADR-511 item 7). That record is written after the end's outbox append, so a job that is not listed has its end in the outbox. A job whose end is recorded but not yet appended is listed. This is wider than ADR-513 item 1's held set, which leaves out every ended job. A list holds at most 1024 IDs (`MAX_RECONCILE_HELD_JOBS`; a longer one is out of range and closes the connection, as every out-of-range value does). An agent that holds more sends no `reconcile` on that connection and logs a warning. The server then ends nothing under item 4, and item 3 still bounds every job.
3. **The order on the connection.** After `hello` the agent reads its listed set first. It then reads the highest outbox number appended so far, `N`, and sends `reconcile` once the server has acknowledged the outbox up to `N`. When `N` is already acknowledged, it sends at once. Every end of a job that is not listed has a number of at most `N`, so when `reconcile` arrives every report that explains a missing job is already stored. A connection that ends before `reconcile` is sent has sent none, and the next one starts again. The server holds no pending state for it.
4. **A delivered job the agent no longer holds is ended by the server, never reissued.** When a `reconcile` arrives, the server ends every job of that agent that meets all of these conditions:
   - it is open;
   - its delivery was acknowledged on an earlier connection (`delivered_at` before the current connection began, so a job delivered on this connection is never judged by a list taken before it);
   - it is not in `heldJobs`.

   The end depends on the job's kind:
   - A read-only kind (`acquire`, `identify`, `monitorSession`, `monitorCapture`) ends `failed` with the new server-only failure code `notHeldByAgent`.
   - Every other kind ends `needsOnSiteRecovery`, since the agent may have changed the vehicle before its state was lost.

   Either end deletes the job's own vehicle lock in the same statement, as every end does (ADR-480). It is final like the server's other ends. The server never sends the job again.
5. **The expiry task keeps an acknowledged job until its lock's expiry (amends ADR-487 item 3).** The task still ends at its start deadline a `received` job whose delivery was never acknowledged (`delivered_at` null). It ends a `received` job whose delivery was acknowledged only once the job's vehicle lock expiry has passed: that expiry is the start deadline plus the kind's allowance (ADR-480 item 4, ADR-487 item 9), or that same time for a job without a VIN. Until then, such a job ends through the agent's reports or under item 4. An acknowledged job is in the agent's ledger, and the agent judges its deadline itself (design 5.3, ADR-486), so the agent reports `expired` for one it never started.
6. **A deadline end is reopened by a later report (amends ADR-481 item 3).** An `expired` end that the expiry task wrote is replaceable, as the agent's `needsOnSiteRecovery` already is. Other ends stay final, including an `expired` that the agent reported itself. Only a report past `received` replaces it:
   - **An end** replaces the expired end. The lock is not taken again.
   - **A non-terminal state** reopens the job: it takes the state, the end time is cleared, and the job takes its vehicle lock again when no lock row holds the VIN. When another job holds the lock, the job reopens without it. The server records the conflict in an audit row that names both jobs and the VIN, and in one warning. A running job's state is never held back to protect the lock, because the server cannot stop what the vehicle is already doing.

   The rows tell the two `expired` ends apart. Implementation chooses whether that is a column or the state of the failure columns, and records it in `db/README.md`.
7. **Jitter on the reconnection wait.** The control channel's wait is the delay multiplied by a uniform share from 50 to 100 percent, drawn from the operating system's random source for each wait. A failed draw waits the whole delay. A `Retry-After` longer than the jittered wait is waited in full. The cap's waits (a refusal, a replacement, an ended session) are jittered too, so they last 30 to 60 seconds. The delay itself still doubles, resets and caps as before (ADR-471). The data channel's uploader and the document fetch keep their unjittered waits: each serves one job and does not reconnect a fleet.

## Consequences

- **A disconnected agent's acknowledged job keeps its vehicle lock longer.** It is held up to the start deadline plus the kind's allowance, instead of up to the deadline, while the server cannot tell whether the job runs. The lock was already given that lifetime for a running job (ADR-480 item 4), so this costs a waiting operator no more than a job that runs.
- **A job whose delivery was not acknowledged can still be expired while it runs.** This happens when the acknowledgement and the `received` event were both lost, and the agent's reports arrive after the deadline. Item 6 reopens it, and the lock conflict it can meet is recorded rather than prevented. Two jobs on one vehicle at once need two agents on the same VIN: the agent's own vehicle guard already serialises one agent's jobs.
- **A job omitted by a `reconcile` is ended even if the agent's state was lost on purpose.** For example, an operator may have deleted the state directory. `needsOnSiteRecovery` for every kind that may change the vehicle is the safe reading. A re-registration is a new agent ID, and that agent's jobs never meet this rule, because the old agent never reconnects.
- **The rollout comes in steps.** This decision lands with the protocol change and the jitter. The server's expiry and reopening (items 5 and 6), and the agent's `reconcile` with the server's end (items 2 to 4), follow in their own changes. The network fault test of design 13.4 comes after them. Until then the server keeps dropping `reconcile`, and the agent sends none.

## Rejected

- **States in `reconcile` as well as in the outbox.** Two paths for one state make the order of arrival matter, and the outbox's resend after `hello` would replay older states over the snapshot.
- **`reconcile` right after `hello`, with the server waiting until its cursor reaches a number the message names.** This works too, but it keeps per-connection state on the server for something the agent can sequence itself.
- **Keeping a deadline `expired` final and recording the conflict.** A write that happened would stay `expired`, and the vehicle's lock would stay free while the write runs.
- **Reopening alone, with the expiry task unchanged.** Every disconnection that spans a deadline would free the lock of a job that may be writing, and leave correctness to the reopening.
- **Ending a missing job by its deadline instead (`expired`).** The job was delivered and may have run. `expired` says it never started.

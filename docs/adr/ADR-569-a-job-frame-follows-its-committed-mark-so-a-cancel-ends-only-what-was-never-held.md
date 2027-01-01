# ADR-569: A Job Frame Follows Its Committed Mark, and a Cancel Ends Only What the Agent Cannot Hold

**Date:** 2026-12-25
**Status:** Accepted (item 3 extended by ADR-591: the `reconcile` also ends an unlisted sent job of a retired key; Decision item 9 amended by ADR-608: a live run with a section pass left open ends on site; Decision item 9 further amended by ADR-609: a rewrite journaled as complete is not a reached flash plan; Decision item 9 amended by ADR-610: a live run holds the cancel while a section pass is open)
**Affects:** design 5.3, 5.6, 6.3, 6.8, 8.8; `db/migrations/0022_job_cancel.sql`,
`db/migrations/0023_job_delivery_marked.sql`, `db/README.md`; `api/openapi.yaml`,
`api/asyncapi.yaml`; `crates/server` (`job_queue`, `hub`, `cancel_requests`, `reconcile`, `jobs`,
`agent_events`), `crates/server/docs/ngr-server.md`; `crates/agent` (`intake`, `control`,
`job_report`), `crates/agent/docs/ngr-agent.md`; amends ADR-476, ADR-520, ADR-562, ADR-481, ADR-568 and, through ADR-568, ADR-475

## Context

ADR-568 lets the server end a job itself only when the job was never put on a connection, which it
judged by the row: no attempt, no mark, no acknowledgement. The delivery pass of ADR-476 queued a
job's frame before it committed the mark, so a server that stopped or lost its database between
the two left a row that looked unsent while the agent held the job. A cancel then ended the job
and freed its vehicle lock while the agent went on to run it.

Three related questions were open. A job sent and never acknowledged, then cancelled, kept its
vehicle lock until its start deadline, although the agent's `reconcile` (ADR-520) can show that it
never took it. A cancel of a running read-only job whose program declares no safe sections ended
`needsOnSiteRecovery` although the run stopped at an interruptible point. And the permission, the
repeat and the reopening rules of the cancel needed to be fixed.

## Decision

### The server

1. **A frame is queued only after its mark commits (amends ADR-476 items 1, 2, 4, 5 and 8).** A
   pass is still one transaction. For each taken row it reserves a place on the queue of the
   connection whose report allowed the job: the command ID is allocated, the frame encoded and
   judged for size, and the same checks made as for a queued frame. The capabilities report that
   allowed the job (ADR-521 item 6) is judged here, when the place is reserved, and not again when
   the frame is queued. A refused row is not marked,
   and its agent gets nothing more in the pass. The pass marks the reserved rows, ends the
   too-large ones and commits. Only a commit that succeeded queues the frames, in the order they
   were reserved and with no await between, and each delivery is then registered with its mark.
   Any failure before that drops the places and queues nothing. A row with no attempt and no mark
   has therefore had no frame queued by any instance. Nothing lowers the attempt count. An
   answer's writes and a release match the row against the delivery's own mark and attempt number
   only, since a mark that did not commit can no longer have a delivery. A pass that queued a
   frame wakes the cancel task, which sends the agent's cancels again, because a cancel committed
   after the take can have reached the connection before the job's frame. It sends again only the
   cancels queued before that frame: the hub numbers each such wake, and a cancel sent since the
   wake is not repeated, however late the task acts on it.
2. **The row keeps when it was last marked.** `jobs.delivery_marked_at` (migration 0023) is set
   with `delivery_sent_at` and never cleared, so it survives a release.
3. **A `reconcile` also ends a sent and unacknowledged job that was cancelled (amends ADR-520
   item 4).** The statement that ends the delivered jobs `heldJobs` does not name also ends, as
   `cancelled` with no failure code, a job that is `received`, has no `delivered_at`, has a
   recorded cancel and whose latest mark is before the time of the connection's stamp. The
   conditions of a `reconcile` (current connection, known stamp) and of the release of its
   vehicle lock are unchanged.

   The proof rests on these facts. The stamp is written before the connection registers, and a
   place is reserved only on a registered connection, so a latest mark before the stamp means
   every frame of the job went to an earlier connection. The agent handles one connection at a
   time and records a job command in its ledger and appends `received` before it reads the next
   frame. It reads its held set before the outbox number and sends `reconcile` only after the
   server acknowledged up to that number, so any report of a job it took and ended is applied
   first. A job it took and still holds is listed.
4. **Who may cancel (amends ADR-568 item 1).** The Operator (`worker`) role and a place on the
   agent's allowed-user list, for every job kind: an `actuatorTest` job needs no
   `actuatorTester`. A job of a revoked agent can be cancelled; one never sent ends at once, and
   nothing is sent to a revoked agent.
5. **A repeat on a job that ended as asked is accepted (amends ADR-568 items 1 and 3).** A request
   for a job that is `cancelled` and has a recorded request answers 202 with the `Job`, whoever
   ended it (the server, its `reconcile` end or the agent). Any other finished job answers 409.
6. **A reopened job loses its cancel (amends ADR-481 item 3 and ADR-568 item 3).** A report that
   reopens a `needsOnSiteRecovery` job clears `cancel_requested_at` and `cancel_requested_by`, so
   that the recovery run is not cancelled. A new cancel of the reopened job is recorded again.
7. **No approval token once a cancel is asked for (amends ADR-562 item 3).**

### The agent

8. **A poisoned ledger sends no `reconcile` (amends ADR-520 item 2).** A record that failed to be
   made durable may be on disk and not in the ledger's index, so the agent would leave out a job
   it holds after a restart. No `reconcile` goes until the ledger has been opened again.
9. **A cancel of a live run ends it `cancelled` (amends ADR-568 item 9, and through it ADR-475
   item 1).** Where a run that began ends cancelled by the operator and its journal would only
   keep a resume from going on (`NotResumable`, or an unconfirmed request), the job ends
   `cancelled`, or `needsOnSiteRecovery` if the run had reached a flash plan, as for a resumable
   journal. The cancel was taken at an interruptible point, so nothing is left half done. Every
   other on-site reason keeps its own end. A job interrupted by a restart keeps ADR-568 item 9's
   interim rule.

## Consequences

- A commit of unknown outcome leaves a mark and no frame: the job is delivered again after one
  lease (90 seconds), with the same bytes under a new command ID.
- A row whose frame a pass of the earlier code queued, and whose commit failed before the upgrade,
  still looks unsent. A cancel in that window ends it although the agent holds it, until the
  agent's resent `received` sets `delivered_at`.
- A job cancelled while its connection stays up is not ended by item 3 until the next connection
  or its start deadline.
- A row released before migration 0023 has no `delivery_marked_at` and falls to its deadline.
- Item 3 rests on the database clock not stepping back, as ADR-520 item 4 does.
- A warning that stored job reports were not applied, for a job a `reconcile` ended, means the
  proof of item 3 failed in the field.
- A pass holds places in an outbound queue while it commits, so a cancel or a log command can find
  the queue full for that time and is tried again.

## Alternatives rejected

- **A second transaction that releases the marks of refused frames.** A cancel between the two
  sees the job as sent, and a full queue of 17 jobs reaches this case.
- **Undoing the attempt when a frame is refused.** The attempt count would no longer mean that no
  frame was queued.
- **Treating a missing `delivery_marked_at` as earlier than the connection.** With two server
  instances it is unsound.
- **A memory of what was sent on this connection.** It misses another instance's sends.

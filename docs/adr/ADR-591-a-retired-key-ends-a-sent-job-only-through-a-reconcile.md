# ADR-591: A Retired Key Ends a Sent Job Only Through a Reconcile

**Date:** 2026-12-28
**Status:** Accepted
**Affects:** design 5.3; `crates/server` (`job_queue`, `reconcile`), `crates/server/docs/ngr-server.md`; amends ADR-476 item 6 and ADR-569 item 3, and narrows ADR-487 Consequence R4

## Context

ADR-476 item 6 has the delivery pass end a job whose instruction was signed by a key that is no longer the active one, as `failed` with `instructionKeyRetired`, once the instruction is not outstanding: no frame is on its way, or the lease of the last one has run out. That test reads the time of the last send, not whether a frame was ever sent.

Suppose a job is sent on a connection that drops before the agent acknowledges it. Its mark is released, and the key is then retired before the agent reconnects. The pass would end the job and delete its vehicle lock (ADR-480). But the agent may have recorded the job in its ledger and be running it. Its later reports would be ignored, and the vehicle would carry a running job with no server lock, which another job could take. ADR-569 holds that the server ends a sent job only when the agent cannot hold it. Its item 3 gives that proof for a cancelled job: a `reconcile` from a later connection that does not list the job.

## Decision

1. **The pass ends a job of a retired key only when no frame was ever queued for it.** The pass's condition gains `delivery_attempts = 0` beside ADR-476 item 6's conditions. A job that was put on a connection is left as it is, however long ago its mark ran out. The delivery queue already never sends a job of a retired key again: it takes only a job signed by the active key. So no new frame of the job leaves the server.
2. **A `reconcile` ends a sent job of a retired key that it does not list (amends ADR-569 item 3).** The statement that ends a sent, unacknowledged job a `reconcile` does not name now also takes a job whose key is not the active one, beside a job with a recorded cancel. The conditions are those of item 3: `received`, no `delivered_at`, its latest mark before the time of the connection's stamp, and not listed. Such a job ends `failed` with `instructionKeyRetired` and the pass's detail, its retention date written and its vehicle lock freed in the same statement. ADR-569 item 3's proof applies unchanged: the agent records a job and appends `received` before it reads the next frame, so a job it does not list after a later connection's stamp was never taken by it.
3. **A recorded cancel decides when both hold.** A job with a recorded cancel and a retired key ends `cancelled` with no failure code, as ADR-569 item 3 already says. The operator asked for that end.

## Consequences

- **A job of a retired key that was sent waits for its start deadline.** It stays `received` with its vehicle lock until the expiry task ends it `expired` at its start deadline (ADR-487), or until a `reconcile` of its agent leaves it out. After the key reset that retires a key, every registered agent fails the server's answer proof until it registers again (ADR-504 item 9), and the job belongs to the agent ID it was created for. So in practice the expiry task ends it. Item 2 ends it sooner only where an agent still connects under the same ID once the job's key is no longer the active one. The lock is bounded by the start deadline, never held for good.
- **A job the agent lists is left to the agent's reports.** It stays `received` with its lock and ends as the agent reports it (ADR-481), or, while it is still unacknowledged, by the expiry task at its start deadline.
- **Jobs released before migration 0023 wait too.** Such a job has attempts but no `delivery_marked_at`, so neither the pass nor a `reconcile` ends it, and the expiry task ends it at its start deadline.
- **A retired key has no other effect on such a job.** An agent that never reconnects leaves the job to the expiry task. Nothing else ends it on the key's account.

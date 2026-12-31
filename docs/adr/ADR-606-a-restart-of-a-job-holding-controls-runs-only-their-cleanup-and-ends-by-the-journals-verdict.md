# ADR-606: A Restart of a Job Holding Controls Runs Only Their Cleanup and Ends by the Journal's Verdict

**Date:** 2026-12-31
**Status:** Accepted
**Affects:** design 5.5, 5.6, 8.2.5; `crates/agent` (`restart`, `runner`, `controls`, `journal`, `job_report`, `intake`); refines ADR-605 item 6, revises ADR-576 item 2

## Context

ADR-605 has a restart of a job whose journal holds open IO controls or routines run only their
cleanup (item 8), and says how the job ends (item 6). It left two cases open. The journal may
already hold the run's verdict, because the agent died during the cleanup that followed it. And
ADR-576 ends every begun actuator test that is served again on site, although since ADR-605 a
take is journaled before it is sent, so a journal with no open entry shows that nothing is held.

## Decision

1. **A verdict the journal holds is the job's end once everything is given back** (the
   maintainer's decision): a completed run stays completed, and a procedure's failure, a run's
   stop and an identity abort keep their end. To make "completed" a verdict, a run that completes
   while it holds something journals its completion, with its final VM state, before the cleanup
   starts; the job's result is written from that state. A verdict ends the job only when no
   entry is open. An entry left unsettled ends it on site with `ControlsNotReturned`
   (ADR-605 item 6).
2. **A begun actuator test whose readable journal holds no open entry and no verdict ends
   `failed` with `interruptedOutputsReturned`** (the maintainer's decision), with no lock taken
   and no link opened. A journal that cannot be read may hide an entry, so it still ends on
   site, and a journal with a verdict keeps that verdict.
3. **How the pass is classified and counted.** A journal that reads and holds an open entry is
   classified as a cleanup, whatever else it holds: never a plain start, a resume or the
   verdict alone. A live run still judges a failed request by what its own program would allow.
   A resume that is refused for the job's own data (another VIN, intended version or content)
   cannot give anything back, so it ends on site with `ControlsNotReturned` and sends nothing.
   The pass commits a record of its own, `CleanupPass`, which counts the passes apart from every
   flash stage's resume count, so no value of the IR's stage space is taken; at
   `max_procedure_resumes` passes nothing is sent and the job ends on site. An interruption
   inside a section that may not be interrupted is journaled. The pass then reads the VIN, which
   takes the per-vehicle lock; a vehicle that cannot be shown to be the job's gets nothing else
   and the job ends on site, with no identity abort journaled, so the journal's verdict stays as
   it was.
4. **"Sent once" means once per pass** (ADR-605 item 8 describes one pass). Within a pass each
   open entry's cleanup request is sent once: no repeat after a missing answer, and no resend on
   a new link after a lost path, although the link is still reopened for the entries not yet
   sent. A later pass, after a further restart, sends what is still open again, within the limit
   of item 3.
5. **Once a pass has begun the program never runs again.** With nothing open and no verdict, a
   later restart ends the job as the pass would have: an actuator test `failed` with
   `interruptedOutputsReturned`, any other job `needsOnSiteRecovery` with
   `InterruptedHoldingControls`. With entries open it runs another pass.
6. **An operator's cancel does not stop a cleanup pass.** It only gives back, and ending the job
   `cancelled` would say nothing of what the vehicle still holds.

Rejected: reading completion from the last checkpoint's position, which does not say that the
program ended; and repeating a cleanup request as the live cleanup does, against ADR-605
item 8's single send.

## Consequences

- A completed run with something held costs one more journal record with its final state; a
  state too large for a record leaves no verdict, and a restart then ends the job as
  interrupted.
- A run that completed with nothing held journals no completion, so a restart before its end is
  recorded handles it as before.
- A job interrupted by an operator's cancel has no journaled verdict, and ends as interrupted.
- The journal gains three record kinds, appended after the existing ones; an agent that does not
  know them cannot read a journal that holds them, and ends that job on site.
- `CleanupPass` and `SectionInterrupted` may follow a procedure failure, an identity abort or a
  run's stop, which amends the rule of ADR-280, ADR-286 and ADR-288 that no record follows one.
- The design's identification guard (8.9.1), which ADR-605 item 8 names, is not implemented in
  the agent for any restart, so the pass makes the VIN check and takes the lock only. The guard
  applies to the pass once the agent has it.
- A journal written before the agent recorded what a job takes shows nothing held.

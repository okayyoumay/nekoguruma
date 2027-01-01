# ADR-609: A Cancel After a Completed Rewrite Ends the Job Cancelled

**Date:** 2027-01-01
**Status:** Accepted (Decision items 2 and 3 amended by ADR-610: the on-site end of a cancel with a pass open at a restart replaced by a hold, and a version answer that decides judged before a cancel that arrived with it)
**Affects:** design 5.6, 8.2.5; `crates/agent` (`job_report`, `journaling`, `restart`, `runner`), `crates/agent/docs/ngr-agent.md`; amends ADR-271 item 3, ADR-568 item 9, ADR-569 item 9 and ADR-607 (Decision item 2 and a Consequence); relies on ADR-330

## Context

ADR-568 item 9 ends a cancelled job whose journal had reached a flash plan on site, since what is left may be an interrupted transfer, and ADR-569 item 9 does the same for a live run. The rule also caught a job whose rewrite the journal shows as complete, which asks for someone at a vehicle that has nothing half written. Separately, the continuation after a read-back verification (ADR-271 item 3) starts at the plan's end and does not run the plan, so a pass the plan left open stayed open (ADR-607), and a continuation that started inside a wider section opened a second pass keyed by the plan's end.

## Decision

The maintainer decided items 1, 2 and 4.

1. **A completed rewrite does not count as a reached flash plan.** An operator's cancel ends the job `cancelled`, on a live run, at a restart and at a dequeue alike, when no section pass is open and the journal records the post-transfer steps as complete with the interruption no later than them (`restart::completed_pass_interrupted`, the state check's own test). A step back into a plan after the completion puts the interruption later, and the rule of ADR-568 applies again. An open pass still ends on site (ADR-607, ADR-608), and so does every decided or on-site standing that a cancel did not override before.
2. **The journal decides only until the ECU has confirmed the rewrite.** This is how the maintainer's rule, that the ECU's answer replaces the journal's word, is read: anything short of an accepted read-back verification counts the rewrite as unfinished, no answer included. Where a restart's state check of such a journal gives a redo, an unexpected version, or a version not established (the reads fail, or the program declares no source), the journal records the plan's pass as entered, keyed by its `entry_pc`, before anything else is read or sent. A cancel then ends the job on site, in that run and after a crash, until the pass is left: by the redone transfer completing its post-transfer steps, or by a later restart that accepts the verification. The redo does not leave that pass earlier, also where its own pass of the same key ends at an interruptible instruction before the erase. A cancel taken before a verdict records nothing, and one at a dequeue, before the ECU is asked, follows the journal. Where the record cannot be written, an on-site verdict stands and a redo does not go on.
3. **The continuation settles the plan's open passes** (those keyed within the plan's range) before it looks at the cancel. Where the plan's end may be interrupted, or is a plan's entry, it records them as left. Where the end lies in a wider section, it goes on in the latest of them, opens no other, and records it as left on the way out. A cancel before then ends on site.
4. **Between two flash plans the job is cancelled.** A cancel after a completed plan and before the next one's entry, at a point that may be interrupted, ends the job `cancelled`: the program's author declared that point interruptible (ADR-330). Plans that only work together belong in one section.

The record of item 2 is the section-entered record of ADR-607 because it is durable, needs no new record, already means that the vehicle may be half-written, and is already judged at a restart, a dequeue and a live run's end. A mark on the cancel of the live run alone would be lost in a crash, after which the journal would still read as completed. Rejected for item 3: recording the pass as left at once where the plan's end lies in a wider section, which would report a half-done tail as cancelled.

## Consequences

- With the pass of item 2 open, the other ends that ADR-607 and ADR-608 give an open pass apply too: the agent's own failure and a passed start deadline end on site, and a transient failure leaves a resumed run open.
- A cancel that arrives while the software version is being read discards the answer and records nothing, so the job ends `cancelled`.
- A cancel is still not held for a section to be finished (ADR-568).

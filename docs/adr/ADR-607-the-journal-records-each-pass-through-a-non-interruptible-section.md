# ADR-607: The Journal Records Each Pass Through a Non-Interruptible Section

**Date:** 2027-01-01
**Status:** Accepted (the Consequence that a run that began is not judged by the records amended by ADR-608; Decision item 2 and the Consequence on a read-back verification amended by ADR-609; Decision item 5 amended by ADR-610: a cancel is held while a pass is open)
**Affects:** design 5.6, 8.2.5; `crates/agent` (`journal`, `journaling`, `restart`, `runner`, `intake`, `job_report`), `crates/agent/docs/ngr-agent.md`; amends ADR-568 item 9, ADR-592, the record sets of ADR-244 and ADR-335, ADR-337 Decision item 1, ADR-513 items 7 and 9, ADR-605 item 8

## Context

ADR-568 item 9 ends a cancelled job that was interrupted inside an uninterruptible or a recovery-required section on site, and places the interruption by the journal's newest record. A position cannot say that. A section entered after the newest record, with only safe-to-repeat requests in flight, leaves no record inside it, and a later run that records anything before the section places the interruption outside it, although the earlier run left the vehicle in the middle of it (ADR-592's two gaps). Either way a half-done section can be reported as cancelled.

## Decision

The maintainer accepted the records and the following choices.

1. **Two records**, appended to the format with no version change: `SectionEntered { entry_pc }` and `SectionLeft { entry_pc }`. A pass is the consecutive arrivals at instructions in a section that is not interruptible. Its key is the instruction it began at; a loop's iteration is not counted. The records fold into a set of open keys: entering inserts, leaving removes, leaving a key that is not open is refused, and neither record follows a verdict.
2. **Where they are written.** The entry is committed ahead of the pass's first diagnostic primitive, before the intent and the request marker there. The identity reads at a flash plan's `entry_pc` are sent before it; they are the agent's own and only read. The exit is committed as the first record of the step that goes to an interruptible instruction or to a flash plan's entry, so it is durable before a cancel is taken at the next arrival. The program's end writes none. A flash plan's entry always begins a pass, so a replay and a redo record the key the interrupted run left open. A helper's copy called from a section stays in the caller's pass, and nested sections are one pass over their union. Once the entry is recorded, the rule that the program's start is interruptible (ADR-337) no longer applies to that pass.
3. **A later complete pass clears an open one** of the same key. A run that does not reach the section again leaves it open.
4. **The records alone decide where a journal holds any**: the run was interrupted in a section exactly when a pass is open, and the program is not needed to say so. A journal written before the records keeps the positional reading of ADR-568 item 9 and ADR-592. The records are no progress of their own: a journal that holds nothing else of a run, with its passes all left, is judged as one without them.
5. **Which ends consult it.** With a pass open, a job ended at a restart or a dequeue, before a run's first step, does not end `cancelled` or `expired`, and does not end `failed` for a cause of the agent's own (a refusal before the run, a resumed run's failure before its first step, the attempt bound): it ends `needsOnSiteRecovery`. A procedure's own failure, a run's stop and an identity abort keep their verdict (the maintainer's decision). An actuator test whose cleanup gives everything back still ends `failed` with `interruptedOutputsReturned`, and the cleanup pass records `SectionInterrupted` by the same judgement (ADR-606).
6. **Older builds refuse** a journal that holds either record, as one they cannot read, and end the job on site.

Rejected: a format version bump, which would make every new journal unreadable to an older build, not only one that entered a section; and recording the section's position in the program instead of the pass's first instruction, since the sections the lowering cuts around each primitive are one pass.

## Consequences

- A pass with a request costs two more fsyncs.
- A pass with no diagnostic primitive writes nothing.
- A rerun that never enters the section again, by another branch, keeps the pass open, and the job ends on site when a restart or a dequeue then cancels, expires or refuses it before a run's first step.
- A run that began is not judged by the records: one cancelled, or failing, before it enters an open pass again ends by the journal's standing alone, as ADR-569 item 9 gives it.
- An entry stays open when the pass's first request is withdrawn as unsent (ADR-392) or refused before it is sent: a later cancel then ends the job on site although nothing in the section was sent. This is the conservative side of an entry committed ahead.
- A read-back verification that goes on after a plan does not run the plan again, so a plan pass left open stays open.

# ADR-608: A Live Run With an Open Section Pass Ends On Site When Cancelled or Failing

**Date:** 2027-01-01
**Status:** Accepted (Decision items 2 and 3 and the rejected hold amended by ADR-610: the cancel is held while a pass is open)
**Affects:** design 5.6, 8.2.5; `crates/agent` (`intake`, `job_report`, `restart`, `runner`), `crates/agent/docs/ngr-agent.md`; amends ADR-569 item 9, ADR-475 item 1, ADR-576 item 5, ADR-605 item 6 and ADR-607

## Context

ADR-607 records each pass through a non-interruptible section and consults the records at a restart, at a dequeue and for a resumed run that failed before its first step. A run that began was still judged by the journal's standing alone. A rerun from the program's first instruction that is cancelled at an interruptible point before it reaches a section an earlier run left open, or that fails there for a cause of the agent's own, ended `cancelled` or `failed`, although the vehicle was left in the middle of the section.

## Decision

The maintainer decided the choices.

1. **The end of a live run reads the pass set** from the journal, together with its standing, and the same is done after a panic of the run task. A later complete pass of the same key clears the open one (ADR-607 Decision 3).
2. **With a pass open**, the run does not end `cancelled` (an operator's cancel), `failed`, `preconditionFailed` or `expired` for a cause of the agent's own: it ends `needsOnSiteRecovery`. A cancel taken at an interruptible point is not held for the section to be run again (it is the same interim as ADR-568 item 9).
3. **A transient failure** with a pass open and no cancel, one a resume would not meet again by its nature, leaves a resumed run open, so the ordinary attempt bound applies and ends it on site. A first run ends on site at once only where its journal is clean: one a resume goes on from (a flash transfer cut short, a checkpoint resume) stays open and is resumed as before (design 8.2.5, ADR-229).
4. **A panic of the job's thread** is the agent's own failure, not a transient one: with a pass open it ends on site at once, on a resume too and also before its first step, as a panic of the run task does.
5. **Kept ends:** a procedure's own failure, a run's stop (the step limit, a VM error of a run that began, a refused or overdue control), an identity abort and a terminal decision the journal holds. A journal with something held stays open for its cleanup, which records the interrupted section itself (ADR-606). A panic of the run task is judged by the same two rules of the journal, whether or not a pass is open: a decision journaled before it stands, and what is held leaves the job open.
6. **An actuator test** that gave back all it held ends `interruptedOutputsReturned` with a pass open, whether it was cancelled or failed for a cause of the agent's own, as a restart ends it.
7. **A journal written before the records** is read by position (ADR-607 Decision 4), and a later run moves that position or, once it enters any section, replaces the reading by records of other passes. So a resume of such a journal that places the run in a section, and that is going to run the program (a plain start, a checkpoint resume, a flash restart), records that pass as entered first; an on-site ending and a cleanup-only pass (ADR-606) record nothing. Only a complete pass of the same key clears it. The key is taken from the program: the first of the uninterruptible instructions leading up to the position, not past a flash plan's entry or a function's start (a `Call` target) among them, so one function's copy does not take the key of the copy before it. Where the pass began elsewhere, as for a position in a helper that a section calls or a range that control flow enters in the middle, the key is never cleared and the job stays judged as inside the section.

Rejected: holding the cancel until the section ends, which needs the runner to continue an interrupted section; judging only a run that has not entered any section since its start, which would miss a run that failed inside a section; and keeping the positional reading beside the records for such a journal, which would also read a position just after a pass that was left as inside it.

## Consequences

- A job that an earlier run left inside a section, and that a later run reruns, ends on site whenever that later run is cancelled or fails before getting through the section, also when nothing it did touched the vehicle.
- A journal written before the section records gains a record at its next resume, which an older build then refuses (ADR-607 Decision 6). A position in such a journal that only looked like a section, such as one recorded right before a pass that was never entered, is recorded too.
- A journal that cannot be read at the end of a run is judged by what was read before it.

# ADR-608: A Live Run With an Open Section Pass Ends On Site When Cancelled or Failing

**Date:** 2027-01-01
**Status:** Accepted
**Affects:** design 5.6, 8.2.5; `crates/agent` (`intake`, `job_report`), `crates/agent/docs/ngr-agent.md`; amends ADR-569 item 9, ADR-475 item 1 and ADR-607

## Context

ADR-607 records each pass through a non-interruptible section and consults the records at a restart, at a dequeue and for a resumed run that failed before its first step. A run that began was still judged by the journal's standing alone. A rerun from the program's first instruction that is cancelled at an interruptible point before it reaches a section an earlier run left open, or that fails there for a cause of the agent's own, ended `cancelled` or `failed`, although the vehicle was left in the middle of the section.

## Decision

The maintainer decided the choices.

1. **The end of a live run reads the pass set** from the journal, together with its standing, and the same is done after a panic of the run task. A later complete pass of the same key clears the open one (ADR-607 Decision 3).
2. **With a pass open**, the run does not end `cancelled` (an operator's cancel), `failed`, `preconditionFailed` or `expired` for a cause of the agent's own: it ends `needsOnSiteRecovery`. A cancel taken at an interruptible point is not held for the section to be run again (it is the same interim as ADR-568 item 9).
3. **A transient failure** with a pass open and no cancel, one a resume would not meet again by its nature, leaves a resumed run open, so the ordinary attempt bound applies and ends it on site. A first run ends on site at once.
4. **Kept ends:** a procedure's own failure, a run's stop (the step limit, a VM error of a run that began, a refused or overdue control), an identity abort, a terminal decision the journal holds, and an actuator test whose controls were given back after a failure of the agent's own (`interruptedOutputsReturned`). A journal with something held stays open for its cleanup, which records the interrupted section itself (ADR-606).

Rejected: holding the cancel until the section ends, which needs the runner to continue an interrupted section; and judging only a run that has not entered any section since its start, which would miss a run that failed inside a section.

## Consequences

- A job that an earlier run left inside a section, and that a later run reruns, ends on site whenever that later run is cancelled or fails before getting through the section, also when nothing it did touched the vehicle.
- A journal written before the section records is read by position, as at a restart (ADR-607 Decision 4).
- A journal that cannot be read at the end of a run is judged by what was read before it.

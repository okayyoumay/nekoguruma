# ADR-576: The Agent Compares a Job's Kind With Its Program's Actuator-Test Mark and Ends an Interrupted Actuator Test on Site

**Date:** 2026-12-25
**Status:** Accepted (items 2, 4 and 5 revised by ADR-605: the agent records what a job takes, sends the cleanup, replaces the journal's verdict with `needsOnSiteRecovery` when an entry is unsettled, and ends an interrupted actuator test `failed` with `interruptedOutputsReturned` when everything settles; item 2 revised by ADR-606: a begun actuator test whose journal shows nothing held ends `failed` with `interruptedOutputsReturned`; item 5 amended by ADR-608: a run-task panic with something held leaves the job open, and a cancel with a section pass left open ends `interruptedOutputsReturned`)
**Affects:** design 5.1, 5.3, 5.5, 5.6, 6.8, 8.2.5; `crates/agent` (`intake`, `job_report`, `docs/ngr-agent.md`);
details ADR-558; amends ADR-513 item 3 and ADR-568 item 9, and replaces a consequence of ADR-560
and of ADR-564

## Context

ADR-558 has the agent check, before it runs a program, that the job's kind and the program's
actuator-test mark agree, and says that an interrupted actuator test is not run again by itself
and that the IO controls it started are returned to the ECU. The agent did neither: the server
alone refused a disagreement (ADR-560), and an interrupted actuator test was resumed like any
other job (ADR-564). The agent keeps no record of the IO controls in force, so it cannot return
them.

## Decision

1. **The comparison is one of the intake's checks of the loaded document**, beside the one of a
   read-only kind against a program that writes: before the build's policy, the wait for on-site
   approval, the VCI lookup and any link. A job of the kind `actuatorTest` whose program has no
   mark, and a job of any other kind whose program has one, end `failed` with
   `instructionRejected` and no detail (ADR-511 item 3). No new failure code: the server, which
   refuses the same disagreement when the job is created, sent an instruction the agent refuses.
   An identification job runs no document's program, so it has nothing to compare.
2. **An actuator test that had begun is not run again**, whether a restart or a queue-again of
   the same process serves it. It ends `needsOnSiteRecovery`, with a detail that says an actuator
   test was interrupted and outputs may still be under tester control (the maintainer's
   decision). Nothing is fetched and no link opens. "Had begun" is ADR-513's, read from the
   journal without the program, so a run that had sent nothing yet ends the same way: the journal
   does not show which outputs a run took.
3. **The check is made at the dequeue of a held job**, once the recorded envelope has verified and
   so names the kind, and before the operator check, the start deadline, the attempt bound and an
   operator's cancel. The state therefore does not read `cancelled`, `expired` or an operator
   refusal, none of which says anything of the outputs.
4. **The journal's own verdict stands** (a procedure failure, an identity abort, a run's stop):
   the run had ended, and what it reported is reported again. An on-site standing of the journal
   gives way to item 2's detail; its reason goes to the operational log.
5. **A live run ends as a restart would end it.** A run of an actuator test that began and that
   would end other than `completed` ends `needsOnSiteRecovery` with item 2's detail: a host, VM or
   link error, a panic, or any other end that is not the run's own verdict. The ends that stand are
   the ones item 4 lets stand (the journal's decision, so a procedure failure, an identity abort
   and a run's stop) and an operator's cancel that ends the run `cancelled`. An end that leaves the
   job open stays open and meets item 2 at its next dequeue.
6. **The command-line `run` is unchanged.** It takes no job instruction, so it has no kind to
   compare the mark with.

Rejected: a failure code of its own for the disagreement, which would give the server nothing it
does not already refuse at creation; and resuming the run only to return the controls, which
needs a record of them that does not exist.

## Consequences

- Returning the IO controls an interrupted actuator test started is not done. Until the agent
  records the controls in force, they stay with the tester until the ECU ends them, and a person
  at the vehicle is asked to look.
- A run of the agent that fails and leaves the job open ends it on site at its next dequeue, a
  minute later (ADR-513 item 13), not at once.
- A live actuator test that an operator cancels ends `cancelled`, while one served again after
  it began ends on site whatever was cancelled (item 3). The difference is deliberate: a live
  cancel is taken at an interruptible point the author chose. It does not say the IO controls the
  run took were returned.
- Two refusals made at the dequeue before the kind is known end without item 2's detail, though
  nothing is sent: an envelope that no longer verifies (`instructionNoLongerVerifies`, ended by
  the journal's standing) and the attempt bound of a journal that cannot be read (the standing's
  general ending).
- The agent has no offline job package and no offline kit yet. Whatever starts a job from either
  has no instruction of the kind `actuatorTest` to run and must refuse a marked program.

# ADR-610: A Cancel Is Held While a Section Pass Is Open

**Date:** 2027-01-01
**Status:** Accepted
**Affects:** design 5.6, 8.2.5; `crates/agent` (`host`, `intake`, `job_report`, `runner`), `crates/agent/docs/ngr-agent.md`; supersedes the interim rule of ADR-568 item 9 for a job interrupted in a section, and amends ADR-330 item 4, ADR-337 items 1 and 2, ADR-335 item 6, ADR-513 item 14, ADR-568 items 7 and 8, ADR-569 item 9, ADR-607 item 5, ADR-608 items 2 and 3 and ADR-609 item 3

## Context

ADR-330 holds a cancel while execution is inside a section that may not be interrupted. A restart had no such hold: an operator's cancel of a job that a restart had interrupted inside a section ended it before the section was run again, as on-site recovery, and ADR-608 did the same for a live rerun cancelled before it got through an open pass. The maintainer decided that the interrupted section is finished first and the job then cancelled.

## Decision

The maintainer decided the choices.

1. **The journal's open passes hold the cancel**, not the instruction alone (ADR-607). While the journal holds any pass open, no operator's cancel is taken on any resume path: the restart's checks, the erase (which erases and writes again), the replay, the redo, a checkpoint resume, a rerun from the program's first instruction (the exception of ADR-337 for a run's start does not apply), and a resume already running when the cancel arrives. It is taken at the first interruptible instruction once no pass is open, and the job ends `cancelled`.
2. **A program that ends first ends `completed`** (ADR-330 item 2), also with a pass still open, as a pass no run can leave stays (ADR-608 item 7).
3. **A stop of the agent is not held.** It has its own flag, which the run and the restart's steps read where they hold the operator's cancel, so a stop ends a restart before its erase and at an interruptible point and leaves the job open (ADR-568 item 10). Inside a section both are held, as before. A run whose future is dropped counts as stopped.
4. **A held cancel ends nothing before the run.** At a dequeue and before the run the job goes on as if it had no cancel: the start deadline, the attempt bound and every permanent refusal apply, and end it on site; the wait for its locks is not cut. It keeps the place of a cancelled job, ahead of the queued ones.
5. **A transient failure with a held cancel** leaves a resumed job open, up to the attempt bound, and then ends on site. A first run whose journal is clean ends on site at once, as ADR-608 item 3 has it without a cancel.
6. **The cancel stays in memory** (ADR-568). An agent that ends during the hold learns of it again from the server. One that restarts with the server unreachable resumes without it and may run to the program's end, which is accepted, as it already is for a live run.
7. **An answer that decides is judged before the cancel** (amends ADR-609 item 2 for this case). Where the ECU's software-version answer has arrived and decides (a decoded version or the plan's no-application code), a cancel that arrived during the read does not discard it: a redo or an unexpected version records the plan's pass as open, and the cancel is held from then on. A cancel before such an answer, a read that decided nothing included, is taken as ADR-609 describes.
8. **The other ends are unchanged:** a procedure's own failure, a stop its run made, an identity abort, a panic of the job's thread (on site with a pass open), an actuator test that gave back its outputs (`failed` with `interruptedOutputsReturned`), and a cleanup after a restart, which takes no cancel (ADR-606). `job_report::cancel_end` stays as the backstop: a cancel that is taken with a pass open all the same ends on site.

Rejected: holding by the instruction alone, which a restart's checks and a rerun's instructions ahead of the section do not lie in; and one flag for the stop and the cancel, which would make a stop wait for the section to be run again.

## Consequences

- A cancelled job interrupted in a section is run again at the vehicle, which for a firmware write erases and writes the ECU once more. The operator's cancel takes effect only after that.
- Where the resume cannot get through the section (a refusal, a deadline, the bounds on attempts and resumes), the job ends on site as before, later.
- Between two flash plans, at an interruptible point with no pass open, a cancel is not held (ADR-609 item 4).
- A journal with no section record that the dequeue cannot place without the program has its attempt bound judged after the program loads.

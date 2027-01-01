# ADR-609: A Cancel After a Completed Rewrite Ends the Job Cancelled

**Date:** 2027-01-01
**Status:** Accepted
**Affects:** design 5.6, 8.2.5; `crates/agent` (`job_report`, `journaling`, `restart`, `runner`), `crates/agent/docs/ngr-agent.md`; amends ADR-271 item 3, ADR-568 item 9, ADR-569 item 9 and ADR-607

## Context

ADR-568 item 9 ends a cancelled job whose journal had reached a flash plan on site, since what is left may be an interrupted transfer, and ADR-569 item 9 does the same for a live run. The rule also caught a job whose rewrite the journal shows as complete, which asks for someone at a vehicle that has nothing half written. Separately, the continuation after a read-back verification (ADR-271 item 3) starts at the plan's end and does not run the plan, so a pass the plan left open stayed open (ADR-607), and a continuation that started inside a wider section opened a second pass keyed by the plan's end.

## Decision

The maintainer decided item 1.

1. **A completed rewrite does not count as a reached flash plan.** An operator's cancel ends the job `cancelled`, on a live run, at a restart and at a dequeue alike, when no section pass is open and the journal records the post-transfer steps as complete with the interruption no later than them (`restart::completed_pass_interrupted`, the state check's own test). A step back into a plan after the completion puts the interruption later, and the rule of ADR-568 applies again. An open pass still ends on site (ADR-607, ADR-608), and so does every decided or on-site standing that a cancel did not override before.
2. **The continuation settles the plan's open pass** (the one keyed by its `entry_pc`) before it looks at the cancel. Where the plan's end may be interrupted, or is a plan's entry, it records the pass as left. Where the end lies in a wider section, it goes on in that pass, opens no other, and records it as left on the way out. A cancel before then ends on site.

Rejected for item 2: recording the pass as left at once where the plan's end lies in a wider section, which would report a half-done tail as cancelled.

## Consequences

- The test is on the journal, not on the ECU. A restart that finds the pre-erase version, or no valid application, on a journal with a completed rewrite redoes the transfer (ADR-271 item 5); a cancel taken before the redone plan's pass is entered ends it `cancelled` all the same.
- With several flash plans, a cancel between a completed plan and the next one's entry ends the job `cancelled`, with the later rewrites not done.
- A plan whose pass began after its entry, because the entry may be interrupted, is keyed by that instruction. The continuation does not settle it, so such a pass stays open and a cancel ends the job on site.
- A cancel is still not held for a section to be finished (ADR-568).

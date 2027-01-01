# ADR-592: A Run Start Does Not Hide the Completed State a Cancel Judges

**Date:** 2026-12-28
**Status:** Accepted (amended by ADR-607: the positional reading is kept only for a journal with no section record)
**Affects:** design 5.6; `crates/agent` (`journal`, `restart`), `crates/agent/docs/ngr-agent.md`; amends ADR-568 item 9

## Context

ADR-568 item 9 ends a cancelled, interrupted job `needsOnSiteRecovery` when its interruption lies inside an uninterruptible or a recovery-required section, so that a half-done section is never reported as cancelled. The journal's newest record places the interruption, and a run start places none, because the start of a run is an interruptible point.

A run start is also a record that carries a VM state. Suppose a job is interrupted inside a section, resumed, and interrupted again before the resumed run records anything. The run start is then the journal's newest state, and it hides the completed step's state that lay inside the section. The restart sees no section and ends the job `cancelled`, although the vehicle may have been left in the middle of the section. ADR-568's Consequences named this case as a limit.

## Decision

1. **The completed state survives a run start.** When the journal is folded or read back, a run start keeps the state of the last completed step instead of replacing it. A later checkpoint or step with a state replaces it as before. The journal's record format is unchanged, and so is its latest checkpoint: resume still starts from the run start's state, and the ordering rule still counts run starts.
2. **The cancel judges that state (amends ADR-568 item 9).** Whether a clean journal holds a completed step's state, and whether the interruption lies inside a section, are read from the last completed step's state, whatever run starts came after it. A run start still places no interruption of its own.

## Consequences

- A job interrupted inside a section, then resumed and interrupted again before the resumed run recorded a step, ends `needsOnSiteRecovery` when it is cancelled. A run start after a step outside any section, or after a run that got past the section's end, still ends `cancelled`.
- The same holds where a flash plan's restart wrote the run start and nothing of the plan was reached (no transfer, no intent): a step from outside the plan whose state lies inside a section ends the cancelled job `needsOnSiteRecovery`. A reached flash plan is judged as ADR-330 item 4 says, unchanged.
- A clean journal whose only completed state lay behind a run start now has its start deadline judged after the program loads, as ADR-568 item 9 already says for a completed state.
- Two gaps remain:
  - **A section entered after the newest record.** A section entered after the journal's newest record, with only safe-to-repeat requests in flight, is still not seen (ADR-568's Consequences).
  - **A rerun from the top.** A rerun that records anything before the section, a checkpoint or a request written ahead and withdrawn, places the interruption outside the section, although an earlier run left the vehicle inside it.

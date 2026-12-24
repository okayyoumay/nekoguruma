# ADR-565: An Actuator Test May Not Carry a Flash Plan

**Date:** 2026-12-24
**Status:** Accepted
**Affects:** design 5.1, `crates/diag-frontend` (`STAR_PLAN_SHAPE`, `docs/starlark-subset.md` 4.9), `crates/diag-ir` (`Program::validate`); details ADR-558 item 2, agrees with ADR-336

## Context

ADR-558 item 2 lets a procedure's author declare it an actuator test with `# @actuatorTest`, and the conversion carries the declaration into the program's IR as a mark. Nothing refused that declaration on a procedure that also has a flash plan (`# @flashPlan`, ADR-336), so such a procedure converted to a program with a recovery plan and the actuator-test mark, and ADR-558 did not say what that program is.

Either reading breaks something. Run as an actuator test, the program reprograms an ECU without the role and the on-site approval that reprogramming needs (design 6.3, 6.8), and ADR-558 item 5, which forbids running an interrupted actuator test again by itself, conflicts with the plan's resume after an interruption (design 8.2.5). Run as anything else, no job kind fits it: the server refuses a job whose kind and its documents' marks disagree (ADR-558, ADR-560).

## Decision

1. **A procedure that declares `@actuatorTest` and has a `@flashPlan` does not convert.** The conversion refuses it with `STAR_PLAN_SHAPE`, the code of the other flash-plan shape rules (`crates/diag-frontend/docs/starlark-subset.md` 4.9). The author either drops the declaration, and the procedure is reprogramming with its plan, or splits the output test from the reprogramming.
2. **The IR's validation refuses the same program.** `Program::validate` rejects a program whose actuator-test mark is set and whose recovery plans (`flash`) are not empty. The agent validates every program before it runs it, so a program built by another path than the conversion is refused there, before a worker starts. The server does not validate a stored document's program.

The maintainer chose this on 2026-12-24 as the safe reading: it opens no path around reprogramming's approval, and it can be relaxed later, while a combination once allowed could not be forbidden again without breaking the procedures that use it.

## Consequences

- An actuator test cannot reprogram. A procedure that needs both is written as two procedures and run as two jobs.
- The rule is checked twice, at conversion for the author's message and in the IR for every program, so a hand-built or older IR carrying both is refused by the agent before it runs.

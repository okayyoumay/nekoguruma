# ADR-575: The Browser Tests Cancel a Job That a Stored Waiting Document Keeps Running

**Date:** 2026-12-25
**Status:** Accepted (Decision item 3 extended by ADR-582: 605 seconds of bounded waits and 660 for Playwright, for a third document; Decision item 3 extended by ADR-595: 665 seconds and 720, for a second operator)
**Affects:** `crates/ngr-server-harness` (`ngr-e2e-server`), `crates/j2534-0404-service/tests/common/sim_worker.rs`, `web/` (`playwright.config.ts`, `e2e/jobs.spec.ts`), design 13.4; extends ADR-572 items 3 and 4

## Context

A browser test of cancelling a running job needs the job still running when the button is pressed,
and needs the view to show `cancelRequested` before the agent's report ends the job (design 5.6,
ADR-568). The acquisition document of ADR-572 ends as soon as its two reads are answered, and the
agent takes a cancel within one turn of its step loop, so neither state can be relied on to last.

## Decision

1. **The harness stores a second document.** Its variant is named `sim-wait`, and its procedure
   reads the VIN and then waits 120 seconds. It declares no sections, so the agent takes the cancel
   at its next loop turn while it waits (ADR-330), far sooner than the wait ends. A test chooses a
   document in the form by its variant name.
2. **The test holds back the view's reads.** Once the view shows `running`, the test holds the
   page's `GET` requests of that job in the browser, so that the view shows only the answer to the
   cancel request, `cancelRequested`; it then lets them go on to the server, which answers them.
   The server's and the agent's behaviour is not faked.
3. **The bounded waits before the ready line add up to 545 seconds**, 60 more than ADR-572 item 4
   counts, for storing the second document. The Playwright configuration waits 600.

## Consequences

- The test fails, rather than passes by chance, when the job ends by itself: a completed run takes
  longer than the test waits.
- A job the test leaves running would occupy the one agent for up to two minutes, so the test
  cancels it in its teardown.
- The browser test does not cover a cancel that waits for an uninterruptible section to end.

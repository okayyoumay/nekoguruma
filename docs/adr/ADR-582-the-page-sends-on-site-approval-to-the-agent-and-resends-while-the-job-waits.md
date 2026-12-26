# ADR-582: The Page Sends On-Site Approval to the Agent, and Resends While the Job Waits

**Date:** 2026-12-26
**Status:** Accepted
**Affects:** design 6.3, 9.6, 13.4, 16.3; `web/` (`src/on-site-approval.ts`, `src/job-view.ts`, `src/api.ts`, `e2e/`), `crates/server` (`ui`, `docs/ngr-server.md`), `crates/ngr-server-harness` (`ngr-e2e-server`); amends ADR-566 item 5; extends ADR-572 items 1 and 4 and ADR-575 item 3; uses ADR-559, ADR-579 and ADR-580

## Context

ADR-579 and ADR-580 fix the agent's side of on-site approval: a loopback listener that takes the server's token, open only while a job waits, on a port that each agent registers. The page has to show that a job waits, carry the person's decision to that listener and say what became of it. The listener may not be open yet when the person chooses, the token lasts 5 minutes, and the listener's answer proves nothing (ADR-580). The UI's Content Security Policy allowed connections to the server's own origin only (ADR-566).

## Decision

1. **When.** The job view shows Approve and Refuse while the job's confirmation level is `onSiteApproval` and its state is `received`, `precheck` or `ready`. A job with a cancel asked for shows `cancelRequested`, so it has neither. Every browser is offered them: the page cannot tell the agent's device from another.
2. **Choosing.** A press asks the server for a token that says the decision and posts it to `http://127.0.0.1:<approvalPort>/v1/jobs/{jobId}/on-site-decision`, with no credentials and redirects treated as errors. Another press, of either button, drops what was held and asks for a token of its own.
3. **Resending.** A request to the listener with no answer (nothing listens, the browser blocked it, or 10 seconds passed) and a 409 `NOT_WAITING` are sent again 2 seconds later, with the same token. 403 `TOKEN_EXPIRED` asks for a new token of the same decision. A token request the server does not answer, and any other answer from the server or the listener, ends the attempt and is shown; the person can press again.
4. **Under the job screens' polling rules** (ADR-573), through the same `Poller`: nothing is sent while the page is hidden, and sending stops after 15 minutes without input until the person chooses again. It also ends when the job leaves the waiting state or the view is left. A request for a token keeps the operator's session alive, so it must not repeat on an unattended screen; and a decision is not delivered long after the person walked away.
5. **Outcome.** The page shows the job's state as the server has it. After the listener's 204 it says only that the decision was sent and awaits the server's confirmation, and sends no more.
6. **CSP.** `connect-src` is `'self' http://127.0.0.1:*`. The port differs from agent to agent and is known to the page only from the token's answer, so it cannot be named in the header. This lets the UI's scripts connect over HTTP to any port of the browser's own loopback address; `script-src 'self'` is unchanged, so only the server's own UI files run.
7. **Browser tests.** Beside the documents of ADR-575, `ngr-e2e-server` stores `sim-actuator`, an actuator test with the reads of `sim`, and gives its operator the role `actuatorTester` beside `worker`. Storing the third document adds 60 seconds to the bounded waits before the ready line, now 605 seconds in all, and the Playwright configuration waits 660. The tests approve one job of the real agent and refuse another from the view; they create the jobs through the API, since the job form creates acquisitions only (ADR-573).

Rejected:

- **Naming the agents' ports in the CSP.** The policy is sent with the page, before a job or its agent is chosen.
- **The server relaying the decision to the agent.** It would not show that the person is at the vehicle (ADR-559).
- **Sending once and leaving retries to the person.** The job may not be waiting yet, for instance behind another job of the agent, and the listener is closed until it does.

## Consequences

- A choice made while the agent runs another job is delivered when this job starts to wait, as long as the page stays open and visible and gets input within every 15 minutes.
- A reload or leaving the view forgets the choice.
- After a 204 from a program that is not the agent (ADR-579 item 9) the job stays waiting; the buttons stay, and the person can choose again.
- **Local network access.** Some browsers ask the user's permission before a page from a less private address reaches loopback, and refuse it outright to a page that is not a secure context. A page served from `127.0.0.1`, as in the local deployment, is not affected. Where the server is reached at another address, such as over a LAN, Chromium-based browsers may ask, or may block the request; the page then keeps saying that the agent is not accepting the decision. M4 records this and handles it in no code.

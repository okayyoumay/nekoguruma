# ADR-559: On-Site Approval Reaches the Agent Over a Loopback Listener Open Only While a Job Waits for It

**Date:** 2026-12-22
**Status:** Accepted (Decision item 4 amended by ADR-564; Decision item 2 amended by ADR-579: the listener opens once the job waits for the decision, not when it is delivered; detailed by ADR-562 and ADR-578)
**Affects:** design 2 (principle 2 and the diagram), 3.1, 3.3, 5.2, 5.7.1, 6.3, 6.6, 6.8 axis 3, 11.1, 16.3, R17; `docs/glossary.md`, `api/asyncapi.yaml`; `crates/agent` (the hold, the listener, the token check, the journal and the report), `crates/server` (the approval token, the audit row), the Web UI; details ADR-558 (actuator tests) and the on-site approval of ECU firmware writes

## Context

Design 6.8 says the agent decides whether on-site approval has been given, but nothing said how a person at the vehicle gives it. Actuator tests (ADR-558) need it in M4, and ECU firmware writes need it in M6. An approval that passes through the server cannot show that the person was at the vehicle, and it lets a server that has been taken over approve on its own. The device the agent runs on is connected to the vehicle through the VCI, so a person using that device is at the vehicle. Design principle 2 allows the browser to talk to the agent directly only in named exceptions, and the agent's loopback listener (5.7.1) opens only while the agent cannot reach the server.

## Decision

1. **The approval goes from the browser on the agent's device to the agent over loopback**, never through the server. The cached UI shows a job that waits for on-site approval, and the person approves or refuses it there.
2. **The listener opens only while a job waits for on-site approval.** It opens when such a job is delivered and closes when the job is approved, refused, cancelled or past its start deadline (which ends the job). It accepts only the approval and the refusal of the jobs that wait, nothing else. This is a third exception to design principle 2, with the same origin, Host and CSRF checks as the offline listener (5.7.1, 13.3).
3. **The approver proves who they are with an approval token.** While signed in, the browser fetches from the server a short-lived token, signed with the server's instruction key under a domain tag of its own (a new tag through `sign_tagged`, one tag per signed purpose, ADR-459, ADR-504), that names the operator, the agent and the job. The server issues it only to an operator it allows on the agent (its allowed-user list, design 6.8 axis 2); the agent holds no such list (ADR-483 Decision item 6). The agent checks the token's signature, operator, agent, job and expiry, and on the `personal` preset also that the approving operator is the registered owner, as it does for a job (ADR-483); on `shared` it relies on the server's choice. Any operator the server allows may approve, not only the one who created the job, so a remote operator can create a job that a person at the vehicle approves.
4. **The agent holds the job until then.** Nothing is sent to the vehicle before the approval. The approval or refusal, with the operator and the time, is written to the journal and reported to the server, and the server writes an audit row for it.
5. **A server that has been taken over is an accepted risk in M4.** It serves the UI, so its page could send an approval from the device's browser with a token it signed itself. The listener's short opening and the single operation limit this, but do not prevent it. Before ECU firmware writes use on-site approval (M6), a check that does not pass through the server is added, for example a code the agent itself shows that the person types in.

Rejected:

- **Approval through the server.** It is easier to reach from any device, but it cannot show that the person was at the vehicle, and the agent would have to trust what the server says.
- **A dialog of the agent's own.** An agent running as a service (device mode) has no screen to show it on.
- **A listener open whenever the agent is online.** It is simpler, but it would leave a far larger opening than design principle 2 allows.
- **Only the job's creator may approve.** That rules out a remote operator creating a job for a person at the vehicle.

## Consequences

- The agent gains a listener lifecycle tied to waiting jobs, beside the offline one.
- The server gains a route that issues approval tokens and an audit event for the approval.
- The server needs to know that a job waits for on-site approval: the instruction's confirmation level, and how it reaches the agent, are settled by the implementing work.
- M6 depends on the added check of item 5 before firmware writes rely on on-site approval.

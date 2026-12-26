# ADR-562: The On-Site Approval Token Lives Five Minutes, and the Decision Is Reported as an Agent Event

**Date:** 2026-12-23
**Status:** Accepted (detailed by ADR-564; Decision item 3 amended by ADR-569: no token once a cancel is asked for; Decision item 1 amended by ADR-580: the token names the decision, layout version 2)
**Affects:** design 5.3, 6.3, 6.8, 11.1; `docs/glossary.md`, `db/README.md`, `api/openapi.yaml`, `api/asyncapi.yaml`; `crates/shared-crypto` (`approval`), `crates/shared-proto` (`ApprovalToken`, `AgentEventKind::OnSiteDecision`), `crates/server` (`approval_tokens`, `agent_events`, `audit`); details ADR-559

## Context

ADR-559 has the browser on the agent's device fetch a short-lived token from the server and hand it to the agent, and has the agent report the approval or refusal for the server to audit. It left open how long the token lives, what it looks like, for which job states the server issues it and how the report reaches the server.

## Decision

1. **Layout and signature.** The token is the job instruction's envelope (ADR-461) over a postcard payload of its own: version 1, tenant ID, operator ID, agent ID, job ID, time of issue and time of expiry. It is signed with the instruction key under the tag `nekoguruma on-site approval token`.
2. **Lifetime 5 minutes.** The token is fetched when the person is about to decide, so it need not outlive that; the browser asks again after expiry.
3. **Issue.** The server issues it to an operator on the allow-list of the job's unrevoked agent, for a job whose confirmation level is `onSiteApproval` and whose state is before the start (`received`, `precheck`, `ready`), whose start deadline has not been reached and for which no approval is recorded. Issuing writes no audit row: it changes nothing, and the decision that uses the token is recorded.
4. **Report.** The agent reports the decision as a new numbered event kind, `onSiteDecision` (job, operator, approved or not, device time), through its outbox, so it is delivered and deduplicated like a job state (5.3).
5. **The server records as reported.** In the transaction that stores the event it writes `onSiteApproved` or `onSiteRefused` and, for an approval, stamps the job. It does not check the operator against the allow-list or the job's state again. It records nothing for a job that is not the sending agent's.

Rejected:

- **A 2-minute lifetime.** It leaves little room for a person who reads the job before deciding, or for a slow link.
- **A lifetime to the job's start deadline.** A deadline may be a day away, and a token taken from the browser would stay usable that long.
- **A message of its own for the report.** A message outside the outbox would need its own delivery and deduplication.
- **Auditing the issue.** A row per request would record that a page asked, not what anyone decided.
- **Checking the operator against the allow-list when the report arrives.** The report describes what already happened at the vehicle, possibly long after; a list changed in between would drop the record of it.

## Consequences

- A token stays usable for up to 5 minutes after its operator is taken off the allow-list or the job ends; the agent's own checks (ADR-559 item 3) still apply.
- The audit row's operator is the agent's word. An agent that has been taken over can name any operator, as it can report any job state.
- A report with an operator ID that is not a UUID is stored as an event and records no audit row, since the column cannot hold it.
- A verifier of the token checks its signature with `shared_crypto::approval` and reads and judges its body with `ApprovalToken::decode` and `ApprovalToken::check`.

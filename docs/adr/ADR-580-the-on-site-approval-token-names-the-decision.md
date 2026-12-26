# ADR-580: The On-Site Approval Token Names the Decision

**Date:** 2026-12-26
**Status:** Accepted
**Affects:** design 6.3, 6.8, 11.1; `docs/glossary.md`, `api/openapi.yaml`; `crates/shared-proto` (`ApprovalToken`, `OnSiteDecision`), `crates/server` (`approval_tokens`, `register`, `operator_session`), `crates/agent` (`intake::approval`); amends ADR-562 item 1

## Context

ADR-559 has the browser on the agent's device hand the server's token to a listener on a loopback port. ADR-562's token named the tenant, the operator, the agent, the job and its times, and the approval or refusal travelled beside it, unsigned. Another program on the device that holds that port receives what the browser sends. With such a token it could give the agent the opposite of what the person chose: approve a job the person refused.

## Decision

1. **The decision is signed.** The token's payload names the decision, approve or refuse (`OnSiteDecision`). The layout version is 2.
2. **Version 1 is refused.** Nothing on the device had consumed a version 1 token, so there is no migration.
3. **Asked for when the person chooses.** `POST /v1/jobs/{jobId}/on-site-approval-token` takes a required body, `{"decision":"approve"}` or `{"decision":"refuse"}`, judged before the job is looked up. The browser asks when the person chooses, and asks again to change the choice. Issuing still writes no audit row (ADR-562 item 3 and its rejection of auditing the issue stand).
4. **The agent takes the decision from the token alone.** No separate input says it (`JobIntake::decide` takes the job and the token).

Rejected:

- **The decision beside the token, protected by the listener's checks.** The Origin, Host and header checks are made by the listener; a program that has taken the port is in the listener's place and makes none.

## Consequences

- For one job and agent, a program that holds the port can withhold a token, or delay it within its 5 minutes, but cannot make a decision the person did not choose. The token names no ownership generation (ADR-562), so within those 5 minutes a job that went from the approving agent to another and back could be decided by a replay of the earlier approval. This is recorded as an open item.
- The listener's answer proves nothing to the page. A program on the port can answer a refusal with the listener's success answer and deliver an earlier approval up to 5 minutes later. The page shows the outcome as the server has it (the job's state, which follows the agent's reports), not the listener's answer.
- A person who changes their mind after approving can cancel the job through the server (`POST /v1/jobs/{jobId}/cancel`), which reaches the agent over the control channel, where a program on the port cannot catch it. A later token is then refused because the job no longer waits. The cancel needs the role `worker` while a token needs none, and a program that delivers the approval at once delivers what the person chose at that moment.
- A token is not withdrawn by a later one. A program that received an approval, and then a refusal from a person who changed their mind, holds both until the first expires and can deliver either. The first decision the agent takes stands (ADR-564). Having the agent take only the newest-issued token would not help: the program on the port chooses which tokens the agent sees, the agent acts on the first one at once, and `issuedAt` counts whole seconds, so two tokens can tie.
- The page cannot prepare a token before the person chooses.

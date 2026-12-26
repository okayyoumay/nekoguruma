# ADR-577: The Loopback Listener's Port Is One Installation Key, Sent at Registration and Returned With the Approval Token

**Date:** 2026-12-26
**Status:** Accepted
**Affects:** design 5.2, 6.3, 6.4, 6.7; `api/openapi.yaml`, `db/migrations/0024_agent_approval_port.sql`, `db/README.md`; `crates/shared-proto` (`DEFAULT_LOCAL_PORT`), `crates/agent` (`installation`, `registration`, `connect`), `crates/server` (`register`, `approval_tokens`); details ADR-559 and ADR-564

## Context

On-site approval goes from the browser on the agent's device to the agent's loopback listener (ADR-559, ADR-564), and the browser must know which port that is. The page comes from the server, which cannot look at the device, and probing ports from the page would send a signed approval token (ADR-562) to whatever answers. The offline listener of design 5.2 is on the same interface for the same browser.

## Decision

1. **One installation key.** `local_port` in `agent.toml` is the port of the agent's loopback listener, for on-site approval and for offline work alike. It is an integer from 1 to 65535, 8099 when absent (the port `api/asyncapi.yaml` gives the offline listener). The agent refuses a value equal to the port of `server_url`, the default included: both addresses are this device's loopback address, so the listener could not have a port the server holds.
2. **Sent at registration, outside the signed transcript.** `ngr-agent register` sends it as `approvalPort`, an integer beside the code, key, mode and proof, and keeps it in the registration record. The proof does not cover it. The port only tells a browser where to send: the agent judges a decision by the token's signature, operator, agent, job and expiry (ADR-562, ADR-564), whichever port it arrives on, and the server returns the port to the browser in an answer that carries no signature of the agent's, so covering it in the proof would let nobody check it. The transcript and its tag therefore stay as they are. The server takes the field as optional and refuses (400) a value that is not an integer from 1 to 65535; every other unknown field is still refused.
3. **Kept and returned by the server.** The server stores it in `agents.approval_port` (migration 0024, nullable, range-checked), and the answer of `POST /v1/jobs/{jobId}/on-site-approval-token` carries `approvalPort`: the stored value, or 8099 for a row with none, which is every agent registered before the column.
4. **A changed port needs a new registration.** The server's value is set at registration only. `connect` warns when `local_port` differs from the registered port (the record's, or 8099 for a record without one) and goes on: its other work does not depend on the port. `register --replace` sends the new one, and gives the agent a new ID.

Rejected:

- **Two keys, one per use.** The same browser reaches the same process for both, and nothing needs them apart.
- **A fixed port.** A device where another program holds it could not use either listener.
- **The port in the signed transcript.** It needs a new transcript version and protects nothing (item 2).
- **Reporting the port over the control channel**, in the capabilities report. The server would follow a change without a new registration, but the maintainer chose registration.
- **Refusing to connect on a mismatch.** It would stop every job of a device over a port only on-site approval uses.

## Consequences

- A port changed in `agent.toml` without a new registration leaves the browser at the old port, so approvals do not reach the agent; only the warning of item 4 says so.
- The port is one per device's installation file, so in user mode the agents of several accounts have the same one. What a listener does when the port is taken is the listener's decision.
- A registration record that names a port is not read by an agent built before the field, since the reader refuses unknown fields, and such an agent registers again. A server built before the field refuses the registration of an agent that sends it.

# ADR-523: An Offline Agent Runs Read-Only Procedures From a Signed Kit, and the Server Records the Runs on Reconnection

**Date:** 2026-12-04
**Status:** Accepted
**Affects:** design 5.7, 5.7.1, 6.1, 9.5, 11.1; `api/asyncapi.yaml`, `api/openapi.yaml` (kit delivery, offline-run events, the `offlineExecution` capability); `crates/agent` (`policy`, `instruction`, `journal`, `outbox`, the offline listener); `crates/server` (kit issue, run intake, audit); `db/migrations/`, `db/README.md`; `docs/glossary.md`

## Context

Design 5.7 lets an agent start a job offline only when that job was issued and its package fetched while the agent was online. On a standard (cloud) deployment, an operator at a vehicle with no network can therefore do nothing that was not planned in advance for that vehicle. The maintainer asked for an offline mode that gives the minimal diagnostic functions with no per-job planning, and that the UI switches to by itself when the network is gone.

Some operations cannot work offline whatever the design:

- SecurityAccess needs a key from the server, and the device holds none (ADR-259, design 8.10).
- A vehicle that needs OEM or secure-gateway authentication needs the provider's online exchange (8.10, ADR-237 item 4).
- Two-person approval, and procedures with an operator form or record input, need the server (6.3, 8.6, ADR-340).

The maintainer compared four options on 2026-12-04: keep pre-fetched jobs only and make the automatic switch explicit; a signed read-only kit that runs on any vehicle; a local server bundled on each device that the device falls back to; or no change now. The maintainer chose the read-only kit, then confirmed the seven choices of its design summary as recommended.

The agent already has the gate this needs. A release build judges every program under `Permission::ReadOnly` (`policy::check_program`), which refuses SecurityAccess, routines, flash transfer and every service outside the application layer's read-only list.

## Decision

1. **The offline kit.** While an agent is online, the server issues it an offline kit: a signed envelope under the instruction key (11.1, ADR-504), opened by the same gate as an online command. The kit names the agent, the operator it was issued to, its issue time, its expiry, its run limit, and the procedures it carries. Each procedure is an IR document named by its hash, fetched over the data channel like a job's documents (14.3), together with the vehicle and ECU definitions that select it (8.8.2). The server renews the kit while the agent is connected, so the agent always holds a current one. A new kit replaces the earlier one at once.
2. **Read-only only.** The agent accepts a kit only when every procedure in it passes `policy::check_program` under `Permission::ReadOnly`, in every build, the simulator's included. The agent checks again before each run. So SecurityAccess, routines, writes, flash transfer and clearing diagnostic information can never run from a kit. The procedures are ECU identification and VIN reads (ADR-327), reading DTCs and reading the data identifiers the vehicle definitions declare. Generic OBD reads (ADR-237 item 2) join when the OBD application layer gets its own read-only list beside UDS's. That list leaves out the mode that clears emission-related diagnostic information.
3. **Validity.** A kit is valid for 24 hours from its issue time and for at most 100 runs. The agent judges the expiry against the later of its clock and its persisted highest issue time, with the same function and raise as a job's start deadline (ADR-486), so setting the clock back cannot extend a kit beyond what that rule bounds. Each run counts against the limit in the journal before the run starts, so a crash cannot give a run back. An expired or exhausted kit starts nothing and says so to the browser.
4. **Who gets a kit.** The server issues kits only to an agent whose connection preset is `personal` or `personalRemote`, and only for that agent's owner. On those presets the agent matches the kit's operator against the owner in its registration record (ADR-483), so the operator check holds without the server. An agent on the `shared` preset gets no kit. An agent whose capabilities report does not say it can run offline (`offlineExecution`, 9.5, ADR-521) gets no kit.
5. **Any vehicle.** A kit is not bound to a VIN. Offline, the agent first runs identification (ADR-327), then picks the procedures whose vehicle and ECU definitions in the kit match. When nothing matches, only procedures that need no vehicle definition run. The agent's own exclusive control of the VCI and the vehicle (8.8) still applies. The server's vehicle lock does not, since the server is unreachable.
6. **Starting a run.** The operator starts a kit procedure from the cached UI over the offline local connection (5.7.1). The agent creates the run's job ID itself, as a random UUID, records the run in the journal, and reports its states through the outbox, as any job's. The browser authenticates to the local listener with the offline token fetched with the kit, valid as long as the kit.
7. **The server records the run on reconnection.** A run's first outbox event names its kit and carries the run's procedure, the VCI, the vehicle it identified and the agent's start time. The server checks that the kit is one it issued to this agent and operator, and that the run fits within the kit's run limit. It then creates the job as an `acquire` job marked `offline`, with the kit's operator as its operator, and writes the job's audit row in the same transaction (ADR-484). The times the agent reports are recorded as device times and are not trusted as the server's own. A run whose kit the server did not issue, or that exceeds the limit, is refused: the server records it in an audit row and a warning, and creates no job.
8. **Reconnection reconciliation.** An offline run is not a job the server delivered, so ADR-520 item 4 never ends it. The agent may list it in `heldJobs`; the server ignores an ID for which it holds no delivered job.
9. **The automatic switch.** When the agent's control connection is down, the agent opens the offline listener (5.7.1). The cached UI switches to offline mode on its own when the server cannot be reached and the listener answers, and shows that it is offline. When the connection returns, the agent stops accepting new runs on the listener, and the UI switches back. A run already started goes on to its end; its states reach the server through the outbox.

## Consequences

- **Offline diagnosis is limited to reads.** An operator who needs a write, a routine, SecurityAccess or an authenticated gateway offline still needs a job issued and fetched in advance (5.7), and some of those still cannot run offline at all.
- **The server learns of offline runs only after the fact.** Two devices can read the same vehicle offline at the same time, since only the agent's own exclusive control applies. Reads change nothing on the ECU, so this is accepted.
- **Device times are not trusted.** An offline run's start and end are the device's report. The audit row records them as such, beside the server's time of receipt.
- **A stolen device with a current kit can read vehicles for up to 24 hours or 100 runs.** It can only read, and only as the owner whose kit it holds. Revoking the agent stops renewal but not a kit already held. The TPM-held key of M6 (16.3) makes the device harder to copy, not the kit shorter.
- **Shared devices have no offline kit.** A later decision can add one with an allowed-operator list held by the agent.
- **Generic OBD comes later.** Generic OBD reads need the OBD application layer's read-only list, which comes with the generic OBD package (ADR-237 item 2).
- **Follow-up work.** The kit, its renewal and intake, the agent's offline runs, the listener and the cached UI are implementation work for M4, recorded in the backlog.

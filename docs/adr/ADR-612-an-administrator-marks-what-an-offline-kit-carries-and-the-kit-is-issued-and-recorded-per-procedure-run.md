# ADR-612: An Administrator Marks What an Offline Kit Carries, and the Kit Is Issued and Counted per Procedure Run

**Date:** 2027-01-01
**Status:** Accepted (item 5 detailed by ADR-615: the offline token, the receive order, the answer and the documents served)
**Affects:** design 5.7.2, 6.8, 14.3; `crates/diag-ir` (`policy`, `sources`, `link`, `plan_check`), `crates/agent`, `crates/server` (`offline_kit`, `audit`, `problem`; kit issue and run intake), `db/migrations/`, `db/README.md`, `api/openapi.yaml`, `api/asyncapi.yaml`; details ADR-523 items 1 to 3, 6 and 7; revises ADR-497 item 2

## Context

ADR-523 has the server issue offline kits and record their runs, and ADR-593 and ADR-594 fix the kit's format and how the agent holds it. Nothing said which of a tenant's stored documents a kit carries, when a kit is issued, what the server does when an agent refuses one, what counts as a run, or how the documents of a kit reach the agent when there is no job. The agent refuses a kit whole when one of its procedures fails its check, so a wrong choice of documents leaves an agent with no kit at all. The maintainer decided the points below.

## Decision

1. **The selection is marked by an administrator.** An administrator with no scope (design 6.8) marks and unmarks the tenant's stored ECU documents as carried by the offline kit, and may mark one identification plan. Marking another plan replaces the earlier one in the same transaction, so the tenant has at most one, which the database enforces.
2. **A mark is refused for a document the agent would refuse.** Before it marks an ECU document, the server applies the agent's whole check of a kit's procedure: the program can be run, it names only what the document declares, it sends only what the read-only permission allows, the document declares a usable link, and it needs no artifact, no HMI or record instruction and no actuator test. The check lives in `diag_ir::policy`, which the agent and the server both call; a check of the request policy alone would let a marked document make an agent refuse the whole kit. Before it marks an identification plan, the server likewise applies the agent's whole check of a plan before any link opens to the plan and every document it names; that check is `diag_ir::plan_check`, which both call. That the kit lists every document of the plan that carries a procedure (ADR-593) is a property of the set of marks, which issue has to satisfy, not a mark.
3. **Issue and renewal.** The server issues a kit when an eligible agent connects (the `personal` or `personalRemote` preset, reporting `offlineCapable`), every 12 hours while it stays connected, and when the tenant's marks change. Each kit's issue time is strictly later, in whole seconds, than the agent's previous one (ADR-594 item 2).
4. **A refusal waits for the next issue.** When an agent refuses a kit, the server records the reason in an audit row and a warning, and sends no kit again until the next renewal or reconnection.
5. **The offline token and delivery.** The offline token is a token of its own, which the server signs under its own domain tag, delivered with the kit and expiring with it. The kit travels over the control channel, and the agent answers that it accepts or refuses it. Its documents are fetched through the download route that a job's documents use, naming the kit ID in place of a job, and only for the hashes the kit lists (revising ADR-497 item 2).
6. **A run is one procedure started.** Each procedure started counts as one run against the kit's limit, identification included, and the agent and the server count the same way. The check the agent makes before each run covers only the procedure started.
7. **Recording.** The server holds the kits it issued in a table `offline_kits`, and a column of `jobs` marks an offline run. A run ID sent again creates nothing twice.

## Consequences

- A mark reads the document from the object store and walks its program, so it costs more than a setting change.
- The check is judged when a document is marked. A later server or agent whose check is stricter can refuse a document that is already marked; item 4 then reports it.
- A stored document never changes, so a mark stays true to the bytes it was judged on.
- The kit's rules over the set of marks, among them that a document of the plan that carries a procedure is also one of the kit's documents (ADR-593), are not judged at a single mark. Issue has to satisfy them.
- Marking a plan reads every document it names, so its cost and memory grow with the plan.

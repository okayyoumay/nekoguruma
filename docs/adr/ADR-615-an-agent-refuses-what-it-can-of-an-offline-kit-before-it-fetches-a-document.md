# ADR-615: An Agent Refuses What It Can of an Offline Kit Before It Fetches a Document

**Date:** 2027-01-02
**Status:** Accepted
**Affects:** design 5.7.2, 11.1, 14.3; `crates/shared-proto` (`offline_token`, `control`), `crates/shared-crypto` (`offline_token`), `crates/agent` (`offline_kit::receive`, `offline_kit::store`, `control`), `crates/server` (the kit's document download), `api/asyncapi.yaml`; details ADR-523 item 6 and ADR-612 item 5

## Context

ADR-612 item 5 has the server deliver an offline kit over the control channel with an offline token of its own, and the agent accept or refuse it and fetch its documents through the download route. It leaves open what the token holds, in what order the agent checks a delivered kit beside fetching its documents, what happens when kits arrive faster than they are handled, and what the answer can say. ADR-593 item 5 also has the documents of an identification plan read by the plan's own hashes, so a plan-named document that carries no procedure is not among the kit's document hashes, which are all ADR-612 item 5 lets the route serve. The maintainer confirmed the points below.

## Decision

1. **The offline token.** Its payload is the postcard struct `OfflineToken`: version 1, the kit ID, the agent ID, the operator ID and the expiry, the last four each equal to the kit's. It is at most 4 KiB and travels in the job instruction's envelope, signed with the instruction key under the tag `nekoguruma offline token`.
2. **The receive order.** The agent (a) opens the kit, which must be the one the message names; (b) verifies the token and matches it against the kit; (c) refuses a kit that has expired; (d) refuses it if the preset takes no kit or the operator is not the owner (ADR-593 item 4); (e) refuses it if it is stale: another envelope than the held one, not issued later (ADR-594 item 2); (f) fetches and caches every document the kit needs; (g) judges the kit; (h) refuses it if it has expired meanwhile; (i) keeps it; (j) answers. The first step that fails decides the answer.
3. **Why this order.** Steps (a) to (e) need no document, so a kit that would be refused anyway costs no download. The preset and operator checks are the first two of ADR-593 item 5's order, so among the judgement's own checks a kit that fails several still gets the code it got before; the judgement repeats them. A stale kit whose documents would also be refused is answered `stale`. A fetch takes time, so the expiry is judged again before the kit is kept.
4. **The issue-time mark.** It is raised at step (c), so by every kit that opens with its own token, whether it is offered to the store or not (a superset of ADR-594 item 4).
5. **One waiting kit.** The agent handles one kit at a time and does not interrupt it. One more waits, and a newer arrival replaces it; the replaced kit is logged with its ID and gets no answer. A later kit always wins in the store (ADR-594), and the server sends a kit again at the next renewal.
6. **The answer.** `offlineKitAnswer` carries the kit ID and one outcome: `accepted`, or why the kit was refused: `malformed`, `unsupportedVersion`, `unknownKey`, `badSignature`, `notForThisAgent`, `tokenRefused`, `expired`, `stale`, `presetTakesNoKit`, `operatorNotAllowed`, `documentUnavailable`, `notReadOnly`, `needsServer`, `actuatorTest` or `storeFailed`.
7. **The token is not stored.** On site the browser presents it, and the agent checks its signature and fields each time, so ADR-594's file does not change. How the browser gets the token is left to the offline local listener.
8. **What the download route serves for a kit.** Naming the kit, it serves the document hashes the kit lists, the kit's plan and the documents that plan names. This is how "the hashes the kit lists" of ADR-612 item 5 is read.

## Consequences

- The server, when it serves a kit's documents, has to know which documents the kit's plan names.
- A server that sends kits faster than an agent handles them gets no answer for the ones in between, so it cannot take a missing answer for a refusal.
- A kit that is refused before the fetch leaves nothing in the agent's document cache.

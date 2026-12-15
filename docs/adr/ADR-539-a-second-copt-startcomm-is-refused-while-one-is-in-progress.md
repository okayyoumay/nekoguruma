# ADR-539: A Second PDU_COPT_STARTCOMM Is Refused While One Is in Progress

**Date:** 2026-12-14
**Status:** Superseded by ADR-541
**Affects:** `crates/j2534-0404-service` (`service.rs`: `CopEntry::start_comm`;
`rpc_primitive.rs`: the `CoptStartcomm` arm of `StartComPrimitive`; `tests/grpc_mock/j1939.rs`),
`docs/rpc-api-guide.md`, `docs/j2534-0404-architecture.md`,
`crates/j2534-0404-service/docs/implementation-notes.md`

## Context

`StartComPrimitive` refuses a `CoptStartcomm` with `PDU_ERR_CLL_CONNECTED` once the link's
`comm_started` is set, but `comm_started` is set only when a start completes. A second start
issued while the first is still queued or executing passed that check, and both ran. On an SAE
J1939 link with address negotiation, the second start's claim then replaced the first one's
(ADR-179, ADR-180), so the address the client saw claimed was not the one the link ended up
defending, and the two concurrent RPCs could both be admitted. The stop already has the
matching guard: a second `CoptStopcomm` while one is in flight is refused with
`PDU_ERR_RESOURCE_BUSY` (ADR-085 amendment, `stop_comm_pending`). The maintainer decided that
the start gets the same guard, on every protocol.

## Decision

1. **A second start is refused while one is in progress.** `StartComPrimitive` refuses a
   `CoptStartcomm` on a link that already has an admitted `CoptStartcomm` that is still live
   (queued or executing) and not marked cancelled. The refusal is synchronous:
   `FAILED_PRECONDITION` with `PduErrResourceBusy` and the text "PDU_ERR_RESOURCE_BUSY: a
   CoptStartcomm is already in progress for this ComLogicalLink", the stop's wording for the
   stop's case. The refused start's `primitives` entry is removed; nothing of the first start
   changes, its claim included.
2. **In progress means a live `primitives` entry flagged as an admitted start.** `CopEntry` gains
   `start_comm`, set only in the critical section that re-checks `comm_started` (holding
   `logical_links`, then `primitives`, ADR-080). The check and the flag are set in that one
   section, so of two concurrent starts exactly one is admitted and the other refused; neither
   can be refused for the other while both are refused. The flag needs no lifecycle of its own:
   every end of a start removes its entry (`emit_terminal_if_live`), and with it the flag.
3. **A cancelled start no longer counts.** A start that `CancelComPrimitive` marked in the link's
   `cancelled_cops` ends Cancelled without running when the poll task dequeues it (or at its next
   wait, if it was executing, ADR-528), so it does not block a new start, even while a suspended
   queue still holds it. On resume the cancelled start ends Cancelled and the new one runs.
4. **The order of the checks is unchanged.** `comm_started` is checked first, so a start on a
   link whose communication is already started is still refused with `PDU_ERR_CLL_CONNECTED`.

## Consequences

- A client that issued overlapping starts now gets the second refused instead of both running.
  A client that wants to restart issues a `CoptStopcomm` first, as it already had to once a start
  completed, or cancels the queued start.
- A client `CoptStartcomm` queued ahead of a pending `CoptStopcomm` (ADR-536 Decision item 5) now
  needs a start admitted before another completes, so it is reached only when a start cancelled
  while executing still completes after a new start was admitted. Item 5's rule stays for that
  case; no gRPC test can hold the window open, and the test that covered it with two queued starts
  now checks the refusal instead.
- The check scans `primitives` for the link's entries on each `CoptStartcomm`, a cost linear in the
  live primitives, paid once per start.

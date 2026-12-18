# ADR-528: A Cancelled Executing Primitive Stops at Its Next Wait and Writes Nothing More

**Date:** 2026-12-07
**Status:** Accepted (the last Consequence, on a `PDU_COPT_STOPCOMM` start marking an executing primitive, superseded by ADR-536, which also settles the transmit-buffer question; a receive phase's CANCELLED is sent by its caller after the primitive's cleanup, ADR-546)
**Affects:** `crates/j2534-0404-service` (`events.rs`: `isotp_send`, the RC21/RC23 request-time wait, the `cancelled_cops` take step; `rpc_primitive.rs` comments), `docs/j2534-0404-architecture.md`, `docs/rpc-api-guide.md`; extends ADR-053 and corrects the note in ADR-087 that chunking the request-time sleep leaves send-receive timing unchanged

## Context

The service's documents said that a primitive already executing runs to completion after `CancelComPrimitive`. The code did not do that in most waits: the response wait, the FlowControl (N_Bs) wait, the pre-write bus gap and the delay primitive each look at the primitive's `cancelled_cops` mark on every 10 ms poll pass (ADR-002, ADR-053) and end the primitive with one `PduCopstCancelled`. Two waits ignored the mark:

- the software ISO-TP ConsecutiveFrame block (`isotp_send`): after a cancel the remaining frames were still written, paced by the ECU's STmin (seconds for a long request), holding the channel and writing to the ECU after the client was told the primitive was cancelled;
- the RC21/RC23 request-time wait of a cancellable send-receive: the chunked sleep never looked at the mark (ADR-087's amendment drained the mark there only for the non-cancellable StopComm), and the request was written again after it.

A disconnect of a link on a channel that a sibling link keeps open has the same effect on the first wait: it clears the link's marks, so the block saw no mark and kept writing frames for a link that had already been torn down.

ISO 22900-2:2022 8.2.6.6 describes cancelling an executing primitive as ending it with no further interaction with the ECU.

## Decision

1. Every wait of a cancellable executing primitive (the response wait, the FlowControl wait, the pre-write bus gap, the delay primitive, the ConsecutiveFrame block and the RC21/RC23 request-time wait) checks the mark at most one poll interval (10 ms) or one STmin apart. The ConsecutiveFrame block runs the tester-present dispatch before each STmin check and checks after each STmin sleep and before each frame write; the RC21/RC23 request-time wait checks after each 10 ms chunk.
2. After the mark is seen, or after the primitive's link was torn down (the primitive is no longer in `primitives`, which `cancel_link_cops` ensures), the worker writes nothing more for the primitive. The block ends with the transmit failure `Cancelled`, which the callers already turn into exactly one terminal status through the first-wins removal from `primitives`. The request-time wait ends and skips the retransmit; the receive loop's per-pass check stays the single place that takes the mark and emits the status.
3. A native call that has been made is never interrupted, and the read timeout stays 0.
4. `Ok` from `CancelComPrimitive` means the request was accepted. The end of an executing primitive is its single `PduCopstCancelled` status, which may follow by up to one poll interval or one STmin.
5. A teardown of the link (disconnect, destroy) stops a paced send the same way as a cancel.
6. `CoptStopcomm` stays non-cancellable (ADR-085, ADR-087), and a cycle parked between sends stays as ADR-053 describes. The lock order stays `logical_links` then `primitives` (ADR-118). `take_cancel_mark` is the one step that takes a primitive's mark. The FlowControl wait and the ConsecutiveFrame block ask `cop_must_stop` (take the mark, or find the primitive gone after a teardown); the RC21/RC23 request-time wait asks `cop_stop_requested` (the same test without taking the mark, so the receive loop's bottom stays the one place that emits the status). The dequeue and cleanup sites, and the drain of the `!cancellable` StopComm, take the mark inline.
7. In native ISO15765 and K-line mode the adapter may finish a segmented transmit it has already taken when the cancel arrives; the worker does not clear the adapter's transmit buffer on a cancel.
8. A response already under way keeps its FlowControl handling and is discarded after the end, as before.

## Consequences

- The ECU sees an aborted segmented request when a cancel lands in the middle of a software ISO-TP send; its own receive timeout ends the partial reception (ISO 15765-2:2024 9.8.2, the receiver's Cr timer).
- In native mode the cancel cannot stop a transmit the adapter already took (item 7); whether to clear the transmit buffer on a cancel is open.
- A cancel now cuts the RC21/RC23 request-time wait instead of waiting it out and writing the request again.
- The next primitive in the queue starts as soon as the cancelled one ends, not after the rest of the paced send.
- A `PDU_COPT_STOPCOMM` start marks an executing primitive of the link too (as on main, where the receive loop already honoured it), so with this ADR it also cuts that primitive's paced consecutive-frame send or RC21/RC23 wait. Whether StopComm's sweep should spare an executing primitive (ISO 22900-2:2022 8.2.6.6, which says a new primitive does not cancel a running one) is an open question this ADR does not settle.

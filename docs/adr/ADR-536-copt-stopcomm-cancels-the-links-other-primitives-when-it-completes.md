# ADR-536: PDU_COPT_STOPCOMM Cancels the Link's Other Primitives When It Completes

**Date:** 2026-12-13
**Status:** Accepted (Decision item 2's TP2.0 broadcast-periodic exception and item 4 superseded by ADR-538: the completed stop stops and cancels it too, and a start it marked is not reserved)
**Affects:** `crates/j2534-0404-service` (`rpc_primitive.rs`: the `CoptStopcomm` arm of `rpc_start_com_primitive`, the TP2.0 broadcast-periodic reservation; `events.rs`: `handle_stop_comm`'s terminal block, the client `CoptStartcomm`'s J1939 claim; `events_j1939_claim.rs`: `run_j1939_claim_loop`), `docs/j2534-0404-architecture.md`, `docs/rpc-api-guide.md`, `crates/j2534-0404-service/docs/implementation-notes.md`; amends ADR-002, ADR-085 and ADR-180 Decision 24; supersedes ADR-528's last Consequence and settles its transmit-buffer question

## Context

When a `PDU_COPT_STOPCOMM` was started, `rpc_start_com_primitive` marked every other primitive of the link in `cancelled_cops` before queueing the stop, and `handle_stop_comm` cancelled nothing when it ran (ADR-002 describes the marks, ADR-085 the stop). So a send-receive queued ahead of the stop never ran, and one started after the stop, while the stop still waited in the queue, ran after it. A primitive executing when the stop was started was cut at its next wait (ADR-528, last Consequence).

ISO 22900-2:2022 orders the link's queue first in, first out (8.4.17.2), and has a stop that executes successfully put the link ONLINE and cancel, at that point, every primitive still in the queue and every one executing, periodic ones named (8.4.17.2.1 item g, 8.4.17.2.2, Table 8). Starting a primitive never cancels a running one (8.2.6.6). The `iso22900` worker leaves this to the vendor library, and the agent relies on the standard's behaviour (design 8.2.5, ADR-418 item 4).

ADR-528 left two questions open: whether the stop should spare an executing primitive, and whether a cancel of an executing send-receive in native ISO15765 or K-line mode should clear the adapter's transmit buffer.

## Decision

1. Starting a `PDU_COPT_STOPCOMM` cancels nothing. The stop waits its turn in the queue; a primitive ahead of it runs to its own end.
2. When the stop completes, in the critical section of `handle_stop_comm` that clears `comm_started` (lock order `shared_channels`, then `logical_links`, then `primitives`; ADR-080, ADR-118), every other primitive of the link is marked in `cancelled_cops`: those still queued or held in `tx_held`, and those executing, which in this worker are the started cyclic send-receives (resting between cycles, parked or re-enqueued, ADR-053) and the detached receive registrants (ADR-100, ADR-182). Each ends with its one `PduCopstCancelled` through the existing consumers of the mark, with two additions so that no end waits on something the stop does not control: the swept items held in `tx_held` are taken out and ended at once (a held queue can stay blocked by a sibling link's transmit lock), and the detached registrants are reaped right after it, with no poll pass in between, so none of them receives a frame after the stop. All of these statuses follow the stop's own `PduCllstOnline` and `PduCopstFinished`, as Table 8 orders them and as the queued ones end at dequeue. The stop itself and the link's TP2.0 broadcast-periodic primitive (ADR-192), read from the same guard, are not marked. The broadcast-periodic exception is kept from the start-time sweep on purpose: a mark alone cannot end its native periodic message (only `CoptCancel` or a teardown stops it), and marking it would make `GetStatus` report Cancelled while it still transmits. 8.4.17.2.1 item g would have the stop end it too; that is left as an open item.
3. The sweep runs exactly where `handle_stop_comm` clears `comm_started`, and nowhere else: a stop that never runs (cancelled while queued or held, `CLEAR_TX_QUEUE`, a reset), finds its link gone or reconnected, or ends on a channel loss or teardown cancels nothing of its own; the teardown path (`cancel_link_cops`) cancels then.
4. A TP2.0 broadcast-periodic primitive removes its own mark when its reservation is published, in the same critical section, so a mark set while its start was in flight never makes `GetStatus` report Cancelled for a live periodic message.
5. Since a `PDU_COPT_STARTCOMM` queued ahead of a stop now executes while `stop_comm_pending` is set, the J1939 address claim of a client `CoptStartcomm` ignores a pending stop; only the spontaneous reclaim, which has no primitive of its own, ends on one (this narrows ADR-180 Decision 24).
6. A cancel of an executing send-receive in native ISO15765 or K-line mode does not clear the adapter's transmit buffer (ADR-528 item 7 stays): the clear would also drop the channel's other transmits, a sibling link's included.

## Consequences

- A send-receive queued ahead of the stop is sent and answered; one started after the stop but before it completes ends Cancelled and writes nothing; one started after the stop completes runs on the ONLINE link.
- An infinite cyclic send-receive or an IS-CYCLIC receive ends when the stop completes, on every protocol.
- The stop can now wait behind long primitives ahead of it (a delay, a long receive phase); its own completion comes later than before.
- A `CoptUpdateparam` or `CoptRestoreParam` started after the stop is cancelled, so its promotion does not happen. The exception is a recovering `CoptUpdateparam` under an error suspension of the queue, which already overtakes held items (`recovery_bypass`), so it runs ahead of a held stop.
- The ADR-528 Consequence that a stop's start cuts an executing primitive's paced send no longer holds.
- A primitive whose `StartComPrimitive` has inserted it into `primitives` but not yet queued it when the stop completes is marked; if that call then rolls back, the mark stays unused until the link is disconnected. It names a handle that no longer exists, so nothing reads it.

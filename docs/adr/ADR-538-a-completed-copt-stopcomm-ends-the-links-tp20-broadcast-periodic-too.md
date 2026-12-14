# ADR-538: A Completed PDU_COPT_STOPCOMM Ends the Link's TP2.0 Broadcast Periodic Too

**Date:** 2026-12-14
**Status:** Accepted
**Affects:** `crates/j2534-0404-service` (`events.rs`: `handle_stop_comm`,
`stop_broadcast_periodic_on_stop_comm`, `mark_link_cops_cancelled_on_stop`'s doc;
`tests/grpc_mock/tp20.rs`), `docs/j2534-0404-architecture.md`, `docs/rpc-api-guide.md`,
`crates/j2534-0404-service/docs/implementation-notes.md`; amends ADR-536 Decision item 2 and
supersedes its item 4; `rpc_primitive.rs` (`reserve_tp20_broadcast_periodic`, the `CoptCancel`
arm), `rpc_misc.rs` (`restore_or_leak_track_broadcast_periodic`)

## Context

ADR-536 has a completed stop cancel the link's other primitives, but it left out the TP2.0
broadcast-periodic primitive (ADR-192): that primitive is a native periodic message, a mark cannot
stop it, and marking it would report Cancelled while it still transmits. ISO 22900-2:2022
8.4.17.2.1 item g has a successful stop end executing periodic primitives too, so ADR-536 left the
exception as an open item. The maintainer decided that the stop ends it the way `CoptCancel` does,
and that a failed native stop ends it all the same, with the message tracked as leaked for retry
and the failure reported.

## Decision

1. **The stop takes a committed periodic off its link** in the critical section where it clears
   `comm_started` and sweeps the other primitives (ADR-536 item 2), and reads the primitive's
   `cop_tag` there for either kind. The sweep still does not mark it.
2. **The native stop is fenced like a teardown's.** With `shared_channels` still held, the poll task
   takes its channel's `api` lock and decides there, as `DisconnectComLogicalLink` does (ADR-193
   Decision item 3):
   - a `None` sentinel (a start still in flight) is left on the link in the critical section and
     taken only now, under the lock, as `CoptCancel` takes one (ADR-193). The start then either
     has not revalidated and finds its reservation gone, so no native call is needed, or has
     committed its id under the same lock, which is stopped like any committed one. Taking the
     sentinel earlier would let a start already inside its bracket see the reservation gone and
     stop its own message as an orphan, whose failure only that start would see. If another
     terminator took the reservation in between, the stop leaves it to that terminator: it marks
     the primitive, if it is still live, so that terminator's failed native stop does not restore
     it (item 6), and does not end the primitive itself, since its end would drain that mark;
   - a channel the service has closed took the message with it (ADR-524);
   - otherwise `PassThruStopPeriodicMsg` runs for the committed id, and `ERR_INVALID_MSG_ID` counts
     as stopped.
3. **A failed native stop does not keep the primitive alive.** Unlike `CoptCancel`, which restores
   the entry and fails the call so the client can retry, the stop cannot fail and the link is ONLINE
   afterwards. So:
   - the id is leak-tracked on the physical channel (`SharedChannel::leaked_periodic_message_ids`,
     deduplicated), where it keeps blocking `LOCK_PHYSICAL_TX_QUEUE` and is retried as the other
     leaked ids are (ADR-192 Decision item 2);
   - a warning is logged;
   - an error event bound to the primitive (with its `cop_tag`) reports the failure:
     `PduErrEvtTxError` with the worker's name `TP20_BROADCAST_STOP_FAILED` and no code (ADR-351).
4. **The primitive ends Cancelled after the stop's own end**, unless another terminator took it
   first (item 2), which then ends it. After the stop's `PduCllstOnline` and
   `PduCopstFinished` and after the swept primitives' cancellations (ADR-536 item 2), it ends with
   one `PduCopstCancelled`, first-wins through `primitives`. On a failed stop the error event comes
   just before it, and only while the link is still the session the stop ran on and the primitive
   is still in `primitives` (the terminal block's re-check, ADR-086).
5. **A start marked before its reservation is not reserved.** A broadcast-periodic start's
   `primitives` entry exists before its reservation, so a stop that completes in between (or a
   `CoptCancel` that finds no reservation to take) marks it. ADR-536 item 4 dropped that mark when
   the reservation was published, which let the start transmit on the ONLINE link after the stop.
   Now `reserve_tp20_broadcast_periodic` writes nothing for a marked start, which returns its
   handle and ends Cancelled, as any primitive started before a stop completes ends. The start's
   RPC is not queued behind the stop, so while the stop is still sending its own end events (from
   the critical section that marks, until its last Cancelled) the reservation hands the start to
   it on `LogicalLinkState::stop_comm_deferred_cancels`, and the stop ends it after its
   `PduCopstFinished`, as item 4 orders the periodic it took. Otherwise (a `CoptCancel`'s mark, or a
   stop that has finished) the start's RPC ends it at once. A disconnect or hard error clears the
   list, since it ends every primitive of the link itself.
6. **A failed stop by another terminator does not restore a swept primitive.** When `CoptCancel`
   or a suspension took the entry, a stop completing before their native stop fails finds the slot
   empty and marks the primitive. `restore_or_leak_track_broadcast_periodic` then leak-tracks the id
   instead of restoring it, and ends the primitive Cancelled; `CoptCancel` reports success in that
   case.

## Consequences

- After a completed stop, no primitive of the link is left executing, the broadcast periodic
  included, and its native message is stopped unless the adapter refused.
- A refused stop leaves a message that may still transmit, but nothing reports it as live: the
  primitive is Cancelled, the error event says why, and the leak blocks a physical transmit-queue
  lock until a retried stop succeeds or `CLEAR_PERIODIC_MSGS` clears the channel.
- The stop's completion makes one more native call, under the channel's `api` lock, on a TP2.0
  link with a live broadcast periodic.

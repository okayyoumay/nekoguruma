# ADR-541: StartComPrimitive Queues a Start or a Stop Instead of Refusing It for the Link's State

**Date:** 2026-12-15
**Status:** Accepted
**Affects:** `crates/j2534-0404-service` (`service.rs`: `LogicalLinkState`, `CopEntry`;
`rpc_primitive.rs`: the `CoptStartcomm` and `CoptStopcomm` arms of `StartComPrimitive`, the stop
rollback and `CancelComPrimitive`; `events.rs`: `handle_start_comm`, `handle_stop_comm`, the
TP2.0 start arms; `events_j1939_claim.rs`; `rpc_link.rs`), `docs/rpc-api-guide.md`,
`docs/j2534-0404-architecture.md`, `crates/j2534-0404-service/docs/implementation-notes.md`;
supersedes ADR-539; supersedes the `stop_comm_pending` amendment of ADR-085

## Context

`StartComPrimitive` refused three requests synchronously because of the link's state:

- a `CoptStartcomm` on a link whose communication was already started, with
  `PDU_ERR_CLL_CONNECTED`;
- a second `CoptStartcomm` while another was still queued or executing, with
  `PDU_ERR_RESOURCE_BUSY` (ADR-539);
- a second `CoptStopcomm` while another was in progress, with `PDU_ERR_RESOURCE_BUSY` (the
  `stop_comm_pending` amendment of ADR-085).

ISO 22900-2 (2022 edition 8.4.17.2; 2009 edition 9.4.17.2) has `PDUStartComPrimitive` validate
its parameters, check that no other link holds the resource, and place the primitive in the
link's queue. Its table of return values (2022 Table 26; 2009 9.4.17.5) lists neither
`PDU_ERR_RESOURCE_BUSY` nor `PDU_ERR_CLL_CONNECTED`. The maintainer decided that the standard's
definition takes precedence over these guards.

The standard also gives a start on a started link a meaning. `CP_J1939AddressNegotiationRule`
(2022 edition, ComParam definitions) states per bit what the interface does each time it
receives a STARTCOMM: whether it asks for address claims and whether it claims its own address.
The notes on the J1939 NAME and address ComParams say that a change to them takes effect at the
next StartComm. A new start is therefore how a client re-claims, and the newer claim is meant
to replace the older one: that replacement is what ADR-539 had treated as a fault.

The standard defines the link's state changes in one list (2022 edition 8.4.9.2.1; 2009 edition
9.4.9.2.1): a successful STARTCOMM moves it from online to communication started, a successful
STOPCOMM moves it back, and a disconnect or a loss of communication to the module takes it
offline. Nothing else leaves the communication-started state.

## Decision

1. **The three requests are queued, not refused.** `StartComPrimitive` accepts a `CoptStartcomm`
   whatever the link's start state, and a `CoptStopcomm` while another stop is pending. The call
   result reflects only what the standard checks at call time. A `CoptStopcomm` on a link whose
   communication was never started is still refused with `PDU_ERR_CLL_NOT_STARTED`, which is in
   the table of return values. The other call-time refusals (offline link, resource locked,
   parameter validation) are unchanged.
2. **The state when a primitive executes decides what it does.** A start that executes on a link
   whose communication is not started behaves as before. A start that executes on a started link
   runs again, on every protocol, and the link stays started:
   - SAE J1939: the claim is made again by `CP_J1939AddressNegotiationRule`, and the newer claim
     replaces the older one. SendRecv primitives bound to the relinquished address are cancelled
     as ADR-180 Decision 11 already does, even when the new claim yields the same address.
   - CAN, ISO 15765 and J1850: the optional message is sent and its responses received.
   - K-Line: the initialization runs again.
   - TP2.0: the link's channel is closed (an active connection is torn down, a passive listener
     disarmed) and then requested or armed again. Closing quarantines the channel's receive
     identifier until its lost indication arrives; the restart waits for its own quarantine
     entry to be released, for at most the TP2.0 connection timeout, before it requests the new
     channel. If the wait runs out, the start ends with `PDU_ERR_EVT_INIT_ERROR` and Finished. A
     stop followed by a separate start keeps the earlier behaviour. A cancel seen during the wait
     ends the start Cancelled (ADR-528). Stop and restart share one teardown sequence.
   The tester-present arming is replaced by the new start's, as a first start sets it.
3. **A start that runs again reports no state change.** The link's state does not change, so no
   `PDU_CLLST_COMM_STARTED` status item is emitted again; the primitive reports Executing,
   Finished and its results or errors as any start does.
4. **A failed or cancelled start leaves a started link started.** Only a completed stop, a
   disconnect or a loss of communication leaves the communication-started state (8.4.9.2.1).
   The earlier tester-present arming continues, and the protocol is left as the attempt left it
   (no claimed address, no channel, an ECU not initialized) until the next start or stop.
5. **A stop queued behind a stop is cancelled when the first completes.** The completed stop
   cancels the link's other primitives (ADR-536), the second stop included. If the first stop is
   cancelled before it completes, the second runs as any stop does.
6. **Pending stops are tracked by handle.** `LogicalLinkState` keeps the set of admitted stops
   that have not ended (`pending_stop_cops`) instead of the `stop_comm_pending` flag; a stop is
   pending while the set is not empty. A stop is added when admitted and removed when it is
   rolled back, cancelled while held or queued, or drained from the transmit queue; the set is
   cleared when a stop completes and when the link goes offline. Removing by handle stays
   correct when two stops are pending and one of them ends early. The J1939 spontaneous reclaim
   reads it as it read the flag (ADR-536).
7. **`CopEntry::start_comm` is removed.** It served only ADR-539's refusal.

## Consequences

- A client that issues overlapping starts gets both run in order; the later claim, channel or
  initialization is the one in effect.
- A start or stop issued after a stop is queued, but before that stop completes, ends Cancelled.
  A client that restarts after a stop waits for the stop's Finished before it starts again.
- A failed restart leaves a started link the protocol cannot use, until the next start or stop.
  The client learns of it from the start's error event.
- A TP2.0 restart takes up to the TP2.0 connection timeout longer than a first start when the
  closed channel's lost indication is late.
- A SendRecv issued between a start and its re-run depends on the protocol. On SAE J1939 the
  re-claim cancels it (ADR-180 Decision 11), even when the address stays the same. On TP2.0 it is
  cancelled at transmit when the new channel's transmit identifier differs. Elsewhere it runs.
- A TP2.0 restart waits for the receive identifier of the channel it closed, not for the one it
  proposes next. If that channel's lost indication never arrives, the restart ends with
  `PDU_ERR_EVT_INIT_ERROR` even when the identifier it proposes is free.
- ADR-536 Decision item 5 (a start queued ahead of a pending stop) is reached again by ordinary
  overlapping starts, and its rule applies to them.

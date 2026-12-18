# ADR-546: A Cancel Seen in a Receive Phase Is Reported After the Primitive's Cleanup

**Date:** 2026-12-18
**Status:** Accepted
**Affects:** `crates/j2534-0404-service` (`events.rs`: `ReceivePhaseOutcome`, `wait_for_expected_response_inner`, `handle_send_recv`, `handle_start_comm`, `handle_stop_comm`), `j2534-0404-mock` (`__mock_hold_next_stop_repeat_message`, `docs/testing-guide.md`), `crates/j2534-0404-service/docs/implementation-notes.md`, `docs/j2534-0404-architecture.md`, `docs/rpc-api-guide.md`; extends ADR-528 and ADR-180 Decision 9 and Decision 10

## Context

ADR-528 has an executing primitive stop at its next wait on a cancel and end with one `PduCopstCancelled`. ADR-180 Decision 9 has a CoptStartcomm whose J1939 claim succeeded cancel that claim when the primitive ends without reaching `PDU_CLLST_COMM_STARTED`, and Decision 10 has that cancellation also stop the repeat slots started under the claimed address.

A CoptStartcomm with an optional message can be cancelled in two of that message's waits. In the bus gap before the write, the StartComm cancels the claim, stops the repeat slots, reverts a temporary ComParam binding, and then emits the CANCELLED. In the receive phase after the write, the receive wait (`wait_for_expected_response`) emitted the CANCELLED itself and returned `Terminal`, and the StartComm then did the same cleanup. A client could therefore see the CANCELLED while the claim was still registered and a repeat slot still sent frames under the claimed address. The grpc_mock test that pins Decision 10's third site saw exactly that once on a slow Windows runner; a 200 ms delay before the repeat-slot stop made it fail every time.

## Decision

1. A client cancel that the receive wait sees, on its per-pass mark check or as a re-request transmit that ends `Cancelled`, returns a new outcome, `ReceivePhaseOutcome::Cancelled`, and emits nothing. That transmit also ends `Cancelled` when it finds the link torn down; the teardown has then already emitted the CANCELLED. `Terminal` keeps its meaning for the causes whose events are already sent (a hard channel error, a stale link).
2. The caller emits the one CANCELLED with `emit_terminal_if_live` after its own cleanup, the first-wins removal from `primitives` the other terminal emitters use, so a teardown that already ended the primitive stays its only emitter.
   - The CoptStartcomm optional message cancels the claim and its repeat slots (ADR-180 Decision 9 and 10) and reverts a Temp binding first, the order its bus-gap wait already had.
   - A CoptSendrecv has no cleanup at that point and emits at once, as before.
   - The CoptStopcomm final message's receive phase is not cancellable (ADR-087), so `Cancelled` cannot reach it, and its arm says so.
3. The receive wait stays the place that notices the cancel (ADR-528's waits are unchanged); only the emission moves to the caller.

## Consequences

- A client that sees `PduCopstCancelled` for a CoptStartcomm sees the claim cancelled and its repeat slots stopped, whichever of the optional message's waits saw the cancel.
- A future caller of `wait_for_expected_response` with `cancellable: true` must handle `Cancelled` and emit the status itself; the match on the outcome is exhaustive, so the compiler names every such caller.
- The CANCELLED of a cancelled CoptStartcomm comes later by the time its cleanup takes (native claim cancels, repeat-slot stops, a SET_CONFIG for a Temp binding), which a client already waits for in the bus-gap case. During that cleanup the wait has taken the cancel mark and the primitive is still in `primitives`, so `GetStatus` on it answers `PduCopstExecuting` until the CANCELLED is sent, as in the bus-gap case.
- The grpc_mock test of ADR-180 Decision 10's third site holds the mock's repeat-slot stop for 300 ms (`__mock_hold_next_stop_repeat_message`), so it fails on every run if the CANCELLED comes before the stop.

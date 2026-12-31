# ADR-605: IO Controls and Routines a Job Started Are Given Back From a Journal of Them

**Date:** 2026-12-30
**Status:** Accepted
**Affects:** design 5.6, 8.2.2, 8.2.5; `crates/diag-ir` (`control`, `Service.settling_nrcs`, schema 26, the loader), `crates/diag-frontend` (`io_controls.csv`, `routines.csv`, `docs/csv-tables.md`), `crates/agent` (runner, journal, restart, `intake`), `crates/sim-ecu`, the job failure codes of the server API; decides ADR-574 item 2's enforcement, realizes ADR-558 item 5, revises ADR-576 items 2 and 5, amends ADR-335 items 4 and 5, extends ADR-244's record set and adds to ADR-296's checks

## Context

An IO control (InputOutputControlByIdentifier, ISO 14229-1 (2026) 12.2) leaves an output under the tester's control, and a started routine (RoutineControl, 13.2) may leave a part moving, until something returns or stops it. A procedure does that on the paths it was written for. A cancel, a failure, a lost answer, a lost link or a crash of the agent or a worker skips it, and the output stays as it is until the ECU ends it by its own session timeout. ADR-574 gave each control a time limit that nothing enforced, and ADR-576 ended an interrupted actuator test on site because the agent kept no record of what it had taken.

A request can also reach the ECU outside the declared services: `diag.request` lowers to an instruction that names only the SID, and `Op::SendReceive` checks only the SID. So the agent cannot know what a request takes from the service the author selected.

## Decision

1. **The loader makes the services identify a request** (`diag_ir::control`, added to ADR-296's checks). A service with SID 0x2F has exactly a data identifier and a control parameter as its constant request prefix. A service that takes control (a control parameter other than returnControlToECU) with `control_time_limit_millis` 0 is refused (the maintainer's decision). Every data identifier with a service that takes control has a returnControlToECU service. No two services of a variant with SID 0x2F or 0x31 have the same SID and constant prefix, so there is one returnControlToECU service for each.
2. **The runner keeps a registry**, keyed by target and data identifier for IO controls and by target and routine identifier for routines. A request, whether it comes from a declared service, `diag.request` (`Op::ServiceRequest`), `Op::SendReceive` or the RoutineControl instruction, is classified by its SID and the data identifier and control parameter, or the sub-function and routine identifier, that follow (`diag_ir::control::classify`). The suppressPosRspMsgIndicationBit of a routine's sub-function is not part of it.
   - A 0x2F request that takes control and matches no declared service is refused before it is sent, and the run stops (the maintainer's decision).
   - A routine is tracked only when the variant declares a stop service for the same routine identifier (the maintainer's decision), since nothing can end another. Its start is tracked whether or not the procedure used a declared start service.
3. **The journal records the registry.** A `ControlStarted` record is committed before a request that takes control or starts a routine is sent, and a `ControlSettled` record after its end. Both may follow a terminal record.
4. **An entry settles on** a positive answer to the procedure's own returnControlToECU or stopRoutine (for an IO control whose DID has a mask, a returnControlToECU settles only the bits its mask names, and the bits still taken stay in the entry, the maintainer's decision); a positive answer to a change to the default session or to an ECUReset that the agent saw on that target; a positive answer to the cleanup's request; or a negative answer whose NRC the definition lists for that item (item 7). A take or start that was answered negatively, or is known not to have been sent, leaves no entry.
5. **Cleanup** runs after the run's result and before the job's link closes, on every end. A completed job is included: the IO controls it still holds are returned, and it stays completed if every entry settles (the maintainer's decision).
   - Entries are cleaned up in the reverse of the order they were started (the maintainer's decision).
   - The request is sent in whatever session and security state the ECU is in: no session control and no unlock (the maintainer's decision). Only a request with no answer is repeated, up to `max_primitive_repeats`. A negative response is not repeated, and is recorded with its code.
   - On a lost path the link is reopened within the existing bounds, and the VIN is read again first.
   - A returnControlToECU refused with securityAccessDenied (0x33) after a relock is recorded as not returned, with no attempt to unlock, unless the definition lists 0x33 for that item, in which case the entry settles (the maintainer's decision that the definition decides).
   - The returnControlToECU mask is the union of the masks taken (the maintainer's decision).
6. **How a job ends.** Any entry left unsettled ends the job in `needsOnSiteRecovery`, with the on-site reason `ControlsNotReturned`, in place of the procedure's verdict or a cancel; the verdict stays in the journal (the maintainer's decision). When every entry settles:
   - a completed job stays completed;
   - a procedure's failure, a run's stop, an identity abort and an operator's cancel keep their end;
   - an actuator test interrupted in any other way (a lost path, a host error, a panic), and every restart cleanup pass of an actuator test, ends `failed` with the failure code `interruptedOutputsReturned` (the maintainer's decision, code name included);
   - a job that is not an actuator test and had open entries at a restart ends `needsOnSiteRecovery` after its cleanup (the maintainer's decision).
7. **The definition says which negative responses also settle an entry**, per item (the maintainer's decision). `io_controls.csv` has the column `released_nrcs`, for the returnControlToECU service, and `routines.csv` the column `stopped_nrcs`, for the stop service; the IR carries either as `Service.settling_nrcs`. An empty list means only a positive answer settles. There is no default, for routines either: requestSequenceError (0x24) settles a stop only where it is listed. busyRepeatRequest (0x21) and responsePending (0x78) say nothing has ended, and the converter and the loader refuse them (the maintainer's decision); 0x33 is allowed. The loader also refuses a list on any other service.
8. **After a restart**, an interrupted job whose journal holds open entries takes the vehicle lock, opens the link and passes the VIN check and the 8.9.1 guard; on a mismatch nothing is sent and the job ends on site (the maintainer's decision). The pass is counted against `max_procedure_resumes` under a stage of its own, any interrupted section is recorded, and each open entry's cleanup request is sent once; a refused stopRoutine is recorded. Nothing else of the job runs. A `Safe` request that was in flight inside an uninterruptible section is not sent again (the maintainer's decision): the section is recorded interrupted and only the cleanup runs.
9. **The runner enforces `control_time_limit_millis`**, timed by its own clock from a reading taken before the first request that takes the data identifier is sent. A later take does not extend it (the maintainer's decision). It is checked at instruction boundaries and at the polls of a wait. At expiry, also inside an uninterruptible section, the runner sends returnControlToECU and stops the run as failed (`procedureError`), and the cleanup runs.
10. **`sim-ecu` shows what is still held.** It gives tests access to the controlled data identifiers and the active routines, and a routine has a run time after which it ends by itself (the maintainer's decision).

Rejected:

- **A fixed set of negative responses that count as settled**, such as 0x24 for a stop. Which code an ECU answers when a control has already ended differs between ECUs, so it is part of the definition.
- **Entering a session or unlocking before the cleanup.** It would change the ECU's state on a path that runs after something went wrong.
- **Sending an undeclared take and tracking it.** It has no returnControlToECU service, time limit or settling list.

## Consequences

- Every take and every return costs one journal fsync or more.
- A job holds its link and its vehicle guards past the end of its run, until the cleanup ends.
- The workers, the worker protocol and the server's API do not change, apart from the new failure code.
- A definition is refused that the earlier loader accepted: two RoutineControl services with the same constants, from `services.csv` and `routines.csv` or two `services.csv` rows, among them. The IR schema version is 26.
- A routine with no stop service, and a request this classification does not name, are not tracked.

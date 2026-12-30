# ADR-557: A Job's Result Is a Record Kind, and Its Objects Go With It by Retention or VIN Deletion

**Date:** 2026-12-22
**Status:** Accepted (item 2 amended by ADR-583: the removal set includes the dataset of the job's result; amended again by ADR-588: retention removes that dataset by its own date, before the objects; the retention half of item 2 is built by ADR-590; its VIN-deletion half and item 3 by ADR-604)
**Affects:** design 4.3; `crates/server` (a retention pass and VIN-deletion handling for `job_objects` and `comm_log_requests`), `db/README.md`; details ADR-237, ADR-455 item 3 and ADR-508 item 6

## Context

ADR-508 item 6 makes a job's stored communication log its `commLog` object, kept beside its `result` with no retention period of its own: whatever removes the job's result removes the log and its request rows. Nothing removes a job's objects yet. Design 4.3 and ADR-237 make every retention period an operator setting per tenant and record kind, with no jurisdiction-specific defaults, but they do not name the record kind of a job's result. They also do not say what starts a removal. Without both, the removal cannot be built or tested.

## Decision

1. **A job's result is a record kind of design 4.3.** Its retention period is the operator's setting for that kind and tenant, in the same setting as the maintenance records' periods. The job's `result` object, its `commLog` object (ADR-508 item 6) and its `comm_log_requests` rows share that one period. No period of their own and no default are added.
2. **Two things start a removal, and both remove the same set.** A periodic retention pass removes the job's objects (the stored objects and their `job_objects` rows) and its request rows once the period has run out. A VIN-deletion request does the same at once for the jobs of that VIN. Each is the pass ADR-481 already gives the job's failure detail and stored events: the retention pass nulls `jobs.failure_detail` and deletes the events in the same step, and the VIN deletion does so before it redacts the VIN in the job's row and its audit rows (ADR-484). The job's audit rows are not removed by either; their own retention is a separate setting (design 4.3, 16.2).
3. **The route that accepts a VIN-deletion request is decided when the handling is built.** It is part of the Web API and is designed with it.

Rejected:

- **A period of the job's own, or a fixed default.** That would be a second place for the retention rule, against design 4.3's one setting per tenant and record kind.
- **Retention pass only.** A VIN-deletion request (design 16.2, personal data) would then wait for the period to run out.

## Consequences

- The removal waits for the retention setting per tenant and record kind, and is checked with it, not with the storage of the job's log.
- The agent is unaffected: it still deletes nothing locally before the server acknowledges an upload (ADR-455).

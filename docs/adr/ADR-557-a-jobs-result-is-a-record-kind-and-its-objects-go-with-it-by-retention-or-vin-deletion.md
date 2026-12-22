# ADR-557: A Job's Result Is a Record Kind, and Its Objects Go With It by Retention or VIN Deletion

**Date:** 2026-12-22
**Status:** Accepted
**Affects:** design 4.3; `crates/server` (a retention pass and VIN-deletion handling for `job_objects` and `comm_log_requests`), `db/README.md`; details ADR-237 and ADR-508 item 6

## Context

ADR-508 item 6 makes a job's stored communication log its `commLog` object, kept beside its `result` with no retention period of its own: whatever removes the job's result removes the log and its request rows. Nothing removes a job's objects yet. Design 4.3 and ADR-237 make every retention period an operator setting per tenant and record kind, with no jurisdiction-specific defaults, but they do not name the record kind of a job's result. They also do not say what starts a removal. Without both, the removal cannot be built or tested.

## Decision

1. **A job's result is a record kind of design 4.3.** Its retention period is the operator's setting for that kind and tenant, in the same setting as the maintenance records' periods. The job's `result` object, its `commLog` object (ADR-508 item 6) and its `comm_log_requests` rows share that one period. No period of their own and no default are added.
2. **Two things start a removal, and both remove the same set.** A periodic retention pass removes the job's objects (the stored objects and their `job_objects` rows) and its request rows once the period has run out. A VIN-deletion request does the same at once for the jobs of that VIN. The job's audit rows stay in both cases, with only their VIN redacted (ADR-484, design 4.3), as do the job's own row and its nulled failure detail (ADR-481).
3. **The route that accepts a VIN-deletion request is decided when the handling is built.** It is part of the Web API and is designed with it.

Rejected:

- **A period of the job's own, or a fixed default.** That would be a second place for the retention rule, against design 4.3's one setting per tenant and record kind.
- **Retention pass only.** A VIN-deletion request (design 16.2, personal data) would then wait for the period to run out.

## Consequences

- The removal waits for the retention setting per tenant and record kind, which the maintenance-record work of the next milestone builds. The milestone plan therefore checks the removal with that setting, not with the job and its log.
- The agent is unaffected: it still deletes nothing locally before the server acknowledges an upload (ADR-455).

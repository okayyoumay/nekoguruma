# ADR-567: A Job Is Read Back by the Operators Its Agent Lists, and a Replay Follows the Same Rule

**Date:** 2026-12-24
**Status:** Accepted (a replay of a job whose VIN was deleted is a 422, ADR-604)
**Affects:** design 6.8; `api/openapi.yaml` (`POST /v1/jobs`, `GET /v1/jobs/{jobId}`); `crates/server` (`jobs`, `approval_tokens`), `crates/server/docs/ngr-server.md`; revises ADR-477

## Context

A job could be created but not read. ADR-477 item 7 answered a creation without a `Location`
because no route read a job. Its Consequences also accepted that a replay of a creation could show
the job to an operator who could no longer create it.

With a read route, that second choice no longer holds up: an operator taken off the agent's
allow-list would be refused the job by the read and still get its current state and failure code
by sending the creation again. Who may read a job, and what a replay answers, is one decision.

## Decision

The maintainer decided these on 2026-12-24.

1. **The route.** `GET /v1/jobs/{jobId}` reads a job back, behind the operator session (ADR-469).
2. **Who reads it.** An operator of the job's tenant whom the job's agent lists among its allowed
   operators, whatever the operator's roles and whether or not the operator created the job. The
   jobs of a revoked agent stay readable.
3. **Every other case is one 404:** an ID no job has, a malformed ID (one that is not UTF-8
   included), another tenant's job and a caller who is not on the list.
4. **The answer** is the `Job` document of the creation, without the failure detail, which is
   vehicle data (ADR-481).
5. **`Location`.** A creation and its replay answer `Location` with the read's path.
6. **A replay follows the read rule.** A replay answers the job only to a creator who may read it
   under item 2; otherwise it is the 403 of a creation by an operator who is not on the
   allow-list. A key used by another operator or for another request stays ADR-477's 422.

Alternatives rejected:

- **Asking for a role.** Listing agents asks for none, and an operator who sees an agent's jobs
  can do nothing to them with the read alone.
- **The creator only.** Other operators of the same agent could not follow its jobs.
- **403 for an existing job the caller may not read.** It would tell the caller that the job
  exists.
- **Keeping the replay as an exception.** It would be a second way to read a job, open to someone
  the read refuses.

## Consequences

- A creator taken off the allow-list can no longer learn a job's state, by either route. A client
  that lost the first answer of its creation gets 403 on retry, and no job ID.
- A replay still needs no role and no active instruction key, and the agent may be revoked.
- Item 5 of ADR-477 (a replay needs no permission), its item 7 (no `Location`) and the
  consequence about a replay are revised by this ADR. The order of item 5, the key judged before
  the creation's permission, stands.

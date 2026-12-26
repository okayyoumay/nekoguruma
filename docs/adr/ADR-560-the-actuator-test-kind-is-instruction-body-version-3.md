# ADR-560: The Actuator-Test Kind Is Instruction Body Version 3, and the Server Checks the Named Documents' Marks Against It

**Date:** 2026-12-22
**Status:** Accepted (Decision items 1 and 4 amended by ADR-564; the Consequence that the server alone refuses a disagreement of kind and mark replaced by ADR-576)
**Affects:** design 5.1, 5.3, 5.6, 8.8, 11.1; `db/README.md`, `crates/diag-ir` (`Program::from_procedure`), `crates/shared-proto` (`JobKind`, `JobInstruction` layout version 3), `crates/server` (`jobs`, `documents`, migration 0021), `crates/agent` (`intake`), `api/`; details ADR-558, replaces the body version of ADR-534 (ADR-461)

## Context

ADR-558 makes an actuator test a job kind of its own. The signed instruction carries the kind as
the position of an enum variant, and ADR-461 treats a new thing the agent acts on as a new body
version. ADR-558 also has the server create an `actuatorTest` job for a marked program, without
saying who names the kind, when the server learns a document's mark, or what an agent does with
such a job while it cannot hold one for on-site approval (ADR-559).

## Decision

1. **Body version 3** is body version 2 with the kind `actuatorTest` added at the end of the
   kinds. No field changes and the earlier kinds keep their positions. The agent reads only
   version 3 and answers a version 2 payload with `commandRejected` and the reason
   `unsupportedVersion`.
2. **The caller names the kind, and the server checks it.** For `actuatorTest`, every IR document
   the request names is marked; for another kind, none is. Otherwise `POST /v1/jobs` answers 422
   with the code `ACTUATOR_TEST_MISMATCH`. Every document has to agree because the agent runs the
   document of the variant it identifies: with one that disagreed, what the job does would depend
   on the vehicle.
3. **The mark is recorded when a document is stored**, in `ir_documents.actuator_test`. A document
   with no program, or with procedure bytes that do not decode as exactly one (the agent's own
   decoding, so bytes after the program count), is recorded as unmarked and stored, since the store accepts the procedure as opaque bytes.
4. **The agent refuses every `actuatorTest` job** with `instructionRejected` before it fetches
   anything, since it cannot hold a job for on-site approval.
5. **The vehicle lock's allowance** for the kind is 1800 seconds after the start deadline.

Rejected: adding the kind within version 2. Existing instructions would stay readable, but an agent
that does not know the kind would answer `malformed`, which does not say that it is out of date.

## Consequences

- An agent built before this change refuses every instruction a server built after it signs, and
  the reverse; server and agent are updated together.
- The server decodes the instructions it stored when an agent begins an upload, downloads an
  object or an operator requests a communication log. A `jobs` row signed with version 2 no longer
  decodes, so those routes answer 500 for such a job; a request for the communication logs of
  several jobs fails as a whole when any one of them is such a row. No migration rewrites the
  rows: their signatures cover the old bytes.
- A job an agent holds across this change keeps its version 2 instruction in the agent's ledger.
  Its resume refuses the recorded instruction and ends with the code `instructionNoLongerVerifies`,
  by the journal's standing (ADR-513).
- A document stored before migration 0021 is unmarked, and storing it again changes nothing, so a
  marked document stored earlier cannot be named by an `actuatorTest` job and is not refused to
  another kind, such as `writeSettings`. The server alone refuses such a mismatch, so nothing
  stops that job.

# ADR-595: The Job Form Also Creates Actuator-Test Jobs for an Operator With the Role

**Date:** 2026-12-28
**Status:** Accepted
**Affects:** design 9.6, 13.4; revises ADR-573 Decision item 1 and ADR-582 Decision item 7; extends ADR-572 items 1 and 4 and ADR-575 item 3; `web/` (`src/job-form.ts`, `src/session.ts`, `src/api.ts`, `e2e/`), `crates/ngr-server-harness` (`ngr-e2e-server`)

## Context

ADR-573 item 1 limited the reference UI's job form to acquisitions: it left out the documents marked as actuator tests (ADR-558) and offered no other kind. The server already creates `actuatorTest` jobs from such a document, for an operator who holds the role `actuatorTester` with no scope (design 5.1, 6.8), and always holds them for on-site approval. The milestone asks the browser to create one (M4 exit criterion 3).

## Decision

1. **Two kinds.** The form offers a choice between an acquisition and an actuator test. The choice is shown only when the session's roles, as `/v1/me` reports them, include `actuatorTester`; every other operator sees the form as before and creates acquisitions.
2. **Documents by kind.** For an acquisition the form lists the stored documents that are not marked as actuator tests, as before; for an actuator test, only those that are. The request otherwise has the same fields as an acquisition (agent, VCI, document, optional VIN, no start deadline), and the server's own checks decide.
3. **The server judges.** The form's choice is a convenience, not a check: the server refuses a request whose role or document does not fit, and the form shows the refusal as it shows any other.
4. **The browser tests.** The test server seeds a second operator, `e2e-worker`, with `worker` only, so a test can show that the choice is not offered without the role (ADR-572 items 1 and 4). Its bounded waits before the ready line now sum to 665 seconds, with three administration commands among them, and the Playwright start bound is 720 seconds (ADR-575 item 3). An actuator-test job is created through the form, not through the API (ADR-582 item 7).

The rest of ADR-573 stands.

## Consequences

- `/v1/me` reports role names without their scope, so an operator whose `actuatorTester` grant is scoped sees the choice and gets the server's refusal when sending. An operator with `actuatorTester` but without `worker` sees the choice too and is refused by the server: the document list answers 403, and job creation judges `worker` first.
- The form reaches what the API already allowed: the operators who may create an actuator-test job are unchanged.
- The test server takes longer to start, by one administration command.

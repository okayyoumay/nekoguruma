# ADR-558: An Actuator Test Is a Job Kind of Its Own, With On-Site Approval and a Role of Its Own

**Date:** 2026-12-22
**Status:** Accepted (its on-site approval reaches the agent over loopback, ADR-559; detailed by ADR-560 and ADR-576; item 2's declaration may not go with a flash plan, ADR-565; item 5's return of the IO controls realized by ADR-605)
**Affects:** design 5.1, 5.7, 6.3, 6.8, `docs/glossary.md`; `db/migrations` (the `jobs.kind` and `operator_roles.role` checks, a `confirmation_defaults` row), `db/README.md`, `crates/server` (job creation), `crates/agent` (the check before a run), `crates/diag-frontend` and `crates/diag-ir` (the procedure's declaration and its mark in the IR), `api/openapi.yaml`; amends ADR-488's role list and confirmation defaults

## Context

An actuator test makes an ECU drive an output: an IO control item (InputOutputControlByIdentifier) or a routine that moves a part, such as a pump, a valve or the steering. Design 5.1 and 6.3 had no job kind for it, so it ran as procedure execution, whose default level lets the job start once a grace period has run out. An output could then move while nobody at the vehicle had confirmed it. The tables also named no role and no offline rule for such a job.

## Decision

1. **An actuator test is a job kind of its own** (`actuatorTest`) in design 5.1 and 6.3. Its default confirmation level is on-site approval: the job starts only after a person at the vehicle approves it, as for an ECU firmware write. The default is a `confirmation_defaults` row (ADR-488), and a policy can only make it stricter (design 6.3).
2. **The procedure's author declares that a procedure is an actuator test.** The conversion carries the declaration into the program's IR as a mark. The server creates a job of the kind `actuatorTest` for a marked program, and the agent checks before it runs a program that the job's kind and the program's mark agree. A procedure without the declaration is procedure execution, also when it sends an IO control request: the conversion does not judge from the services a procedure sends. The maintainer chose this knowing that a procedure whose declaration is missing runs at procedure execution's level.
3. **A new role, Actuator Tester (`actuatorTester`), allows actuator tests.** It is held in addition to Operator, which the job also needs, and an administrator grants it per organization, scoped like the other roles (design 6.8).
4. **No offline start.** An actuator test is not started while the server is unreachable: it is not offered in an offline job package and not run from the offline kit (design 5.7, 5.7.2, ADR-523).
5. **No automatic re-execution.** An interrupted actuator test is not run again by itself; the agent returns the IO controls the job started to the ECU (M4's IO-control return work).

Rejected:

- **Judging from the services a procedure sends** (any IO control request makes it an actuator test). It would catch a missing declaration, but the maintainer chose the author's declaration as the one rule.
- **Refusing an undeclared procedure that sends an IO control request.** The maintainer chose not to refuse it.
- **Reusing Operator alone, or Reprogrammer.** The maintainer chose a role of its own, held in addition to Operator.

## Consequences

- A procedure that moves outputs needs its declaration; review of the vehicle knowledge checks it, since nothing else does.
- The `jobs.kind` check, the `operator_roles.role` check and `confirmation_defaults` each gain a value in a new migration, and `db/README.md` lists them.
- The IR gains a mark on a program, so the golden files change when it is added (design 12.1).

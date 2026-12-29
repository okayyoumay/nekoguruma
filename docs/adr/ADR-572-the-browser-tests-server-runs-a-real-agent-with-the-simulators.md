# ADR-572: The Browser Tests' Server Runs a Real Agent With the Simulators

**Date:** 2026-12-25
**Status:** Accepted (Decision items 3 and 4 extended by ADR-575: a second stored document, and the bounded waits before the ready line; Decision items 1 and 4 extended by ADR-582: the operator's role `actuatorTester`, and the waits for a third document; Decision items 1 and 4 extended by ADR-595: a second operator, and the wait for adding it)
**Affects:** `crates/ngr-server-harness` (`ngr-e2e-server`, `agent`, `sim_worker`), `crates/server/tests/postgres/`, `web/` (`playwright.config.ts`, `e2e/`), `.github/workflows/ci.yml` (`web-e2e`), design 13.4; extends ADR-566 item 7 and ADR-514

## Context

ADR-566 item 7 has the browser tests run against a real server with one operator. Their agents were
rows written into the database with no process behind them, so always offline. A browser test of a
job (create it, follow it, show its result) needs an agent that takes the job and runs it. The
server's end-to-end tests already run such an agent with the simulators (design 13.4), with helpers
in the server's test binary that `ngr-e2e-server` cannot use.

## Decision

1. **The harness starts a real agent.** `ngr-e2e-server` registers a debug `ngr-agent` for its
   operator with a registration code from `ngr-server registration-code`, and runs `connect` with
   the `j2534-0404-service` worker beside it and `sim-vci` as the VCI `sim-vci`, with a simulated
   ECU behind it. The offline rows stay, for the agent list's other cases. The operator has the
   role `worker`, so it can create jobs and list documents.
2. **The caller names the binaries and the ECU** (`--agent-bin`, `--worker-bin`, `--sim-vci`,
   `--ecu-config`), as it names the server's. The harness builds nothing. The agent must be a
   debug build, since a release agent reads none of the variables that select the plain-file key
   store, the installation file, the state directory and the simulator's definition.
3. **The steps are shared with the server's tests** (ADR-397). The agent's environment, the
   registration arguments, the layout of agent, worker and simulator, and the start in a process
   group are the harness's `agent` module, which the server's tests use too. The document is the
   worker tests' acquisition job (`sim_worker`, the VIN and one unknown identifier), included by
   the harness. The simulator's registration definition is written by `j2534-0404-mock`, which
   the harness's binary alone references, so the harness library's other users link no mock.
4. **Ready means the server would deliver a job.** The ready line is printed once the document is
   stored and `GET /api/v1/agents` lists the real agent online with `sim-vci` loadable in its
   capabilities report (ADR-521). The harness waits 45 seconds for that. The bounded waits before
   the ready line add up to 485 seconds: 60 for the database's start, 120 for the server, 60 for
   each of its two administration commands, 10 for the login, 60 for storing the document, 30 for
   each of the agent's two commands, and the 45 with the 10 of the last request. The Playwright
   configuration waits 540.
5. **Teardown.** The harness fails when the agent ends by itself, as it does for the server. On a
   stop, and on every failure that unwinds, it sends the agent SIGTERM, kills it if it has not
   ended after 90 seconds (its own longest stop is 77), and kills what is left of its process
   group, before it stops the server, for which it waits 30 seconds; Playwright gives the harness
   150 seconds. The group is signalled once, before the agent is reaped, so that its ID cannot
   have passed to another process. The group is its own, so a signal to the harness's group, as
   Playwright sends, does not reach the agent; it reaches the server at the same moment, so the
   agent may find its server already going. On Linux the kernel kills the agent when the harness
   is killed outright, and its workers end with it; the server, RustFS and PostgreSQL are then
   left running.

## Consequences

- A browser test can run a job from end to end. One agent with one VCI serves the whole run, so
  Playwright runs the tests with one worker (`workers: 1`).
- `web-e2e` also builds `ngr-agent`, `j2534-0404-service` and `sim-vci`, which lengthens the job.
- The harness library depends on `worker-host`, `diag-ir` and `postcard` and includes test files
  of the `agent` and `j2534-0404-service` packages.
- On Windows the agent is ended by a kill and has no job object; the browser tests run on Linux.

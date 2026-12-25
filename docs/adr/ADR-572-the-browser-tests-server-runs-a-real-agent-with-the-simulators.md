# ADR-572: The Browser Tests' Server Runs a Real Agent With the Simulators

**Date:** 2026-12-25
**Status:** Accepted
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
   capabilities report (ADR-521). The harness waits 45 seconds for that, after at most 120 for the
   server; the Playwright configuration waits 180.
5. **Teardown.** The harness fails when the agent ends by itself, as it does for the server. On a
   stop, and on every failure that unwinds, it sends the agent SIGTERM, kills it if it has not
   ended after 10 seconds, and kills what is left of its process group, before it stops the
   server. The group is its own, so a signal to the harness's group does not reach the agent
   ahead of this. On Linux the kernel kills the agent when the harness is killed outright, and its
   workers end with it; the server and PostgreSQL are then left running, as before.

## Consequences

- A browser test can run a job from end to end. One agent serves the whole run, so tests that
  create jobs for it run one at a time.
- `web-e2e` also builds `ngr-agent`, `j2534-0404-service` and `sim-vci`, which lengthens the job.
- The harness library depends on `worker-host`, `diag-ir` and `postcard` and includes test files
  of the `agent` and `j2534-0404-service` packages.
- On Windows the agent is ended by a kill and has no job object; the browser tests run on Linux.

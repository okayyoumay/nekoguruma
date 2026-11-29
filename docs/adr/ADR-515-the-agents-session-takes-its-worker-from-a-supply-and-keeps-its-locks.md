# ADR-515: The Agent's Session Takes Its Worker from a Supply and Keeps Its Locks

**Date:** 2026-11-29
**Status:** Accepted
**Affects:** `crates/agent` (`vci_shell`, `intake`, `connect`, the `harness-worker` feature), `crates/ngr-hw-checks` (`Cargo.toml`), `crates/j2534-0404-service/tests/agent_run_with_end_to_end.rs`, design 13.5 "Guarded VCI access", `crates/agent/docs/ngr-agent.md`, `crates/ngr-hw-checks/docs/hardware-profile.md`; refines ADR-514 item 4; ADR-247, ADR-258, ADR-334, ADR-394, ADR-397

## Context

ADR-514 item 4 decided that the agent's control-channel session takes its worker client from a
source a harness can replace, behind a cargo feature only `ngr-hw-checks` turns on. Implementing
it left three choices open, which the maintainer settled:

- The worker client trait (`agent::client::WorkerApi`, ADR-334) has `async` methods, so it cannot
  be a trait object. The harness's client type has to reach the intake either as a type parameter
  or through a boxed adapter of every method.
- The shell a job runs in (`vci_shell::run_on_vci`, ADR-397) takes the VCI's lock (and the
  reprogramming slot for a job that writes) before it launches the worker. The question was
  whether a harness's worker skips those locks.
- The shell stops the worker it launched once the job ends, and keeps the locks when the stop
  fails with the job's link unconfirmed (ADR-258). A harness's worker is not the shell's to stop.

## Decision

1. **A worker supply, by type parameter.** `vci_shell::WorkerSupply` gives a job's worker once its
   locks are held: its source (`WorkerSource`), the VCI's facts, and whether the shell owns its
   process (`vci_shell::Supplied`). The agent's own supply, `LaunchedWorkers`, wraps the launch
   the shell made before (`launch_worker` and `RelaunchingWorker`, ADR-394). `intake::Parts`, the
   intake's task and the session are generic over the supply, with `LaunchedWorkers` as the
   default, so the agent's build is the same code as before, monomorphized.
2. **The shell keeps the locks.** Only the launch moves into the supply. The per-VCI lock, and the
   reprogramming slot of a job that writes, are taken as before, in the lock directory the VCI's
   route names; a harness gives a lookup (`VciLookup`) whose route names its own.
3. **A worker the shell does not own.** A supply that keeps its worker builds it with
   `Supplied::not_owned`. The shell stops nothing when the job ends, and reports
   `WorkerEnd::NotOwned`. A job that confirmed its link closed releases the locks; one that did
   not leaves them held until this process exits, as for a worker that may still hold the VCI
   (ADR-258). The supply ends its worker itself.
4. **What the feature gates.** `connect::run_with`, which runs the session with a given supply and
   lookup, and `Supplied::not_owned`, the only way to build a `Supplied` outside the agent, exist
   only with the `harness-worker` feature. `connect::run` runs the session with
   `LaunchedWorkers` and the agent's own lookup, at the same point of the start-up as before.
   The trait itself is public, since `intake::Parts` names it; without the feature nothing
   outside the agent can make what it returns.

## Consequences

- An agent built without `ngr-hw-checks` in the same build has no way to be handed a worker
  (ADR-247); a workspace build turns the feature on for every crate it builds, as ADR-514 says.
- A hardware check runs a job the server created through the same intake, shell and runner a
  production job takes; only the launch differs.
- A request the guard refuses is a failed worker call, which the agent cannot tell from a request
  the worker may have sent. In a write job it is therefore an unconfirmed request, and the job
  ends needing on-site recovery even though the guard's trace shows nothing was sent.

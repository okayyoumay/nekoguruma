# ADR-514: The Server Harness Runs the Binary, and the Agent Takes a Worker Client from a Harness

**Date:** 2026-11-29
**Status:** Accepted (item 4 refined by ADR-515: a worker supply by type parameter, the locks kept, a worker the shell does not own; item 2's copy of the pinned origin, its test and the matching Consequences bullet replaced by the shared `ngr-local-guard` crate, which the server also uses, 2026-12-23)
**Affects:** `crates/ngr-server-harness` (new), `crates/server/tests/postgres/`, `crates/agent` (`intake::Parts`, `connect`), `crates/ngr-hw-checks`, design 13.5 "Device requirements", `crates/ngr-hw-checks/docs/hardware-profile.md`; ADR-247, ADR-275, ADR-334, ADR-397, ADR-458, ADR-491

## Context

Design 13.5 has hardware checks that create a job through the Web API of a local-profile server
and run it on the profile's VCI (T1 against the stand-in ECU, T2 against a bench ECU). Two parts
of that path existed only where a hardware check could not reach them:

- The helpers that start a server for a test lived in the server's own test binary
  (`crates/server/tests/postgres/`): the throwaway PostgreSQL (ADR-458), the start of the
  `ngr-server` binary with a retry on a lost port, and the requests of the Web API (the login,
  the document store and the job creation). Another crate cannot use a test binary's modules.
- The agent's control-channel session launched its workers itself. ADR-334 made the job runner
  generic over a worker client, so a harness can hand the runner its guarded client
  (`ngr_hw_checks::guard::GuardedClient`), but a job that arrives over the control channel goes
  through `connect::run` and the intake, which take no client from outside.

ADR-397 asks that such a gap be closed by sharing the existing code rather than copying it. The
open choices were where the shared code lives, whether it links the `server` crate or runs its
binary, and how the agent's session takes a client while a release agent stays as it is
(ADR-247).

## Decision

1. **A library crate `ngr-server-harness`** (`publish = false`) holds the shared helpers, and
   both the server's tests and `ngr-hw-checks` use it:
   - `postgres`: the throwaway PostgreSQL cluster (`TestPostgres`) with its lookup of the
     server binaries (ADR-458), unchanged;
   - `ports`: the free port, the bound on attempts, and how a server's log shows a lost port;
   - `process`: the bounded waits for a child and a guard that kills it when dropped;
   - `server`: `ServerBinary`, the configuration file, the start with its retry on a lost port,
     the health answer, the lookup of the pinned RustFS (`NGR_TEST_RUSTFS_BIN`), and the
     binary's administration commands: a local user added with `ngr-server user add` and an
     agent registration code issued with `ngr-server registration-code`;
   - `http`: a hand-written HTTP/1.1 client for the Web API: the answer, the login, the document
     store and the job creation.

   Everything in it panics on failure, naming what failed, as a test helper does, and a missing
   PostgreSQL or RustFS fails the caller rather than skipping it (ADR-458).

2. **It runs the `ngr-server` binary as a child process and links no part of the `server`
   crate.** A check then runs the server the way a deployment does, through its configuration
   file and its own start-up, with the object server it starts as its child (ADR-491). The caller
   names both binaries (`ServerBinary::new`): the server's tests pass the ones Cargo built for
   them (`ngr-server` and the fake object server), and a hardware check passes the server it was
   given and the pinned RustFS. The client writes the origin the local profile pins itself, and
   a test of the server's checks that it equals `server::local_guard::pinned_origin`.
   `TestPostgres::pool` builds its sqlx pool directly, lazily and with a five-second wait for a
   connection, as the server's tests built it through `server::db::pool_lazy`.

3. **Helpers that need the `server` crate stay in the server's tests.** These are the server run
   inside the test process (`serving::Running`), the users and sessions written through the
   crate's own functions, and the object server's start and its lost-port reading over
   `server::object_server`. The tests keep calling them as before, and they now take the shared
   parts from the harness rather than from their own copies.

4. **The agent's session takes its worker client from a source.** `intake::Parts` gains a
   worker-client source beside `vcis`. The production source wraps today's launch of a worker;
   a harness's source returns its guarded client. The body of `connect::run` moves into
   `connect::run_with`, which takes the parts, and `connect::run` calls it with the production
   source. The source and `run_with` exist only behind a cargo feature of the `agent` crate that
   is off by default and that only `ngr-hw-checks` turns on, so the production agent, debug or
   release, is built without a way to hand it a client (ADR-247).

## Consequences

- The server's tests and the hardware checks start the server through one copy of the code, so a
  change to how the server starts or answers shows in both.
- A hardware check that creates a job through the Web API needs what the server's tests need on
  the check host: the PostgreSQL server binaries and the RustFS binary (design 13.5 "Device
  requirements").
- Running the binary rather than linking the crate means a check cannot reach into the server's
  process; what it needs it gets through the Web API or through the binary's own commands
  (`ngr-server user`, `ngr-server registration-code`), and what the Web API does not serve yet
  (a job's state, a registered agent's ID) from the throwaway database the harness started.
- The harness restates a few things the server or its fake object server does: the pinned
  origin (item 2's test compares it), and the log lines and the exit status 98 by which a lost
  port is told from another end, which the server's start tests exercise whenever a port is
  lost.
- The feature of item 4 widens only builds of `ngr-hw-checks`. Cargo unifies features within one
  build, so a command that builds `ngr-hw-checks` and `agent` together (`--workspace` among
  them) builds the agent with the feature on. A build of the agent alone (`-p agent`, the
  release build and `agent-release` in CI) leaves it off.

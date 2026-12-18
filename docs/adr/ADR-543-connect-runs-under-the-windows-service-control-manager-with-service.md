# ADR-543: `connect` Runs Under the Windows Service Control Manager With `--service`

**Date:** 2026-12-17
**Status:** Accepted (Decision items 1 and 2 extended to `identity` and `register` by ADR-544)
**Affects:** design 5.5, 6.5, `crates/agent` (`main.rs`, `service.rs`, `connect.rs`), `crates/agent/docs/ngr-agent.md`, `crates/agent/tests/windows_service_connect.rs`, `.github/workflows/ci.yml` (the Windows service test step)

## Context

A device-mode agent on Windows runs as a service (design 6.5). A program that a service is
started with must connect to the service control manager, report that it runs and answer its
controls; one that does not is ended by the manager after its start timeout (error 1053), so
`ngr-agent connect`, which stopped only on a console signal, could not be started as a service
at all, and a stop from the manager could not send Close 1001 or release the locks in order.

On Linux the systemd unit restarts the agent after exit 3 and after a crash, and not after
exits 1, 2 and 4, which a restart cannot repair (`RestartPreventExitStatus=1 2 4`). The Windows
recovery actions restart a service only when it ends in failure: when the process ends without
reporting a stop, or, with the "failure actions on non-crash failures" flag set, when its last
status carries a non-zero exit code. Windows has no list of exit codes that prevent a restart.

The maintainer decided the shape (2026-12-17): an explicit `--service` option, the
`windows-service` crate, the service stop and the pre-shutdown notification running the
signal's stop, exit 3 reported as a failure and exits 1, 2 and 4 as a clean stop with their
status in the event log, and a gated test on the Windows runner.

## Decision

1. `connect --service` runs the agent under the service control manager. The option is accepted
   only on Windows and only with `--mode device`; anywhere else, with `--mode user`, it is a usage
   error (exit 2). Without it `connect` is the console command it was, so a service is never
   detected from the environment.
2. On Windows, `main` looks at the raw arguments first: when the first is `connect` and a later
   one is `--service`, it hands the thread to the service dispatcher before the command line is
   parsed, the log is opened or the installation file is read, so that nothing that can fail runs
   before the manager has a status for the service. When the dispatcher cannot connect (the
   process was not started by the manager), the command line is parsed after all: an invalid one
   is exit 2, a valid one exit 1 with a message that the command must be started by the service
   manager. There is no fallback to the console behaviour.
3. Inside the service, the agent registers its control handler, then reports Running and accepts
   Stop and Preshutdown (design 5.5) and nothing else, then runs the same body as the console
   command with the service's stop in place of the signal handlers, then reports Stopped, last.
   There is no start-pending report: the key store's retry at start has no bound and must stay
   stoppable, which only a running service is.
4. A Stop or a Preshutdown control received while the service is running reports StopPending,
   with checkpoint 1 and a wait hint of 120 seconds, before the handler returns, and then starts
   the stop: the session sends Close 1001 and releases its locks, then the intake and the
   uploader are awaited, as after a console signal. The stop is bounded at 77 seconds
   (15 for the Close: its write and the wait for the server's Close, 30 each for the intake and the uploader, 2 for the runtime's shutdown), and
   a compile-time assertion keeps the hint above that sum. Only the first such control acts; a
   later one, or one after the body ended by itself, changes nothing but is answered. The stop is
   level-triggered: a stop received before `run` looks at it is seen at its first check.
5. One function writes the service status, under a mutex that orders the phases Running,
   Stopping and Stopped, which move only forward. The handler is a function that keeps no state of
   its own and reaches the status handle, the phase and the stop through one static: the crate
   frees a handler's captured state after the first stop control and calls it again for later
   ones.
6. The final status carries a service-specific exit code of 3 when the body returned exit 3 and
   no stop was requested; every other end, including exit 3 after a requested stop, is a clean
   stop (Win32 exit code 0). The Windows installation sets the recovery actions with the
   non-crash flag, so the manager restarts the agent after exit 3 and after a crash, and not
   after a clean stop: the restart policy of the Linux unit.
7. A non-zero exit status is written to the Application event log under the service's name (the
   source is the name the manager passed in, not a constant, and is not registered), with the
   exit status as the event ID, as an error for 1, 2 and 4 and a warning for 3. The text is fixed
   wording and the number, never the error's own text, since the event log can be forwarded off
   the device. The reason itself goes to the agent's operational log at `error`, since a service
   has no console to print it on.
8. A panic is not caught: it ends the process, which the manager treats as a crash and restarts.
9. A test gated by `NGR_TEST_WINDOWS_SERVICE_ACCOUNT`, run on the `core-windows` runner with the
   service-account test, creates a service whose binary is the debug agent and checks four
   outcomes: an invalid command line stops cleanly with event 2, an unregistered agent stops
   cleanly with event 1, a held connection lock stops with service-specific code 3, and a running
   session stops cleanly within 30 seconds of a service stop with its connection lock released.
   Close 1001 needs a server, which that test does not start; the stop it triggers is the one the
   console signal triggers, which the control tests check with a server.

## Consequences

- The Windows installation must register the service with `connect --mode device --service` in
  its binary path, set the recovery actions with the non-crash flag, and set a pre-shutdown
  timeout above the 120-second hint, or Windows cuts the stop short at shutdown.
- A stop that takes longer than the hint, which the bounds above prevent, has no watchdog of its
  own: the manager decides what happens to a service that stays stop-pending.
- A panic leaves no entry in the operational log or the event log; the manager's own record of
  the crash and the restart are what remains.
- Exits 1, 2 and 4 restart nothing on Windows and leave a record an administrator can find; the
  agent's exit statuses keep their meaning in both modes.

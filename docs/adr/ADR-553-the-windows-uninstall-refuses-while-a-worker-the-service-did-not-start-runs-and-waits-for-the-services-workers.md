# ADR-553: The Windows Uninstall Refuses While a Worker the Service Did Not Start Runs, and Waits for the Service's Workers

**Date:** 2026-12-20
**Status:** Accepted
**Affects:** design 6.7, `packaging/windows/ngr-agent.ps1` (`Get-ServiceProcessId`, `Get-RunningWorkers`, `Uninstall-Agent`), `crates/agent/docs/ngr-agent.md` ("Installation (Windows)"), `crates/agent/tests/windows_installer.rs`; extends ADR-549 Decision item 6 and refines ADR-552 Decision item 2

## Context

Since ADR-552 the Windows installation holds the worker builds in
`%ProgramFiles%\nekoguruma\workers\<ABI>\`. `-Uninstall` refused only while an agent ran from the
installed binary (ADR-549 Decision item 6), then removed the whole program directory. A running
worker keeps its executable in use, so the removal failed part-way when one still ran: a user's
agent's worker, a worker that outlived its agent (one stuck in a vendor library is the usual
case), or one of the service's own workers that had not ended yet when the service stopped. The
failure came after the login entry and the service were gone and some files deleted, with an
error that named no process.

The service's workers are the agent's children and end with it, each within its stop bound
(design 7.4), so they are not a reason to refuse; the others are.

## Decision

1. **Refuse before anything changes.** After ADR-549's check for running agents, `-Uninstall`
   lists the processes whose image is one of the worker builds' file names and whose path lies
   in the installed `workers` directory (a path that cannot be read counts, as for an agent). It
   leaves out the workers of the running service: those whose parent is the service's process
   and that started after that process did, so that a worker left by an earlier process whose ID
   the service's now reuses still counts. If any remain it refuses, removing nothing and naming
   each process and its session. The script does not end a worker itself: a worker that outlived
   its agent may hold a VCI, and whoever runs it decides.
2. **Wait for the service's workers.** After the service is stopped and deleted, `-Uninstall`
   waits up to 10 seconds, above a worker's 3-second stop bound, for every worker running from
   the installation to end. If one still runs then, it stops with an error that names it and
   says what was done: the service and the login entry are removed and every file stays, and
   `-Uninstall` (with `-Purge` if it was given) is run again once the worker has ended.
3. ADR-552 Decision item 2's statement that `-Uninstall` is unchanged is refined by items 1 and
   2; it still removes the whole program directory, workers included.

## Consequences

- An uninstall with a stray worker is refused with nothing removed, and the administrator sees
  which process to end.
- An uninstall whose service worker does not end in time leaves a partial state (no service, no
  login entry, all files). It is reported as such, and a second `-Uninstall` completes it, since
  the checks of item 1 find no service then and the files are still there.
- A worker that starts between the check and the removal (a user's agent started at login in
  that window) makes the removal fail, as ADR-549 already accepts for an agent.
- The gated `windows_installer.rs` checks the refusal in user mode, with no service, and in
  device mode with the service running, using a copy of `ping.exe` in a worker's place. Letting
  the service's own workers through and the wait after the stop are not exercised: they would
  need the installed service to run a worker, which needs a VCI and a job.

## Alternatives considered

- **End every worker running from the installation**: an uninstall would cut a VCI session the
  administrator may not know of; the script already leaves a user's agent to its user (ADR-549).
- **Refuse on every worker, the service's included**: the service's workers end with it, so the
  administrator would have to stop the service by hand first for no gain.
- **Tell the service's workers apart by parent process ID alone**: a reused ID would let a stray
  worker through; the start time rules that out.

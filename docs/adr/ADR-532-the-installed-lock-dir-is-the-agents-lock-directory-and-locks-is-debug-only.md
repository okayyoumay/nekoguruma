# ADR-532: The Installed `lock_dir` Is the Agent's Lock Directory, and `--locks` Is Debug-Only

**Date:** 2026-12-11
**Status:** Accepted (the Consequence that the owner is not checked superseded by ADR-535: the directory must be system-owned, under ancestors no regular user can change)
**Affects:** design 6.7, 8.8; `crates/agent` (`installation`, `vci_shell`, `ngr-agent run`, `identify` and `connect`), `crates/agent/docs/ngr-agent.md`; amends ADR-494 (the `lock_dir` key is no longer validated only) and ADR-511 item 12 (the default and `--locks`)

## Context

The installation file (ADR-494) may name a `lock_dir`, the shared lock area design 6.7 lists
among the per-device settings, but the agent only validated it: the per-VCI and per-vehicle
locks of the same-PC exclusion (design 8.8) stayed in `locks` in the mode's state directory, or
in the directory `--locks` named (ADR-511 item 12). The commands that take VCI locks, `run`,
`identify` and `connect`, must all use one directory, or two of them could hold the same VCI at
once. Two points were open: whether a command-line `--locks` may still override the
administrator's choice, and what an agent does with a configured directory that does not exist.

## Decision

1. **`lock_dir`, when the installation file sets it, is the lock directory** of `run`,
   `identify` and `connect`; without it the directory is ADR-511 item 12's default (`locks` in
   the mode's state directory). The three commands resolve it by one function, so they always
   agree. (Decision by the maintainer, 2026-12-11.)
2. **`--locks` is debug-only.** A release build that is given it refuses the command line, so a
   user cannot step outside the area the administrator fixed for the device's service and its
   runs. In a debug build an explicit `--locks` still wins over `lock_dir`, for tests.
   (Decision by the maintainer, 2026-12-11.)
3. **A configured `lock_dir` that does not exist, or is not a directory, is refused at the
   start** of the command, before a lock, a worker or a connection; the agent never creates it.
   The installer creates it with the owner and permissions the area needs (for a directory that
   several accounts share, the sticky bit the guards already require). An agent that created it
   would leave it owned by whichever account ran first, so a second user's first lock would
   fail. (Decision by the maintainer, 2026-12-11.) The default directory is still made when
   missing, private to the agent's account, as ADR-511 item 12 says.
4. **The rule holds for every take, not only at the start.** The resolved directory carries
   whether it may be made, and the job guards check the installed directory without making it:
   one that an administrator removed while `connect` runs fails the next job's take instead of
   coming back owned by the service account. `connect` resolves the directory where it
   resolved the lookup before, after the record and the other state checks, so the exit
   statuses of those checks are unchanged.

## Consequences

- An installation that names `lock_dir` must create the directory before the agent first runs;
  a missing one stops every command that takes VCI locks until it does.
- The device-mode service and a `run` or `identify` that another account starts in device mode
  share their locks once the installation names a `lock_dir`; without it each account has its
  own (ADR-511 item 12). User-mode runs on a device-mode installation are refused anyway, since
  the mode is the installed one (ADR-494).
- The agent does not check who owns the installed directory; a directory that an ordinary
  account owns passes the guards' checks, and its owner could remove another account's lock
  files. Whether to require an administrator's ownership is left open.
- Tests that need a lock directory of their own use a debug build's `--locks`.

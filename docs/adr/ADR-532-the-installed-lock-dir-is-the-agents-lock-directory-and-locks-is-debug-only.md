# ADR-532: The Installed `lock_dir` Is the Agent's Lock Directory, and `--locks` Is Debug-Only

**Date:** 2026-12-11
**Status:** Accepted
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

## Consequences

- An installation that names `lock_dir` must create the directory before the agent first runs;
  a missing one stops every command that takes VCI locks until it does.
- A device-mode service and user-mode runs on one PC share their locks once the installation
  names one `lock_dir` for both; without it they still do not (ADR-511 item 12).
- Tests that need a lock directory of their own use a debug build's `--locks`.

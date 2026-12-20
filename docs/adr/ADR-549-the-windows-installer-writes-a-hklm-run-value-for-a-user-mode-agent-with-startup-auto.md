# ADR-549: The Windows Installer Writes an HKLM `Run` Value for a User-Mode Agent With `startup = "auto"`

**Date:** 2026-12-18
**Status:** Accepted (Decision item 4 superseded by ADR-550: the script makes a user-mode `lock_dir`; Decision item 6 extended by ADR-553: `-Uninstall` also refuses while a worker the service did not start runs)
**Affects:** design 6.5, 6.7; `packaging/windows/ngr-agent.ps1` (`Get-TomlString`, `Get-Installation`,
`Install-UserAgent`, `-Register`, `-Uninstall`), `crates/agent/docs/ngr-agent.md`,
`crates/agent/tests/packaging.rs`, `crates/agent/tests/windows_installer.rs`; supersedes the
Consequence of ADR-545 that a user-mode installation on Windows is not part of the script

## Context

A shared work device runs the agent in user mode and starts it at each user's login (design
6.5). On Linux a systemd user unit does that. On Windows the installer (ADR-545) installed only
the device-mode service, so a user who wanted the agent at login had to make the entry
themselves, and the installation file's `startup` key had no effect there. Several things were
open: what starts the agent at login, how the script knows the installation is for user mode,
what it does with the steps that belong to the device-mode service (the key, the registration,
the lock directory), and how an uninstall copes with agents running in users' sessions.

## Decision

1. **The login entry is a string value `ngr-agent` under
   `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Run`**, holding the installed binary's
   `connect --mode user`. Windows runs it in every user's session at login, as that user, so each
   agent uses that user's own key and state. It runs in a console window, which is the user's
   sign that the agent runs and whose closing is the stop; the end of the session stops it as
   well (ADR-548). It is written only for `startup = "auto"`; with `explicit` nothing starts the
   agent, as on Linux.
2. **The script reads `mode` and `startup` itself**, with the reader of ADR-547 generalized to any
   top-level string key: one-line literal or basic strings only, multi-line strings skipped, any
   other form refused. `startup` takes the agent's default for the mode, and `explicit` with
   `device` is refused, as the agent refuses it.
3. **A user-mode installation has no service and no installer-made key.** `-Install` copies the
   binary and the installation file with the device-mode ACLs and prints how each user registers
   from their own session with `register --mode user`; `-Register`, which runs the service
   once, refuses a user-mode installation and names that command instead.
4. **A user-mode `lock_dir` is refused.** Several users' agents would share the directory, which
   needs an ACL for each account and `lock_owners` the script does not write; an installation
   that names one would have agents that refuse every job. Until the script sets one up, the
   installation file must leave the key out.
5. **One mode at a time.** `-Install` of either mode refuses while the service, the login entry
   or the installed binary exists (a user-mode installation with `startup = "explicit"` leaves
   only the binary and the file); switching modes takes an `-Uninstall` first.
6. **`-Uninstall` refuses while an agent runs from the installed binary**, other than the
   service's own process, removing nothing and naming each process and its session (an
   `ngr-agent.exe` whose path cannot be read counts as one): its user
   stops it by closing its window, and the script does not end a user's agent without its Close.
   Otherwise it removes the login entry first, so no login starts the agent while it is removed.
   `-Purge` removes the installation file; each user's state and key stay in that user's profile.

## Consequences

- A shared work device on Windows is installed by the same script and the same installation file
  key as on Linux, and a user-mode agent starts at login and stops at logoff with Close 1001.
- The console window is visible for as long as the agent runs; a user who closes it stops the
  agent until the next login or a manual start.
- An agent started at login between the uninstall's check and its removal of the binary makes the
  removal fail after its retries; the uninstall can be run again once that agent is stopped.
- The lock directory shared by several users' agents remains separate work.
- `crates/agent/tests/packaging.rs` checks that the login entry runs the command of the Linux
  user unit, and on Windows runs the script's reader on installation files;
  `crates/agent/tests/windows_installer.rs` installs and uninstalls a user-mode installation on
  the Windows runner, with the refusals above.

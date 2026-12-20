# ADR-545: The Windows Installer Is a PowerShell Script That Runs the Service Once for `identity` and `register`

**Date:** 2026-12-18
**Status:** Accepted (the Consequence that the installed `lock_dir` is not part of the script superseded by ADR-547; the one that a user-mode installation is not, by ADR-549; Decision item 2's uninstalled `workers` directory and the Consequence that the worker builds are not part of the script superseded by ADR-552)
**Affects:** design 6.7, `packaging/windows/ngr-agent.ps1`, `crates/agent/docs/ngr-agent.md`, `crates/agent/tests/packaging.rs`, `crates/agent/tests/windows_installer.rs`, `.github/workflows/ci.yml` (the Windows service test step); builds on ADR-543 and ADR-544

## Context

The device-mode agent on Linux ships a systemd unit and a sysusers file (`packaging/`), and its
documentation lists the administrator's steps. On Windows nothing installed it: nothing created
the service under its virtual account (ADR-543), put the installation file where the agent
reads it with an ACL the agent's writability check (design 7.2) accepts, or ran `identity` and
`register` as the service's account, which only the service itself can do (ADR-544).

The maintainer decided (2026-12-17) that the installer is a PowerShell script rather than an
MSI, that it registers through a one-shot run of the service itself with `register --service`
reading the code from a file, and that registering against a running server end to end is
separate work. The maintainer then chose (2026-12-18): the script copies the agent to
`%ProgramFiles%\nekoguruma`, uninstalling removes the service and the binary and keeps the
installation file and the account's state unless asked to purge them, and the script, its
documentation, a static test and a test that runs it on the Windows runner come together.

## Decision

1. One script, `packaging/windows/ngr-agent.ps1`, in three parameter sets: `-Install`,
   `-Register` and `-Uninstall`. It runs elevated, in Windows PowerShell 5.1 and in PowerShell 7,
   and calls the service control manager through a small C# type it compiles with `Add-Type`
   (create, change the command line, the start type, the recovery actions and their non-crash
   flag, the pre-shutdown timeout, start, stop, status and process, delete), so no argument passes through
   `sc.exe`'s quoting and the exit codes come from the manager itself.
2. `-Install` copies the agent to `%ProgramFiles%\nekoguruma\ngr-agent.exe` and the given
   installation file to `%ProgramData%\nekoguruma\agent.toml`. Both directories get an explicit
   ACL with inheritance removed and nothing kept from an earlier ACL, the files in them included:
   SYSTEM and the Administrators group have full control, the Users group reads, and the
   Administrators group owns them. A regular user can create a directory under `%ProgramData%`
   before the installer runs, so an existing one is reset, and one that is a link is refused. A
   copied binary in a directory only administrators change is what an auto-started service under
   its own account must run; a path the administrator passed could be writable by a user, who
   could then run code as the service. The agent's writability check would accept add-only
   rights on the installation file's directory; the installer grants none, since nothing but
   the installer adds to it. The agent's `workers` directory beside the binary is not installed
   by the script and is removed with it.
3. `-Install` creates the service `ngr-agent` running `connect --mode device --service`
   (ADR-543), started on demand, under `NT SERVICE\ngr-agent`, with a pre-shutdown timeout of
   180 seconds, above the agent's 120-second stop-pending hint, and no recovery action. It starts
   automatically only once it is registered (item 4), so an unregistered service never runs at
   boot. It then
   runs `identity --service` once (ADR-544) and prints its JSON line, whose fingerprint the
   administrator issues the registration code for. It refuses when the service exists.
4. `-Register -ServerKey <hex> -CodeFile <file>` checks that the key is 64 hexadecimal digits and
   that the code file exists before it touches the service, runs `register --service` once with
   the code copied into a directory of its own, prints the registration's JSON line, and then
   turns the recovery actions and the automatic start on and starts `connect`. A `register` that
   ends with 0 and writes no line (ADR-544 item 4) is a warning, and the script goes on. The recovery actions restart the
   service 10 seconds after a failure, every time (the Linux unit's `RestartSec=10`), with the
   non-crash flag set: the agent ends exit 3 with a service-specific code and every other end as
   a clean stop, so exit 3 restarts and exits 1, 2 and 4 do not. It refuses while the service
   runs, unless `-Replace` is given: that stops `connect` and adds `--replace`.
5. Every one-shot run is made with the recovery actions off and the service on demand start, so
   neither a restart nor a reboot after an interruption runs the one-shot command again, and in a
   fresh directory `%ProgramData%\nekoguruma\installer-run` that SYSTEM,
   the administrators and the service's account alone may use, removed after the run. The script
   restores `connect` as the command line whether the run succeeds or not, and a non-zero exit
   status ends the script with an error that names the status and where its reason is (the event
   log, the agent's operational log). After a failed `-Register` the service stays stopped, on
   demand start and with no recovery action, until a `-Register` succeeds.
6. `-Uninstall` turns the recovery actions off, stops and deletes the service, waits for its
   process to end, and removes `%ProgramFiles%\nekoguruma`. Every removal of a directory goes
   through .NET's recursive delete, which removes a link it meets and does not follow it: the
   state directory belongs to the service's account, which could otherwise point a junction at
   files the administrator's purge would then delete. It keeps the installation file and the account's state (its key,
   registration record and log under
   `%SystemRoot%\ServiceProfiles\ngr-agent\AppData\Local\nekoguruma`): the account belongs to the service's name, so a new installation under the same
   name reads the same key and registration and needs no new code. `-Uninstall -Purge` also
   removes the installation file, the account's state, and `%ProgramData%\nekoguruma` when it is
   then empty (the worker's `config.toml` may share it).
7. `-ServiceEnvironment NAME=value` sets the service's environment. It exists for testing a debug
   agent, which selects the DPAPI store only through `NGR_AGENT_KEY_STORE`; a release agent needs
   none.
8. `crates/agent/tests/packaging.rs` checks the script on every platform: the service's name and
   account, the command lines of `connect`, `identity` and `register`, the pre-shutdown timeout
   against `agent::service::STOP_WAIT_HINT` and the restart delay against the Linux unit; a
   Windows build also runs the agent with those command lines outside the
   manager and sees exit 1, not the usage error 2. `crates/agent/tests/windows_installer.rs`,
   gated like the other Windows service tests, runs the script on the runner with the debug
   agent: install, a second install refused, a failed register that leaves `connect` restored
   on demand, register against a stub server with the recovery actions and the non-crash flag
   checked on the machine, uninstall, reinstall with the same key, and purge.

## Consequences

- The gated test installs at the fixed places a release agent uses, so it refuses to start when
  an installation exists and purges what it installed when it ends; it must not run on a machine
  whose installation matters.
- A user-mode installation on Windows, the installed `lock_dir`, the worker builds, and
  registering against a running server end to end are not part of the script.
- The script prints only the JSON lines the agent writes; the code is never on its command line
  or in its output, only in the file the administrator names and the copy it removes.

## Alternatives considered

- An MSI package: rejected by the maintainer for now; the script's steps would become its custom
  actions.
- `sc.exe` and `New-Service`: `New-Service` cannot set a virtual account or the recovery
  actions, and `sc.exe` needs its arguments quoted through PowerShell's native-command rules,
  which differ between PowerShell 5.1 and 7.
- Registering the binary path the administrator gives: no copy, but nothing makes that path
  safe from users.
- Removing the key and registration on every uninstall: every reinstall would then need a new
  registration code; `-Purge` does it when wanted.

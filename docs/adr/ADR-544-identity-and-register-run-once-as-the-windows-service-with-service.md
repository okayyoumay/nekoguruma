# ADR-544: `identity` and `register` Run Once as the Windows Service With `--service`

**Date:** 2026-12-17
**Status:** Accepted
**Affects:** design 6.5, 6.7, `crates/agent` (`main.rs`, `service.rs`, `service/output.rs`), `crates/agent/docs/ngr-agent.md`, `crates/agent/tests/windows_service_register.rs`, `.github/workflows/ci.yml` (the Windows service test step); extends ADR-543

## Context

On Windows the device-mode agent runs as a service under its virtual account
`NT SERVICE\<name>` (design 6.5, ADR-543), and its key lives in that account's DPAPI store
(ADR-507): a blob only that account can open. `identity` must create the key, and `register`
must use it, as that account. An administrator's shell cannot become a virtual account, and a
key it creates lands in the administrator's own profile, which the service never reads. The
virtual account is derived from the service's name, so another service, created only to run
these commands, would have another account and another key.

The maintainer decided (2026-12-17) that both commands get a `--service` mode, that the
installer runs each once by changing the `ngr-agent` service's own command line, that the
fingerprint and the result go to a file the installer names, and that the code comes through
the existing `--code-file`. The maintainer then chose the remaining details: the file is
created new only, every non-zero exit status reaches the manager, a run accepts no stop, and the
gated test covers a successful registration against a stub server.

## Decision

1. `identity` and `register` take `--service`, under the rules ADR-543 item 1 gives `connect`:
   Windows and `--mode device` only, a usage error (exit 2) anywhere else. `--service` comes with
   `--output <file>`, and `--output` only with `--service`; `register --service` also needs
   `--code-file`, since a service has no standard input. Under `--service` both paths must be
   absolute, since a service starts in the system directory. All of these are usage errors.
2. The raw-argument check of ADR-543 item 2 covers the three commands: when the first argument
   is `connect`, `identity` or `register` and a later one is `--service`, `main` hands the thread
   to the dispatcher before anything else. The parser removes `--service` wherever it stands, by
   the same rule, so a line the check sends to the dispatcher is always parsed as asking for the
   service. A process the manager did not start exits as ADR-543 item 2 says.
3. A one-shot run reports Running accepting no control, and answers a Stop or a Preshutdown as
   not implemented. It ends by itself within its own bounds: `identity` within the key store's
   creation lock wait (10 seconds) and the store's own calls, `register` within 5 seconds to
   connect and 30 in all. A registration stopped half-way could be stored at the
   server and not on the device, and then needs a new code.
4. After the installation file, and before the key, a lock or a connection, the run creates the
   `--output` file, only when nothing is at the path; a link there is not followed and counts as
   something (exit 1). On success it writes the line the console prints on stdout and syncs the
   file; on failure it removes the file, and logs a removal that fails. Only a run that ends with
   0 vouches for the file, which is then this run's whole result and never an earlier one. A run
   that is killed, or that panics (a crash to the manager, with a Win32 exit code), can leave an
   empty file, which the installer deletes before it runs the command again. A `register` whose
   registration is stored but whose file cannot be written ends with 0 and no file, and logs why,
   as a closed stdout does not undo a registration.
5. The Stopped status carries every non-zero exit status as that service-specific exit code, and
   0 as a clean stop, so the installer reads the status back from the service. This differs
   from `connect`, which reports only an unrequested 3 (ADR-543 item 6), because the recovery
   actions restart on any non-zero code: the installer turns them on only after the one-shot
   runs, and off again around a later one (a re-registration). Otherwise a failed run would be
   restarted and run again with a code that was already spent.
6. A non-zero exit status is written to the event log and its reason to the operational log as
   ADR-543 item 7 says, with the command's name in the event text. A usage error is found before
   the log starts, so, as for `connect`, only its event and status show it.
7. A test gated like ADR-543 item 9 (`windows_service_register.rs`) runs the installer's flow
   with the DPAPI store on the Windows runner, changing one service's command line between runs:
   - `identity --service` stops cleanly with its line in the file and one DPAPI key file;
   - `register --service` without its code file stops with service-specific code 1 and event 1,
     leaves no file and connects nowhere;
   - `register --service` against a stub server that signs an honest answer stops cleanly, and
     its file names the stub's agent and the key `identity` wrote.

## Consequences

- The Windows installation runs `identity` and `register` through the service. It creates the
  service, runs the one-shot commands, then restores `connect --mode device --service` and sets
  the recovery actions. It needs a directory the service's account may write for the result
  files, and a code file that account may read.
- The installer learns the outcome from two sources: the service's exit code, and the result
  file, read only after a clean stop. The reasons are in the agent's operational log under the
  service account's profile or the configured log directory.
- A re-registration (`register --replace`) follows the same flow with the recovery actions off;
  `connect` must be stopped first, since a running session holds the registration lock (exit 3).

## Alternatives Considered

- **Running the commands through `cmd.exe /c` as the service's command, with redirects**, as the
  service-account test does: it needs no agent change. But the process never reports to the
  manager, so every start waits for the start timeout and leaves error events. On the CI image
  the output of a program started that way was also lost. The maintainer chose `--service`.
- **Reporting 0 to the manager and the status in the file**: this needs no care with the
  recovery actions. But it moves the status out of the channel the maintainer decided on, and a
  failed run would have to write the file too. Not chosen.
- **Accepting a stop during a one-shot run**: this would need a defined interruption point in the
  registration, which could leave it stored at the server but not on the device. The bounds of
  both commands are short. Not chosen.
- **Overwriting an existing output file**: this tolerates an installer that forgets to remove the
  previous file. But if a run then fails before it writes, the old result is left for the new
  run's. Not chosen.

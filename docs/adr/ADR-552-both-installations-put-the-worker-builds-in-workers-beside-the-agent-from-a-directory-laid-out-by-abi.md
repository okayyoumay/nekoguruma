# ADR-552: Both Installations Put the Worker Builds in `workers` Beside the Agent, From a Directory Laid Out by ABI

**Date:** 2026-12-20
**Status:** Accepted (Decision item 2's unchanged `-Uninstall` refined by ADR-553: it refuses while a worker the service did not start runs, and waits for the service's workers)
**Affects:** design 6.7, 7.3, `packaging/windows/ngr-agent.ps1`, `crates/agent/docs/ngr-agent.md` ("Installation (Linux)", "Installation (Windows)"), `crates/agent/tests/packaging.rs`, `crates/agent/tests/windows_installer.rs`; supersedes in part ADR-545

## Context

The agent runs its workers from `workers/<ABI>/<service>` beside its own executable
(`vci_shell::beside_executable`, `worker_host::service::WorkerLayout`, design 7.3). Neither
installation put anything there. The Linux steps installed the agent as `/usr/bin/ngr-agent`,
so the agent would have looked in `/usr/bin/workers`, a place no package should own. The
Windows installer copied only `ngr-agent.exe` into `%ProgramFiles%\nekoguruma` (ADR-545
Decision item 2). An installed device-mode agent therefore found no worker and ran no job until
an administrator copied the builds by hand, into a directory whose ownership nothing checked.

Two choices were open: where the Linux installation puts the builds, and how either
installation takes them.

## Decision

1. **Linux.** The agent is installed as `/usr/lib/nekoguruma/ngr-agent`, and
   `/usr/bin/ngr-agent` is a symbolic link to it. The workers go in
   `/usr/lib/nekoguruma/workers/<ABI>/j2534-0404-service` and `iso22900-service`, for the
   ABIs design 7.3's table bundles for the host (`linux-x86_64` and `linux-x86` on x86_64,
   `linux-arm64` and `linux-armhf` on aarch64). Everything there is owned by root and writable
   by no one else. Linux reports the running executable's path with symbolic links resolved
   (`/proc/self/exe`), so the agent started as `/usr/bin/ngr-agent` looks in
   `/usr/lib/nekoguruma/workers`; the systemd units keep `/usr/bin/ngr-agent`. The 32-bit
   builds are installed whether or not the host has the 32-bit runtime, which the capabilities
   report then names as missing (`runtimeMissing`) instead of the worker.
2. **Windows.** `ngr-agent.ps1 -Install` takes a required `-Workers <dir>` in the layout the
   agent's `--workers` reads, and copies `win-x64` and `win-x86`, each with
   `j2534-0404-service.exe` and `iso22900-service.exe`, to
   `%ProgramFiles%\nekoguruma\workers\<ABI>\`, in both modes. The directories inherit the
   program directory's ACL, so the workers are as safe from regular users as the agent's
   binary. Each copy is made a plain file, since a copy from read-only media would stay
   read-only and `-Uninstall` could not delete it. `-Uninstall` already removed the whole
   program directory and is unchanged.
3. **All or nothing.** The Windows installer checks that every bundled ABI has both services
   before it changes anything, and refuses otherwise, naming each missing file. An installation
   without a build would leave VCIs of that ABI unusable with nothing at install time saying
   so; refusing makes the administrator supply the release's full set.
4. **The agent is unchanged.** It keeps one lookup, `workers` beside its executable, and no
   fixed worker directory of its own, so a development build, a test and an installation find
   their workers the same way.
5. **Out of scope.** The SocketCAN worker (`ngr-socketcan-service`) is not launched by the
   agent yet and is not installed.

## Consequences

- ADR-545 Decision item 2's sentence that the script does not install the `workers` directory,
  and its Consequence that the worker builds are not part of the script, are superseded.
- A release must ship, for Windows, a directory with both ABIs' builds of both services, and for
  Linux, the builds for both ABIs of each host architecture; an installation from a partial
  bundle is refused on Windows and is the administrator's error on Linux.
- On Linux the steps are documentation, as before, with no script to test; the Windows layout
  is checked statically against `WorkerLayout` by `packaging.rs`, and the gated
  `windows_installer.rs` checks that the installed builds are found for every ABI the agent runs
  and that an incomplete `-Workers` is refused with nothing installed.
- Replacing a binary under `/usr/lib/nekoguruma` with a link to elsewhere would also move the
  workers the agent finds; the administrator who installs is trusted with that, as with the
  binary itself.

## Alternatives considered

- **A fixed worker directory the agent reads** (for example `/usr/lib/nekoguruma/workers`
  compiled into a release agent): leaves the agent binary in `/usr/bin`, but gives the agent a
  second lookup that differs between builds and platforms, which the tests would have to cover
  separately.
- **Workers in `/usr/bin/workers`**, by the current lookup: a directory of foreign binaries in
  `/usr/bin` is outside any packaging convention.
- **A release bundle with a fixed layout** that the installer finds beside itself: ties the
  script to a release format that does not exist yet; `-Workers` takes the same layout and can
  name the bundle's directory once it does.
- **Installing whatever ABIs are present**: an agent missing a build fails only when a job needs
  it; refusing at install time surfaces the gap at once.

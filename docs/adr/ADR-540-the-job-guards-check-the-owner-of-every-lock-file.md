# ADR-540: The Job Guards Check the Owner of Every Lock File

**Date:** 2026-12-15
**Status:** Accepted
**Affects:** design 6.7, 8.8; `crates/ngr-library-resolver` (`writability`: `TrustedOwner`,
`Policy::for_lock_files`, `Policy::trusting`, `check_file_owner`), `crates/agent` (`guards`:
`LockOwners`, `GuardError::UntrustedOwner`, `GuardError::UntrustedVehicleOwner`; `installation`:
`lock_owners`; `vci_shell::resolve_lock_dir`, `LockDir`), `crates/agent/docs/ngr-agent.md`,
`crates/ngr-library-resolver/docs/library-resolver.md`; answers ADR-535's Consequence on lock
files of another owner

## Context

ADR-535 requires the installed `lock_dir` to be owned by the system, under directories no regular
user can change, and lets a directory that every account may add to pass when no one can remove
or replace another account's entries (the sticky bit on Unix, add-only rights on Windows). Such a
directory still lets any local account create a file under a name the guards use (`vci-*.lock`,
`reprogramming.lock`, `vehicle-*.lock`) before an agent does. The file is then that account's, so
it can delete it while an agent holds its lock; the next job creates a new file under the same
name and locks it while the first job still runs, and the exclusion of design 8.8 is gone.
ADR-535 left open whether to close this with a directory only the agents' group may write, or
with a check of each lock file's owner. The maintainer chose the owner check, and decided which
owners it trusts.

## Decision

1. **The guards check the owner of every lock file they open**, right after the open and before
   the OS lock: the per-VCI file, the reprogramming slot and the vehicle buckets, in every lock
   directory (the installed `lock_dir`, the default directory, a debug `--locks`). A file the
   guards create belongs to the process's account (on Windows to its token's default owner, which
   item 2 trusts too), so it passes. (Decision by the maintainer, 2026-12-15.)
2. **The trusted owners are the system's accounts, the account the process runs as and the
   accounts the installation file lists** in a new optional key, `lock_owners`, whichever way the
   lock directory was named. Without the key they are the system's and the process's; on Windows
   the process's are its token's user and its default owner (BUILTIN\Administrators for an
   elevated administrator). The process's own account is trusted in release
   builds too, unlike for the files of design 7.2, since the agent creates its lock files itself.
   (Decision by the maintainer, 2026-12-14.)
3. **`lock_owners` names accounts by their numeric identity**: a decimal uid on Unix, a SID in
   its text form (`S-1-...`) on Windows. Nothing is looked up by name, so the check does not
   depend on name resolution or on an account being renamed. A value that is not one of these, in
   the form the operating system prints (a SID's parts in decimal without leading zeros, an
   authority below 2^32, at most 15 sub-authorities), is refused when the installation file is
   read, as any other malformed key, since another spelling could never match a file's owner. (Decision by the
   maintainer, 2026-12-15.)
4. **A file of another owner fails the take** with `GuardError::UntrustedOwner` (or
   `UntrustedVehicleOwner`, which leaves out the VIN-derived bucket name, ADR-262), as a lock file
   that is not a regular file fails it (ADR-262 item 6), and the job is handled as after that
   failure; the guards neither wait for the file nor delete it. The path and the owner
   go only to the operational log's `external` field. An administrator removes the file.
   (Decision by the maintainer, 2026-12-15.)
5. **The owner is read through the open handle** (`ngr_library_resolver::check_file_owner`: the
   file's uid on Unix, its owner SID from the security descriptor on Windows), so the file judged
   is the one that is locked, not whatever the name points to later. The operating-system calls
   stay in `ngr-library-resolver`, as ADR-535 item 3 placed them.

## Consequences

- An installation whose agents run as different accounts on one device lists every one of them in
  `lock_owners`; otherwise a job of one account fails on a lock file another account created.
- On Windows an elevated process creates files owned by BUILTIN\Administrators, a system owner,
  so they pass everywhere; a standard account's files need that account listed.
- A foreign lock file stops every job that needs it until an administrator deletes it. The
  denial of service stays, but a second job can no longer run beside the first.
- The guards' public take functions, which tests and the hardware checks call, trust the
  default owners only; the commands pass the installation's list.
- A file system that does not keep the creator's uid (NFS with root squashing, a vfat or CIFS
  mount with a fixed `uid=`) makes every lock file the agent creates look foreign, so every take
  fails there: such a mount cannot hold the lock directory.
- A planted file the agent cannot open fails the take before its owner is read, with the open's
  error rather than the untrusted-owner one. Where hard links to another account's files are
  allowed, a link from a trusted lock file to a lock name the agent has not created yet passes the
  check; it cannot break the exclusion (the link stays the trusted owner's), only make a job wait
  on itself until it is cancelled.
- The guards' own refusal test runs on Unix only; the owner read on real files is tested on both
  platforms in `ngr-library-resolver`.

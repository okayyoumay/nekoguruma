# ADR-547: The Windows Installer Reads `lock_dir` From the Installation File and Creates It Add-Only for the Service Account

**Date:** 2026-12-18
**Status:** Accepted
**Affects:** design 6.7, 8.8; `packaging/windows/ngr-agent.ps1` (`Get-LockDir`, `Assert-LockDir`,
`New-LockDirectory`, `-Install`, `-Uninstall -Purge`), `crates/agent/docs/ngr-agent.md`,
`crates/agent/tests/windows_installer.rs`

## Context

The agent never creates the installation file's `lock_dir` and refuses one that is missing, not
owned by the system, or under a directory a regular user can change (ADR-532, ADR-535). On Linux
the administrator's installation steps create it. The Windows installer (ADR-545) copied the
installation file but did nothing with the key, so a Windows device whose `agent.toml` names a
lock directory had an agent that refused its jobs. Three things were open: how a PowerShell
script learns the key, which ACL gives the device-mode service account what the job guards need
and nothing more, and what the installer does with a directory that already exists.

## Decision

1. **The script reads `lock_dir` itself, in the forms a path is written in.** PowerShell has no
   TOML reader, and the agent has no command that prints its installation. The script accepts
   the key at the top level of the file as a one-line literal string or a one-line basic string
   whose only escapes are `\\` and `\"`, skips multi-line strings (the distribution root's PEM)
   so that no line inside one is taken for the key, and refuses any other form of the key, a
   second occurrence, a path that is not on a local drive and a path with a `..` component. It
   refuses rather than guesses: a form it skipped would leave the directory missing, and one it
   misread would put the ACL on the wrong directory. The agent still reads the file with its own
   parser and checks the result.
2. **The lock directory is add-only for the service's account.** It is owned by the
   Administrators group and has no inherited entry. SYSTEM and the Administrators group have
   full control; `NT SERVICE\ngr-agent` may list the directory, add files to it, read
   attributes, traverse it and read its ACL, and gets read access to the files in it, through an
   entry that applies only to them. It has no right to delete or replace a file, add a
   subdirectory or change the ACL. The guards need no more: they create a missing lock file,
   and then open it read-only. A file the account creates is its own (ADR-540), and it can write
   the file through the handle that created it. This is the Windows counterpart of the Linux
   device-mode `1770` mode with the sticky bit, and it passes ADR-535's container rule, which
   accepts add rights for accounts other than the system's.
3. **Each missing directory above it is created as a system directory.** It gets the same ACL as
   `%ProgramData%\nekoguruma`. A directory created under a drive root would otherwise inherit
   the root's entry that lets authenticated users modify subfolders, which the agent refuses. An
   existing directory above it is left as it is: the agent's own check refuses it if a regular
   user can change it.
4. **An existing lock directory is taken only when it holds nothing but lock files.** The names
   are those the guards create: `vci-*.lock`, `vehicle-*.lock` and `reprogramming.lock`, as
   regular files. Its ACL is replaced, which a mistyped path naming a directory with other
   content must not get, so the installer refuses such a directory, and a link, before it changes
   anything. An earlier installation's lock files stay and are reset to inherit the new ACL.
5. **`-Uninstall -Purge` removes the lock directory while it holds lock files only.** Otherwise
   it warns and keeps the directory. The directories above it stay.
6. **The script writes no `lock_owners`.** It installs only the device-mode service, which is
   one account. Agents of several accounts sharing a lock directory are a user-mode
   installation, which the script does not make.

## Consequences

- The script's reader is narrower than TOML. A `lock_dir` written as a multi-line string, with
  other escapes, in a table or as a UNC path is refused at install time, although the agent
  would accept some of these forms; the administrator rewrites the line.
- A lock directory on a network share cannot be installed by the script.
- The installer checks the directories above the lock directory only for existence. An unsafe
  existing one shows when the agent starts, as on Linux.
- Only the device-mode service's account can create lock files in the directory. A user-mode
  agent on the same device that names the same `lock_dir` would need its own add right and its
  SID in `lock_owners`, which no installer sets up yet.

# ADR-547: The Windows Installer Reads `lock_dir` From the Installation File and Creates It Add-Only for the Service Account

**Date:** 2026-12-18
**Status:** Accepted (Decision item 6 refined by ADR-549: the script now makes a user-mode installation, and refuses `lock_dir` in it; Decision items 2, 4 and 6 refined by ADR-550: a user-mode `lock_dir` is add-only for the Users group, the owners trusted are those of `lock_owners`, and the OWNER RIGHTS entry does not stop a file's owner from deleting it)
**Affects:** design 6.7, 8.8; `packaging/windows/ngr-agent.ps1` (`Get-LockDir`, `Get-ServiceSid`, `Assert-LockDir`,
`New-LockDirectory`, `-Install`, `-Uninstall -Purge`), `crates/agent/docs/ngr-agent.md`,
`crates/agent/tests/windows_installer.rs`; supersedes the Consequence of ADR-545 that the installed
`lock_dir` is not part of the script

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
   subdirectory or change the directory's ACL. An OWNER RIGHTS entry, also for the files only,
   limits the owner of a file to reading it, so the account cannot change the ACL of a file it
   created and then delete it. The guards need no more: they create a missing lock file, and
   then open it read-only. A file the account creates is its own (ADR-540), and it can write the
   file through the handle that created it. This is the Windows counterpart of the Linux
   device-mode `1770` mode with the sticky bit, and it passes ADR-535's container rule, which
   accepts add rights for accounts other than the system's.
3. **Each missing directory above it is created as a system directory.** It gets the same ACL as
   `%ProgramData%\nekoguruma`. A directory created under a drive root would otherwise inherit
   the root's entry that lets authenticated users modify subfolders, which the agent refuses. An
   existing directory above it is left as it is: the agent's own check refuses it if a regular
   user can change it.
4. **An existing lock directory is taken only when no regular user made it or anything in it.**
   Before the installer changes anything, the directory must be owned by SYSTEM or the
   Administrators group, not be a link, and hold only lock files, by the names the guards create
   (`vci-*.lock`, `vehicle-*.lock`, `reprogramming.lock`), as regular files owned by SYSTEM,
   the Administrators group or the service's account, and neither the directory nor a file may
   have an entry that gives an account other than SYSTEM and the Administrators group a right to
   change or replace it (delete, change the ACL or owner, write a file's data, delete in the
   directory). A user who created or may change the directory or a file could keep a handle with
   that right, which outlasts the installer's new ACL, and a user's file in it would be kept with
   that user as owner. A mistyped path naming a directory with other content
   must not get the new ACL. Missing directories above a missing lock directory must end at an
   existing directory. The path may not overlap the directories the installer makes for other
   files (the program directory, its run directory, the service account's state) or contain the
   installation file's directory. The directory itself is checked again after the service is
   created: a lock directory that was missing must still be missing (the installer creates it
   without taking over an existing one), and an existing one is checked again once its new ACL
   bars regular users. Only then are the lock files in it reset to inherit the new ACL. Every
   `icacls` call on it acts on a link itself, not on its target. An earlier installation's lock
   files stay.
5. **`-Uninstall -Purge` removes the lock directory while it passes the same check.** Otherwise it
   warns and keeps the directory. The directories above it stay. When the installed file's
   `lock_dir` cannot be read, the file stays too, so the directory is not lost.
6. **The script writes no `lock_owners`.** It installs only the device-mode service, which is
   one account. Agents of several accounts sharing a lock directory are a user-mode
   installation, which the script does not make.

## Consequences

- The script's reader is narrower than TOML. A `lock_dir` written as a multi-line string, with
  other escapes, in a table or as a UNC path is refused at install time, although the agent
  would accept some of these forms; the administrator rewrites the line.
- A lock directory on a network share cannot be installed by the script.
- The service account's SID is computed from the service's name (S-1-5-80 and the SHA-1 of the
  upper-case name), since the account does not resolve before the service exists.
- The installer checks the directories above the lock directory only for existence. An unsafe
  existing one shows when the agent starts, as on Linux.
- Only the device-mode service's account can create lock files in the directory. A user-mode
  agent on the same device that names the same `lock_dir` would need its own add right and its
  SID in `lock_owners`, which no installer sets up yet.

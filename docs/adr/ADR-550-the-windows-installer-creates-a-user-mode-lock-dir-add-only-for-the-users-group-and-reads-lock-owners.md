# ADR-550: The Windows Installer Creates a User-Mode `lock_dir` Add-Only for the Users Group and Reads `lock_owners`

**Date:** 2026-12-19
**Status:** Accepted
**Affects:** design 6.7, 8.8; `packaging/windows/ngr-agent.ps1` (`Get-TomlValue`,
`Get-TomlStringArray`, `Get-LockOwners`, `Get-LockFileOwners`, `Assert-LockDir`,
`New-LockDirectory`, `Install-UserAgent`, `-Uninstall -Purge`), `crates/agent/docs/ngr-agent.md`,
`crates/agent/tests/windows_installer.rs`; supersedes Decision item 4 of ADR-549 and refines
Decision items 2, 4 and 6 of ADR-547

## Context

On a shared work device the agents of several users run in user mode, and the agents of one
device must share one lock directory, so that two jobs never use the same VCI, vehicle or
reprogramming slot at once (design 8.8). Every user's agent must be able to create a lock file
there, and the job guards trust a lock file only when its owner is the system, the agent's own
account or an account the installation file lists in `lock_owners` (ADR-540). On Linux the
administrator's steps make a mode `1777` directory and list every user's uid in `lock_owners`.
On Windows the installer made the directory only for the device-mode service's account
(ADR-547) and refused `lock_dir` in a user-mode installation (ADR-549 item 4), so user-mode
agents on one device could not share a lock directory.

Three choices were open, and the maintainer decided them on 2026-12-19: whom the add-only ACL
names, where the installer learns the agents' accounts, and what adding a user later takes.

## Decision

1. **In user mode the installer creates the installation file's `lock_dir` with ADR-547's
   add-only ACL for the Users group** (`BUILTIN\Users`, S-1-5-32-545) in place of the service's
   account. Users may list the directory, add a file, read attributes, traverse it and read its
   ACL, and read the files in it; they may not delete or replace another's file, add a subdirectory or
   change the directory's ACL. This is the Windows counterpart of the Linux `1777` directory,
   which also lets a file's owner delete it: the OWNER RIGHTS entry of ADR-547 item 2 does not
   keep an owner to reading its own file. On the Windows runner the account that created a lock
   file changed its ACL with `icacls /grant` and then deleted it, and a creator may in any case
   give its file an explicit security descriptor of its own. This corrects ADR-547 item 2's
   statement for both modes; what the job guards rest on, that no account can change or delete
   another account's lock file, holds and is tested. Naming each account instead was rejected:
   the trust a job rests on is the owner check, which is the same either way, and an ACL per
   account would need changing for every user added. (Decision by the maintainer, 2026-12-19.)
2. **The accounts come from the installation file's own `lock_owners`**, which the administrator
   writes; the installer reads it and writes nothing. The installer and the agent then read the
   same list, and no parameter can differ from the file. (Decision by the maintainer,
   2026-12-19.)
3. **The installer checks the SIDs' form only**: `S-1-` (in either case), then 1 to 16 decimal
   parts below 2^32 without leading zeros, the form the agent accepts (ADR-540 item 3). It
   resolves nothing, so an account that does not exist yet can be listed, and the check does
   not depend on name resolution. It reads the key only as a one-line array of one-line strings
   whose only escapes are `\\` and `\"` and refuses any other form, as it reads `lock_dir`
   (ADR-547 item 1). (Decision by the maintainer, 2026-12-19.)
4. **An installation without `lock_owners` is accepted** (a device with one user): an agent
   trusts its own account's lock files anyway. (Decision by the maintainer, 2026-12-19.)
5. **The lock files the installer trusts in an existing lock directory** (ADR-547 item 4), and
   in one `-Uninstall -Purge` removes, are those owned by SYSTEM, the Administrators group or an
   account in `lock_owners`, and in device mode the service's account too: the owners the agents
   of the installation trust. An existing lock file of another account refuses the install
   before anything is installed, naming the file. When `-Purge` cannot read `lock_dir`,
   `lock_owners` or the mode, the installation file stays, so the directory is not lost.
6. **Adding a user later takes one edit**: the administrator adds the user's SID to
   `lock_owners` in the installed `agent.toml`. The ACL already covers every user, and the
   installer need not run again.

## Consequences

- Any local user can add a file to the lock directory, an account that runs no agent included.
  The agents refuse such a file (ADR-540), so no job runs beside another, but the file stops the
  jobs that need it until an administrator deletes it, the denial of service ADR-540 already
  accepts.
- A user missing from `lock_owners` still runs jobs, but the other users' agents refuse that
  user's lock files, and that user's agent refuses theirs.
- A device-mode installation also has the lock files of the accounts in `lock_owners` trusted
  when an existing directory is taken; the script still writes no `lock_owners` (ADR-547 item 6).
- An account can delete its own lock files, so a listed user's agent may delete a lock it holds;
  the trust in a listed account is that of the Linux sticky-bit directory, which lets the owner
  of a file delete it. In device mode the one account is the service's, whose own files these
  are.
- The gated Windows test stands in for two users with two services' virtual accounts, which
  are members of the Users group as a user is.

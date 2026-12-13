# ADR-535: The Installed `lock_dir` Must Be System-Owned, Under Ancestors No Regular User Can Change

**Date:** 2026-12-13
**Status:** Accepted
**Affects:** design 6.7, 7.2, 8.8, `docs/glossary.md`; `crates/ngr-library-resolver` (`writability`: `Role::SharedDirectory`, `check_shared_directory_with`), `crates/agent` (`installation::trusted_owners`, `vci_shell::resolve_lock_dir`, `connect`), `crates/agent/docs/ngr-agent.md`, `crates/ngr-library-resolver/docs/library-resolver.md`; amends ADR-532 (its Consequence that the owner is not checked); annotates ADR-494

## Context

ADR-532 made the installation file's `lock_dir` the agent's lock directory and left one question
open: nothing checked who owns it. A directory that several agent accounts share is
world-writable with the sticky bit, which the job guards require, and the sticky bit does not bind
the directory's owner. An ordinary account that owned it could therefore delete the lock files
another account's job holds and break the same-PC exclusion of design 8.8. The same holds one
level up: whoever can change a directory above `lock_dir` can rename it away and put a directory
of their own in its place. Before ADR-532 the device service always used its private state
directory, so the question did not arise.

The installation file itself is already checked as a system file (ADR-494, design 7.2): it, and
every directory above it, must be owned by the system and not changeable by a regular user. A
lock directory cannot pass that rule as it stands, since every account must be able to create
files in it.

## Decision

1. **The installed `lock_dir` must be owned by a system owner**: root on Unix; SYSTEM,
   BUILTIN\Administrators or TrustedInstaller on Windows, the owners of `Policy::system()`.
   Its own mode or ACL is not judged by this check: the guards judge the mode a shared lock
   directory needs. (Decision by the maintainer, 2026-12-13.)
2. **Every directory above it, and every link on the way, follows the container rule of design
   7.2**, as the ancestors of the installation file do: owned by a system owner and not
   changeable by a regular user, where a sticky directory on Unix, or one that grants only
   add-file and add-subdirectory rights on Windows, passes. (Decision by the maintainer,
   2026-12-13.)
3. **The check lives in `ngr-library-resolver`** beside the 7.2 check, which already reads owners
   and ACLs on both platforms: a new role, `SharedDirectory`, is judged by its owner alone and
   must be a directory, and `check_shared_directory_with(dir, policy)` walks it with its
   ancestors as containers. The agent adds no operating-system code of its own. (Decision by the
   maintainer, 2026-12-13.)
4. **The owners trusted are the installation's** (`installation::trusted_owners`): the system's,
   and in a debug build with the installation file's location override also the current user, as
   for the installation file, so tests can use directories they own. A release build trusts the
   system's alone. (Decision by the maintainer, 2026-12-13.)
5. **The check runs once, when a command resolves the directory** (`vci_shell::resolve_lock_dir`),
   after the existence check of ADR-532 item 3 and before any lock, worker or connection, as the
   installation file is read once. A directory that fails is refused with every finding and the
   command ends with exit 1, as for a missing one. A job's later take does not repeat it: only a
   system owner can give the directory to another account afterwards. (Decision by the
   maintainer, 2026-12-13.)

## Consequences

- An installer that names `lock_dir` creates it owned by root or an administrator, in a
  directory no regular user can change; a directory created by an ordinary account, or under its
  home directory, now stops every command that takes VCI locks.
- The default lock directory, private to the agent's account (ADR-511 item 12), and a debug
  build's `--locks` are not checked: neither is shared with another account.
- A change of owner or mode after the start is not seen until the next command resolves the
  directory again.
- Unit tests of the Windows rule run on synthetic owners and ACLs; the refusal on real files is
  tested on Unix only, since a Windows test would need an owner it cannot set without a
  privilege.

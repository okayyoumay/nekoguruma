# ADR-529: The Database Tests Copy a Template Cluster Made Once per Installation

**Date:** 2026-12-09
**Status:** Accepted (items 1 and 3 refined by ADR-530: the template has 1 MB WAL segments and only the `postgres` database; item 1's key refined by ADR-542: the binaries' size and modification time instead of `initdb --version`)
**Affects:** `crates/ngr-server-harness` (`postgres.rs`), the server's database tests (`crates/server/tests/postgres/`), the hardware checks that start a server; refines ADR-458 item 9

## Context

ADR-458 item 9 gives each database test a cluster of its own, and the helper made it with
`initdb` before every start. The server's database tests are now most of `core-windows`' time on
pull requests (several hundred tests, run eight at a time in a nextest run of their own), and
the time is spent in the work each test starts rather than in waiting for a thread. `initdb`
writes the whole catalogue of a new cluster every time, although every test asks for the same
one: the same binaries, the same options, the same account. On a Linux development machine it
took 0.5 to 0.9 s per test, against 0.05 s for copying the directory it produces and 0.12 s for
`pg_ctl start`.

ADR-458's Consequences named a cluster shared by all tests as the way up. A shared cluster would
also save the start, but tests that stop the database, take it down while a server runs or
depend on the cluster's own settings would need clusters of their own beside it, and every test
would have to create and drop a database of its own and agree on names.

## Decision

1. `initdb` runs once per PostgreSQL installation and account, not once per test (apart from
   processes that start together on a fresh temporary directory, which may each run it once;
   item 4 keeps one result). Its output, a
   cluster that has never been started, is kept as a template, named after a hash of a format
   number, the binaries' directory, `initdb --version` and the account the cluster runs as, so
   that another installation, a new version or a change to the options gets a template of its
   own.
2. The templates live in a directory of the running account's own inside the temporary
   directory. On Unix, where that directory is usually shared, its name carries the user id, it
   is made owner-only, and a directory that is not owner-only or that another account owns is
   refused with a message that says to remove it: the template's name is predictable, and a
   cluster planted there would run its configuration as the test's account (or as `postgres`
   when the tests run as root). On Windows the temporary directory is the account's own.
3. Each test copies the template's data directory into its own temporary directory, keeping each
   entry's permissions and refusing anything but directories and plain files (and handing the
   entries to the `postgres` account when the tests run as root), writes its settings and starts
   it as before. ADR-458 item 9 holds otherwise: one cluster per test, password authentication on
   127.0.0.1, no Unix socket, `pg_ctl` and `initdb` only.
4. A process that finds no template makes one in a directory of its own, writes the template's
   password file last, and renames the directory into place. A rename that fails because another
   process got there first drops its own directory and uses the one in place; one that fails with
   no template in place is tried again for two seconds, since a program that holds a file just
   written can block a rename on Windows. A template is used only when its password file and the
   files that show `initdb` finished are there, so a half-made template is never copied, and
   nextest's process per test needs no lock.
5. Every copy has the template's superuser password, a random one chosen when the template is
   made. The password keeps the reason of ADR-458 item 9 (no `trust`); it is no longer different
   per test, which nothing relied on.

## Consequences

- A database test no longer pays for `initdb`, except the first ones after a PostgreSQL upgrade or
  on a fresh temporary directory. The start and the test's own work remain.
- On the Windows runner the change did not shorten the database tests' step by more than its
  spread between runs (756 s for 627 tests, against 627 to 861 s on the pull requests before it),
  so most of a test's time there lies elsewhere than `initdb`.
- Templates stay in the temporary directory between runs, one per installation and account
  (about 40 MB each), and so does the staging directory of a test killed while it made one. CI
  discards the runner; a developer's machine keeps them until the temporary directory is cleaned,
  which is safe at any time.
- A change to what `initdb` is given (options, locale, authentication) must bump the format
  number in the helper, or tests keep copying the older template.

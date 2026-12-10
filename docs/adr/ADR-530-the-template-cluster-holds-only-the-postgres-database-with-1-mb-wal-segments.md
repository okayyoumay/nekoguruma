# ADR-530: The Template Cluster Holds Only the `postgres` Database, with 1 MB WAL Segments

**Date:** 2026-12-10
**Status:** Accepted
**Affects:** `crates/ngr-server-harness` (`postgres.rs`), the server's database tests (`crates/server/tests/postgres/`), the hardware checks that start a server; refines ADR-529 items 1 and 3

## Context

ADR-529 made each database test copy a template cluster instead of running `initdb`, and found
no change on the Windows runner that one run could show. Measured there per phase (the harness
wrote each phase's time to a file in a measurement-only commit, and a step summed them over the
555 tests that start a cluster), the copy of the template was by far the largest part: 4.65 s
per test on average, against 0.79 s for `pg_ctl start`, 1.0 s for the migrations and 1.57 s for
removing the test's directory at the end. On a Linux development machine the same copy takes
0.2 s. The runner's antivirus real-time protection was off, so the cost is the file system's own,
and it grows with both the bytes and the files copied.

`initdb`'s output was 39 MB in 970 files: a 16 MB WAL segment, and three databases of about
300 files each (`template0`, `template1` and `postgres`). The tests use only `postgres`; nothing
in the server or its tests creates a database.

## Decision

1. `initdb` makes the template with 1 MB WAL segments (`--wal-segsize=1`), the smallest it
   allows. Nothing in the tests writes enough WAL for the segment size to matter.
2. After `initdb`, the helper starts the template once, on a free port with the tests' own
   settings, drops `template0` and `template1` through `psql` (each first made an ordinary
   database, which a drop needs), and stops it with a clean shutdown, before it writes the
   password file that marks the template whole (ADR-529 item 4). The copies start from a cleanly
   shut-down cluster, as before. `psql` is used because PostgreSQL's single-user mode refuses an
   account with administrator rights on Windows, which the runner's account has, while `pg_ctl`
   gives up those rights before it starts the server.
3. The template's format number is bumped, so an older template is not copied.

A test that needs to create a database therefore has no `template1` to create it from, and fails
with PostgreSQL's own error that names the missing template; such a test would recreate it in its
own cluster or a later decision would keep `template1`.

## Consequences

- A template is 14 MB in 382 files instead of 39 MB in 970. On the Windows runner the copy fell
  from 4.65 s to 1.0 s per test on average and the removal at the end from 1.57 s to 0.40 s;
  summed over the tests that start a cluster, the helper's own phases (finding the template, the
  copy, `pg_ctl start` and `stop`, the removal) fell from 4330 s to 1555 s of test time. The
  `ci-windows-server` step took 867 s in the measured run before the change, 472 s with item 1
  alone and 493 s with both items, though the step's time varies by several hundred seconds
  between runs (440 to 861 s on recent runs before the change), so the per-phase totals are the
  firmer measure. On Linux the copy fell from 0.2 s to 0.05 s.
- What remains per test on Windows is mostly `pg_ctl start` (about 0.8 s), the migrations (about
  0.7 s), the copy (1.0 s) and finding the template (about 0.4 s, most of it running `initdb
  --version`).
- The tests now also need `psql` from the same PostgreSQL directory, which the server packages
  of the supported platforms install beside `initdb` and `pg_ctl`.
- Making a template now starts and stops a cluster once, which adds about a second to the first
  test after a PostgreSQL upgrade or on a fresh temporary directory.

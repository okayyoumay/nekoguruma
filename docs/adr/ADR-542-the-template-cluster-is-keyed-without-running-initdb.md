# ADR-542: The Template Cluster Is Keyed Without Running `initdb`

**Date:** 2026-12-15
**Status:** Accepted
**Affects:** `crates/ngr-server-harness` (`postgres.rs`), the server's database tests (`crates/server/tests/postgres/`); refines ADR-529 item 1

## Context

ADR-529 item 1 names the template cluster after a hash of a format number, the binaries'
directory, the output of `initdb --version` and the account the cluster runs as, so that another
installation or a new PostgreSQL version gets a template of its own. Every test process computes
that name before it can copy the template, so every database test starts `initdb` once just to
read its version. ADR-530 measured the step of finding the template at about 0.4 s per test on
the Windows runner, most of it that process, against a few milliseconds of file-system work.

The version string was only a way to notice that the binaries changed. Installing another
version, or reinstalling the same one, replaces the files, which changes their size or their
modification time.

## Decision

1. The template's name hashes the size and modification time (in nanoseconds since 1970) of
   `initdb` and `postgres` in the binaries' directory instead of the output of
   `initdb --version`; the format number, the directory and the account stay in it. Finding the
   template therefore starts no process. `postgres` is included because the template is the
   output of the server binary that `initdb` runs, which a package can update on its own.
2. The format number is bumped, so templates named the old way are not found again and stay
   unused in the temporary directory, like any template of an earlier format.
3. A binary whose metadata cannot be read, or whose modification time lies before 1970, fails
   the test with a message naming the file; the helper does not fall back to running it.

## Consequences

- Finding the template on the Windows runner: MEASUREMENT_FIND (the `ci-windows-server` step's
  per-phase totals over the tests that start a cluster, from a measurement-only commit that
  wrote each phase's time per test and summed them).
- Copying the same binaries over an installation while keeping their size and modification time
  would reuse the old template. Package managers and installers set a new time, and a template
  from the wrong version fails to start with PostgreSQL's own message that names the version,
  so such a case is visible rather than silent.
- Touching a binary (a restore from backup, a file-system copy that resets the time) makes a new
  template once, which costs about a second for the first test.

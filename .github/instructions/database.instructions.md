---
applyTo: "db/**,crates/server/**/*.rs"
---

# Review guidelines: the server's database

The server keeps its state in PostgreSQL (`db/migrations/`, `db/README.md`). Tenants share the
tables and there is no row-level security, so every query keeps tenants apart itself.

Flag as P0:

- **A query that crosses tenants**: a `SELECT`, `UPDATE`, `DELETE` or join on tenant data that
  does not name the session's tenant (`tenant_id = $n`), or that takes the tenant from the
  request body or from a row found by a client-supplied ID alone.

Flag as P1:

- **Read, then write**: a value read in one statement and written back from the application
  (a count, a version, a state, a balance) at READ COMMITTED without a row lock, an atomic
  update (`SET n = n + 1`) or a constraint that refuses the lost update; and a change split over
  two transactions where a failure or a concurrent request between them leaves the rows
  inconsistent.
- **Lock order**: two paths that lock the same rows or tables in opposite orders, counting the
  locks that inserts, updates and foreign-key checks take as well as explicit `FOR UPDATE`, or
  an advisory lock key that another path uses for something else. Name both paths and the
  order each takes.
- **Migrations**:
  - an edit to a migration that is already on `main` (add a new file instead);
  - a migration that rewrites or scans every row of a table that grows with use (an `UPDATE`
    without a bound, a backfill, a column type change, a non-concurrent index on a large table)
    in one transaction, holding its lock for the whole run, without a note in the pull request
    on why the table is small enough or how it is done in steps;
  - a dropped column or table, or a `CASCADE` that removes data, that no design section or ADR
    decides;
  - a constraint the code relies on that the migration does not create, or a query the new
    access path needs without an index that serves it.
- **Transactions**: a stated isolation level that does not give what the comment around it
  claims, a statement that must be in the transaction but runs on the pool, or a long wait
  (network, object store, agent) while a transaction holds row locks.

# ADR-587: A Retention Setting per Tenant Dates Ended Jobs, and a Change Recomputes Them

**Date:** 2026-12-27
**Status:** Accepted
**Affects:** design 4.3 and 6.8; `crates/server` (`retention_settings`, `agent_events`, `job_expiry`, `job_queue`, `jobs`, `reconcile`, `datasets`, `audit`), `db/migrations/0029_retention_settings.sql`, `db/README.md`, `api/openapi.yaml`; completes ADR-583 item 8

## Context

ADR-237 and design 4.3 make every retention period an operator setting per tenant and record kind, with no jurisdiction-specific defaults, and ADR-557 makes a job's result one of the kinds. Neither the database nor the server's configuration had a place for a setting, and only `datasets` had a `retain_until`, left empty (ADR-583 item 8). A removal pass needs a date on the job, since a job's `result` and `commLog` objects and its request rows go together and not every job has a dataset.

An end of a job reads the setting while an administrator may be changing it. Under READ COMMITTED, without a lock, an end can read the old period, and commit after the change has recomputed the rows that had ended before: that job keeps the old date. A lock taken in the same statement as the read does not help, since the statement's snapshot is taken before the lock is granted.

## Decision

1. **The setting.** `retention_settings` holds one row per tenant and record kind: `months`, 1 to 1200. The only kind is `jobResult`. No row means no date: nothing is removed by age. An administrator with no scope sets it (`PUT /v1/retention-settings/{kind}`), removes it (`DELETE`) and lists the settings (`GET /v1/retention-settings`).
2. **The date.** `jobs.retain_until` is the UTC date of `finished_at` plus the setting's months, a month end clamped as PostgreSQL adds months, and null for an open job or a tenant without the setting. It is always computed from `finished_at`, never from a stored date. Every end writes it, the end of a job waiting for on-site recovery included, and a report that reopens a job clears it. A `procedure` dataset takes its job's date. The `Job` and `Dataset` documents do not show it yet.
3. **A change recomputes the existing rows.** In the change's own transaction, one statement rewrites the date of the tenant's ended jobs and a second one that of their `procedure` datasets; only rows whose date differs are written. The second statement is separate so that it sees a dataset made while the first waited for that dataset's job. Removing the setting clears the dates the same way. Rows that ended before migration 0029 are not backfilled: the first setting recomputes them.
4. **The lock.** The key is `hashtextextended('retentionSetting/' || tenant_id, 0)` for `pg_advisory_xact_lock`. A change takes it in the exclusive form before it reads the current setting. Every transaction that writes `finished_at` on `jobs` takes it in the shared form, **as a statement of its own** before the statement that reads the setting, in a transaction that states READ COMMITTED. A change therefore waits for the ends in progress and then recomputes them, and an end that starts during a change waits and reads what it committed.
5. **The order, against deadlocks.** The recomputation locks rows of ended jobs, so no transaction waits for the shared lock while it holds the row of a job whose committed row is already ended. The transaction that stores an agent's events (one extra statement per batch), the cancel and the `reconcile` end take the shared lock before they lock any job's row. The statements that end several jobs at once (the expiry pass, the retired-key sweep, the delivery queue's ends of an instruction too large to send or refused) do not know the tenants before they run: they end the rows, which were open, take the shared lock of each tenant returned, in the order of the tenants' IDs, and then write the dates in a second statement, all in one transaction.
6. **The audit row.** Each actual change or removal writes one `retentionSettingChanged` row in its transaction, with the kind, the months before and after and the numbers of jobs and datasets whose date changed. A request that leaves the setting as it is writes nothing.

## Consequences

- A change takes time in proportion to the tenant's ended jobs, inside the 5-second statement timeout. On one machine 200,000 ended jobs were recomputed in 3.4 to 4.3 seconds; a later measurement there with PostgreSQL's default settings took 4.3 to 9 seconds, slower after repeated changes. A tenant of that size or more therefore gets 503 and no change, every time. This is accepted for now.
- While a change runs, the ends of that tenant's jobs wait for it. One that waits longer than the lock timeout fails and is tried again: the agent sends its events again, a pass runs again at its next tick and a cancel answers 503. A pass that ends jobs of several tenants waits, and fails, as a whole.
- A transaction that writes `finished_at` on `jobs` must write `retain_until` with it and keep the order of item 5. A removal pass can rely on the date being there for every ended job of a tenant with a setting.

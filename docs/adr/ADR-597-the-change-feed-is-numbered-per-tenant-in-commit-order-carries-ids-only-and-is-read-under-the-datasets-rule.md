# ADR-597: The Change Feed Is Numbered per Tenant in Commit Order, Carries IDs Only and Is Read Under the Dataset's Rule

**Date:** 2026-12-29
**Status:** Accepted (item 5's kinds extended by ADR-599; item 9's client contract extended by ADR-598 with when the browser follows and what it does with a failed read and typed input)
**Affects:** design 4.3, 4.3.1, 4.4 and 6.8; `crates/server` (`change_feed`, `cursor`, `work_records`, `annotations`, `dataset_retention`, `job_retention` (through `remove_datasets`), `datasets`, `jobs`, `documents`), `db/migrations/0033_change_feed.sql`, `db/README.md`, `api/openapi.yaml`, `api/asyncapi.yaml`; extends ADR-590 item 1

## Context

Design 4.4 makes the server the source of truth and local storage a cache with an outgoing queue,
so a second session has to learn what changed. The schema has a `change_feed` table that nothing
wrote or read. A client that follows it from a cursor must miss no committed change, although the
writers run concurrently, on every server instance, and a number handed out by a sequence can
become visible after a higher one.

## Decision

1. **Numbering.** `change_feed_head (tenant_id, last_seq)` holds each tenant's last number. One
   statement raises it (an upsert that returns the number) and inserts the feed row under it, with
   `clock_timestamp()`. It is the writing transaction's last statement before COMMIT, so the row
   lock orders the tenant's writers by their commits and a number is never visible before a lower
   one. `change_feed.seq` loses its sequence default. The writers need READ COMMITTED, which they
   already state.
2. **Lock order.** The dataset `FOR KEY SHARE` (a creation) or the record `FOR UPDATE` (an item
   write), then the rows written (and, for a creation, the audit row), then the head row, then the commit. No record
   or annotation writer takes the retention-setting lock, and no removal takes the head row, so no
   cycle forms through it.
3. **Cursor.** Opaque text: the unpadded base64url of the JSON array `[1, n]`, the form of the
   document list's cursor, where `n` is the last number looked at in the session tenant's
   numbering. It is not signed; the tenant always comes from the session.
4. **Access.** Any signed-in operator, no role. A row is served only if the caller may read its
   dataset when the row is read, by the dataset's read rule (ADR-583 item 7, ADR-567). A row with
   no dataset, or whose dataset is gone, is served to no one.
5. **Kinds and payload.** IDs and an item's version only, never a value, reason, target, text,
   verdict, VIN or operator: `workRecordCreated` (`recordId`), `workRecordItemWritten`
   (`recordId`, `itemId`, `itemVersion`) and `annotationAdded` (`annotationId`), each with `kind`
   and `datasetId`. A client reads the dataset again for a kind it does not know.
6. **Page.** A page looks at most at the 500 rows after the cursor, in order, and applies the read
   rule to them afterwards, so it can be empty while the cursor moves on. There is no `limit`.
   `nextCursor` is always there: the last row looked at, or the cursor sent. Without a cursor the
   answer is no change and the head. A malformed cursor and an unknown or repeated parameter are
   400; a well-formed cursor beyond the head is 410 `CURSOR_GONE`. The head and the page are read
   in one statement. The answer is not cached.
7. **Removal.** `remove_datasets` deletes the feed rows of the datasets it removes in a statement
   of its own after the removal, which at READ COMMITTED sees the rows of the writers it waited
   for (as ADR-587 item 3 relies on). The removal adds no feed row.
8. **What writes nothing.** A repeat of a creation, an unchanged value and a refused write append
   nothing. A change that cannot be appended fails the write.
9. **The client's contract.** The feed says what to read again. A client takes the head first,
   then reads the data, then follows from that cursor; it is caught up when `nextCursor` equals
   the cursor it sent.

### Cases

| Case | Outcome |
|---|---|
| Two writers of a tenant at once | The second appends after the first has committed; numbers follow commits |
| A writer waits for its record's row | It holds no number; other writers of the tenant go on |
| A follower reads beside writers | It sees each committed change once, in order |
| Two tenants | Each numbers from 1; neither sees the other's |
| No cursor | No change, and the head |
| A cursor before the head | The changes after it that the caller reads |
| The cursor at the head | No change, and the same cursor |
| A cursor beyond the head | 410 `CURSOR_GONE` |
| A malformed cursor, an unknown or repeated parameter | 400 |
| 500 changes the caller does not read, then one it does | An empty page whose cursor moved 500, then the one |
| A reader off the agent's allow-list | No change; the cursor passes them |
| A reader with a scoped role or none, on the list | Served |
| A dataset removed by retention | Its rows go; no removal is announced |
| A repeat, an unchanged, stale or refused write | No row |
| The append or the commit fails | Nothing is written and no number is used |

## Consequences

- A tenant's record and annotation writes are serialized from the append to the commit. The
  statement is the last one, so the wait is that of one commit; a writer that waits past the
  5-second lock timeout fails with 503.
- Feed rows go with their dataset, which extends ADR-588 item 5. A client with a cache keeps what
  was removed until it reads the data again.
- The number in the cursor is visible to every signed-in operator of the tenant, so it shows how
  many changes the tenant has made, those of datasets they cannot read included.
- Rows are kept as long as their datasets. Pruning them by age needs a per-tenant floor below
  which the route answers 410, and the loss or restore of the head needs a way to tell a client
  its cursor is from another history; neither is built. Reading from a replica is not covered.

Rejected:

- A global sequence ordered by an advisory lock per tenant: the lock and the number are two
  objects doing what the head row does in one, and a number shared by every tenant would show one
  tenant, through its cursor, how busy the others are.
- A horizon from `pg_snapshot_xmin`, serving only rows older than every open transaction: any long
  transaction in the database, of any tenant, would stall every feed.
- A settle margin (serving rows older than some seconds): a slower commit is still skipped, and
  every change is delayed.
- A foreign key from `change_feed` to `datasets` with a cascade: the insert of an item write's
  change would lock the dataset row while the writer holds the record row, and a removal holds the
  dataset row while it waits for the record row, the deadlock ADR-585 item 5 avoids.
- A feed for a role, unfiltered: it would tell a reader of datasets they may not read.
- Values in the payload: the feed would be a second copy of vehicle data, to be redacted and
  retained like the first.
- A signed cursor: the cursor grants nothing, since the tenant comes from the session and every
  row is judged when it is read.

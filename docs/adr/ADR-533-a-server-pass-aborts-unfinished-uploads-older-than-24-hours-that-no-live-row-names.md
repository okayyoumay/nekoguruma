# ADR-533: A Server Pass Aborts Unfinished Uploads Older Than 24 Hours That No Live Row Names

**Date:** 2026-12-12
**Status:** Accepted (item 2 amended by ADR-590: a `removing` row does not protect its key)
**Affects:** design 14.3; `crates/server` (`uploads`, the server's task set), `crates/server/docs/ngr-server.md`; details ADR-493 item 8 and ADR-526's cleanup, uses ADR-492's listing

## Context

Several paths leave a multipart upload in the object server that nothing will complete. Begin
calls the store before it inserts its row (ADR-493 item 8), so a crash between the two, or an
insert whose commit lost its answer and in fact rolled back, leaves an upload no row names. A
replacement (ADR-526) and a begin that loses a race abort the upload they give up, but an abort
that fails leaves it. The store can list the unfinished uploads (key, upload ID, start time) and
abort those of a key (`delete`), but nothing called the listing, and the parts of every such
upload stayed in the bucket. A re-check of each lost commit was the other choice; it cannot
cover a crash, and it needs a bound of its own.

## Decision

1. **A cleanup pass runs inside the server**, as a task of the hub like the completion pass
   (ADR-493 item 29): once at the start, then every hour, and only when a store is configured.
   It ends at the stop. (The age rule, rather than a re-check of the lost commit: decision by
   the maintainer, 2026-12-11.)
2. **It aborts an upload that is older than 24 hours** by the start time the object server
   lists, **and whose key no live row names.** A key is named when a row of `artifacts`,
   `ir_documents` or `job_objects` holds it as its `storage_key`, except a `job_objects` row in
   state `failed`: such a row's upload is never used again (its routes answer `failed`), so it
   does not keep the upload. The rows are read after the listing, in short reads with no
   transaction open across a store call. (The 24-hour bound: decision by the maintainer,
   2026-12-11.)
   A key is aborted only when every upload listed for it is that old; a start time in the
   future (a skewed clock) counts as young.
3. **The abort is the store's `delete` of the key**, which takes the key's lock, so it cannot
   run beside a completion of the same key in this process; deleting what is already gone
   succeeds.
4. **The age protects a begin in flight.** A begin starts its store upload before it inserts
   the row, and the 24 hours are far longer than that window, so the pass never sees such an
   upload unnamed while it is still young.
5. **What the pass does is logged in counts only**: the uploads it aborted, the aborts that
   failed (each failure a warning with the store's error, after which the pass goes on), and
   the listing's `skipped` uploads, whose key or ID this store did not issue or whose time
   cannot be read and which it therefore never aborts. No key, upload ID or URL is logged.

## Consequences

- A cut, lost or given-up upload frees its parts within about 25 hours.
- An upload that some other writer of the bucket started, with a key this store does not issue,
  is only counted; removing it is the bucket's owner's affair.
- A `failed` row keeps its `storage_key` after its upload is aborted, as before.

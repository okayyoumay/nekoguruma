# ADR-526: Begin Replaces an Open Upload of Another Declaration

**Date:** 2026-12-07
**Status:** Accepted (items 1 and 3 hold below the cap of ADR-531: a job's generation starts at most 8 uploads of a kind)
**Affects:** design 5.2, 14.3; `crates/server` (`uploads.rs` begin), `api/openapi.yaml`, `db/README.md`; amends ADR-493 items 3, 15, 17 and 30 and ADR-508 item 3; the agent's side follows in a later change (ADR-495, ADR-504)

## Context

ADR-493 item 3 makes begin idempotent per job, generation and kind: a live row (any state but `failed`) with the same length and digest is answered, and one with another length or digest is a 409. An `open` upload could therefore never be given up. An object that changes after the first begin, for example a communication log the agent appended to, was refused for good: the agent's repeated begin met the 409 and nothing could free the slot, since only the completion task writes a row's state (item 6).

## Decision

1. **Begin replaces an `open` row of the same agent that holds another declaration.** The order is fixed: a store is configured (else 503, nothing written); a new store multipart upload begins (a failure is 503 or 500 as for any begin, nothing written); the old row is moved `open` to `failed` by its row ID in a transaction of its own, which commits before anything else is written; the new row is inserted (the existing insert, with its conflict and lost-commit handling); the old row's store upload is aborted last. The answer is 201 with the new upload ID. A failed abort, or a stored key that does not parse, leaves the answer as it is and logs a warning in words of its own, never a key; the upload waits for the cleanup of unfinished uploads.
2. **A `completing` row of the same agent and another declaration is a 503** (repeat later), with nothing written and no store call: the completion task owns the row. A `finished` row of another declaration and any row of another agent stay a 409, since a stored object is never replaced. The same declaration is answered from the row as before.
3. **One judgement for every read.** The first read, the re-read after a lost compare-and-set and the re-read after a lost insert are judged by one function: 200 for the same declaration, 409 only for a `finished` row of another declaration or another agent's row, 503 for everything else (an `open` row of another declaration found on a re-read, a `completing` row, no row). Only the first read replaces, so a request makes at most one compare-and-set, and the loser of two begins with different declarations is told to repeat (503), never a conflict.
4. **A communication log needs its request to be replaced.** For kind `commLog` a replacement requires a request row in state `requested`, `accepted` or `expired` for the caller's agent, job and generation (the check ADR-508 item 3 makes when no live row exists). It is made before the new store upload begins; otherwise the answer is 404, nothing is written and the old row stays `open`.
5. **Failures between the steps.** A compare-and-set that finds the row moved on (the completion took it first, or another begin replaced it) aborts the new upload and answers by the re-read's judgement. A compare-and-set whose commit answer is lost aborts the new upload only, leaves the old upload alone (the row may or may not be `failed`), warns and answers 503 or 500. An insert that fails after the compare-and-set was won aborts the new upload and answers 503 or 500; the slot is then empty and the repeated begin makes a row.
6. **The old upload's own calls** find a `failed` row: a part URL and a complete are 409 with state `failed`, a status is 200 with state `failed`, and none calls the store.
7. **The agent's side**, in the next change: it takes begin's 409 as the end of an entry only with a valid answer proof (ADR-504) and then abandons the ledger entry, a result's ledger copy going with the entry (ADR-495). Begin's 503 is retried like any 503.

## Consequences

- Begin now writes `failed` to a row. Completion is no longer the only writer of a row's state after `open`; ADR-493 items 17 and 30 (the begin writes only `open`, completion is the only writer) no longer hold for a replacement, and `db/README.md` says so. ADR-493 items 15 and 17's 409 for another declaration now holds only for a `finished` row or another agent's row.
- A replaced upload stays in the object server until the cleanup of unfinished uploads takes it, if its abort failed or the request ended before the abort.
- A `completing` row makes a begin of another declaration answer 503 until the task settles it.
- A communication log whose ledger entry the agent abandoned after a 409 is not asked for again: the server does not resend an `accepted` request, which ADR-508 leaves open.

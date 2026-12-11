# ADR-531: A Job's Generation Starts at Most 8 Uploads of a Kind

**Date:** 2026-12-11
**Status:** Accepted
**Affects:** design 14.3; `crates/server` (`uploads.rs` begin), `db/migrations/0019_job_objects_slot.sql`, `db/README.md`, `api/openapi.yaml`, `crates/agent` (`uploader::routes` docs, `docs/ngr-agent.md`); amends ADR-526 items 1 and 3

## Context

ADR-526 lets begin replace an `open` upload of the same agent that holds another declaration.
Each replacement starts a store multipart upload and leaves the old row `failed`, and rows are
kept for good. Nothing bounded how often that may happen, so an authenticated agent that
alternates two declarations grows `job_objects` and the object server's unfinished uploads
without limit. A replacement is needed for an object that changes after its first begin (a
communication log the agent appended to), which happens a few times at most for one job.

## Decision

1. **The cap is per job, ownership generation and kind: 8 uploads started.** Begin counts the
   slot's rows in every state (`open`, `completing`, `finished`, `failed`); the first upload and
   every replacement count, and so does an upload that failed in its completion. The cap is
   `uploads::MAX_UPLOADS`.
2. **Only a begin that would start an upload is judged by it**, after the job, the generation
   and a `commLog`'s request are judged (404 first): one with no live row, or one that would
   replace an `open` row (ADR-526 item 1). A begin answered from the live row (the same
   declaration, 200), a `completing` row (503) and the 409s of ADR-526 item 2 are answered as
   before, also at the cap.
3. **The begin over the cap is a 409** with a problem document of its own words, and starts
   nothing: no store call, no row written, and an `open` row it would have replaced stays
   `open`. It is judged in the same transaction as the live row, before the store is called.
   The answer is proved like begin's other 409s (ADR-504), and the agent takes it as the end of
   its ledger entry (ADR-495, ADR-526 item 7): the slot will never take another upload.
4. **Concurrency.** The count may miss a racing begin's insert, but only one begin wins the slot
   (the live index, or the first read of a replacement), so the slot's rows never pass the cap.
5. **An index over the slot** (`job_objects_slot`, migration 0019) serves the count; the partial
   index of migration 0013 covers only live rows.

## Consequences

- An agent can make at most 8 rows and 8 store uploads per job, generation and kind; a new
  generation of the job (a restart that changes ownership) has slots of its own.
- An object that changes more than 7 times after its first begin is not stored for that
  generation; the agent abandons the entry.
- ADR-526 item 1's replacement and item 3's judgement now hold only below the cap.
- A refusal does not abort anything; uploads already started stay with their rows and the
  cleanup of unfinished uploads.

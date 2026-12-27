# ADR-583: A Completed Job's Result Becomes a Dataset That Names Its Object

**Date:** 2026-12-26
**Status:** Accepted (item 8 complemented by ADR-584: work records and annotations go with their dataset; its empty `retain_until` is filled by ADR-587; item 8 amended by ADR-588: retention removes the dataset by its own date, before the result object)
**Affects:** design 4.3 and 4.5; `crates/server` (`datasets`, `uploads`, `agent_events`, `job_results`, `jobs`), `db/migrations/0025_dataset_ingest.sql`, `db/README.md`, `api/openapi.yaml`; amends ADR-557 item 2; extends ADR-493 items 19 and 20 and ADR-571

## Context

A job's `result` object is uploaded apart from the job's state reports (ADR-493), so its upload
may finish before the job ends or after, and a job that fails may have none. The server served
the bytes (ADR-571) and nothing else, so no acquired data existed for a record template, a work
record or an annotation to refer to. The result of a procedure run is the final state of the run
(`VmState` as JSON, at most 64 MiB). It is not a time series, so the time-window chunks of
ADR-236 do not fit it.

## Decision

1. **A `procedure` dataset, one per job, that names the result object.** `datasets.kind` gains
   `procedure`, unique on `(tenant_id, job_id)` for that kind only, so that the same job can also
   have time-series datasets (ADR-236). It has one chunk, `seq` 0, of the format `vmstate/1`,
   whose storage key, digest and size are the result object's. No value is copied.
2. **It is made when both have happened: the job ended `completed` and its result's upload
   finished.** The result is the one of the generation the job's stored instruction names
   (ADR-571 item 3). The transaction that completes the job and the one that makes the upload's
   row `finished` both run one settlement, each in READ COMMITTED with the job's row locked
   `FOR UPDATE` first, so that the second of the two finds both and is the only one to write.
   No other end of a job (`failed`, `preconditionFailed`, `cancelled`, `expired`, an
   on-site-recovery end) makes a dataset or a mark; a later `completed` report that replaces
   such an end does. A report after `completed` is ignored (ADR-481), so a dataset is never
   withdrawn.
3. **The result is judged at its completion, outside every transaction.** After the store has
   completed the upload, the server reads the object back, checks its length and SHA-256 against
   the row, and judges it: `schema_version` first, which must be the build's, then the whole
   state. The verdict (`ok`, `malformed`, `unknownSchemaVersion`) is written on the object's row
   in the write that makes it `finished`. A read that fails or a digest that differs writes
   nothing: the row stays `completing` and the completion pass retries (ADR-493 item 29). One
   result is judged at a time, which bounds the memory it takes. A communication log, an
   identification job's report and a result over 64 MiB are not judged.
4. **A result that is no state of this build is not ingested, and the job says so.** A completed
   job whose finished result has another verdict than `ok` gets `jobs.dataset_error` with that
   verdict and no dataset. The bytes stay readable as the job's result.
5. **The settlement never fails the agent's events for good.** A stored instruction that does not
   decode makes it write nothing and log after the commit; a statement of the settlement that
   fails for another reason fails its transaction like any other, so a half-made dataset is
   never committed.
6. **Metadata the server knows, and no more.** `vin` is the job's; `ir_digest` is set only for a
   job of exactly one IR document; `agent_version` stays empty (the last version an agent
   reported need not be the one that ran the job), as do the other columns of design 4.5.
   `captured_at` and the chunk's times are the server's time of the job's end.
7. **`GET /api/v1/datasets/{datasetId}`** is read under the job's rule (ADR-567), with the same
   404 for every dataset the caller may not read, and answers the metadata with `values`, the
   result's JSON as uploaded. It verifies the object as the result route does and shares that
   route's read slots. The `Job` document carries `datasetId` or `datasetError`.
8. **A dataset follows its job result's retention (amends ADR-557 item 2).** The step that removes
   a job's `result` object, by retention or by VIN deletion, also removes the dataset's row and
   its chunk rows and clears `jobs.dataset_id`, in that step. `datasets.retain_until` is written
   empty until a retention setting exists.

## Consequences

- One object is named by two rows, the upload's and the chunk's; they are removed together
  (item 8), and a pass that removes objects must not treat either row alone as the owner.
- A job's row changes after its end, when its result finishes later.
- The schema version must match exactly, and a result is judged once: after a server update, a
  result of the older version that arrives late stays `unknownSchemaVersion`.
- A result finished before migration 0025 has no verdict and is never ingested.
- A `completed` job with neither a dataset nor an error may still get a result, or never will,
  and the server cannot tell which.
- The times are the server's. The device's time of the end stays in the job's events.
- This ADR does not decide what happens to work records and annotations of a dataset that
  retention removes; that belongs to the design of those records.
- The complete request of a `result` reads the object a second time (the store's read-back read
  it once), one judgement at a time per server, so a large result takes longer to complete. A
  completion that outlasts `COMPLETE_WAIT` answers 202, and the agent follows it through the
  status route.

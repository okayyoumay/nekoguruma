# ADR-571: A Job's Result Is the Current Generation's Uploaded Object, Read Under the Job's Rule and Verified Before It Is Sent

**Date:** 2026-12-25
**Status:** Accepted (extended by ADR-583: the result also becomes a dataset; the rejection of hashing while streaming holds for results, and ADR-601 streams communication logs)
**Affects:** design 6.8; `api/openapi.yaml` (`GET /v1/jobs/{jobId}/result`, the upload begin); revises ADR-493 item 3; `crates/server` (`job_results`, `jobs`, `uploads`), `crates/server/docs/ngr-server.md`

## Context

The Web UI has to show what an acquisition job acquired. The agent uploads a job's result as the
`result` object (design 5.2, ADR-493), and nothing takes that object into the `datasets` table,
so no route could answer it. A dataset's shape and its ingest are not designed.

## Decision

The maintainer decided on 2026-12-25 items 1 and 2.

1. **The answer is the uploaded object, as it is.** `GET /v1/jobs/{jobId}/result` answers the
   bytes of the job's `result` object as `application/json`. The server does not parse them.
2. **Who reads it** is who reads the job (ADR-567). Every other case is the job read's 404.
3. **Which object.** The `finished` `result` row of the ownership generation that the job's stored
   instruction names; there is at most one that is not `failed`. An object of another generation
   is not the job's result. The job's state plays no part, as for the download route (ADR-497).
4. **No result** (no upload, one still open or being completed, a failed one) is 404 with the code
   `RESULT_NOT_AVAILABLE`, judged after item 2, so the code tells nothing to a caller who cannot
   read the job.
5. **Verified whole, then sent.** The server reads the object into memory and compares its length
   and SHA-256 with the row before the first byte of the answer. A mismatch is 500 and the cause
   goes to the log.
   An object the store does not hold is 500 too, not the 503 of a store that fails: the row says
   it is finished, so asking again finds nothing.
6. **Bounds.** A `result` is at most 64 MiB, the largest the agent's upload ledger takes: the
   upload begin refuses a longer declaration with the 413 of an object over its limit, and a row
   that records more is 500 and is not read. A communication log keeps ADR-493's 4 GiB. At most two results are held in memory at once, each from the store read until the
   answer's bytes are dropped; one more request is 503 with `Retry-After`.
7. **The bytes are not trusted as a page.** The answer carries
   `Content-Security-Policy: default-src 'none'; sandbox`, beside the `nosniff` of every answer.
8. **No `ETag`.** The answer is `no-store`, so a validator would have no cache to serve.

Alternatives rejected:

- **Hashing while streaming.** The status and headers are sent before the last byte is hashed, so
  a mismatch could only break the connection, after the client had the bytes.
- **A presigned URL to the object server**, as the agent's downloads get. The browser would have to
  trust the object server's self-signed certificate (ADR-505), and the server could verify nothing.
- **Trusting the completion's read-back** (ADR-492) and streaming without a check. A later change of
  the stored object would reach the operator unnoticed.
- **Waiting for dataset ingest.** It is a design of its own, and the UI needs the result before it.

## Consequences

- A `completed` job can answer `RESULT_NOT_AVAILABLE` until the agent's upload finishes, which a
  client handles by asking again.
- The shipped agent never declares a result over the bound. One that did would pass the entry
  over and try it again at its back-off's pace, as for any 413 of begin (ADR-495); it would not
  abandon it, which it does only for a proved 409.
- A result costs its size in server memory while it is sent. A client that receives it slowly
  keeps one of the two reads for as long as its connection lasts.
- The answer is the agent's run format, not a dataset. A reader of it depends on that format until
  datasets are served.

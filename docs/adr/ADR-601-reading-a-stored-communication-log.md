# ADR-601: A Stored Communication Log Is Read per Generation Under the Job's Rule and Streamed, Broken Off Before Its Last Piece If It Is Not What Was Uploaded

**Date:** 2026-12-30
**Status:** Accepted
**Affects:** design 8.11; `api/openapi.yaml` (`GET /v1/jobs/{jobId}/comm-logs` and `.../{generation}`); `crates/server` (`comm_logs`, `uploads`, `job_results`, `storage`), `crates/server/docs/ngr-server.md`; `web/`

## Context

An operator's request gets a job's communication log stored as the job's `commLog` object of one
ownership generation (ADR-508), but no route returns it, so the browser cannot show it. A log is
up to 4 GiB (ADR-493), far over the 64 MiB that a result is read whole and verified at before the
first byte of the answer (ADR-571).

## Decision

1. **Two routes.** `GET /v1/jobs/{jobId}/comm-logs` lists, in generation order, every ownership
   generation that has a request row or a stored log: the generation, the request's state (absent
   without a request) and, once stored, the size and SHA-256.
   `GET /v1/jobs/{jobId}/comm-logs/{generation}` answers that generation's log.
2. **Who reads them** is who reads the job (ADR-567, decided by the maintainer), as for the result
   (ADR-571): every other case is the job read's 404. Asking for a log keeps ADR-508's narrower
   rule. A generation without a finished log is 404 `COMM_LOG_NOT_AVAILABLE`, judged after the
   job, so the code tells nothing to a caller who cannot read the job. The generation is named in
   one way only, as the job's ID is: a decimal number with a leading zero or a sign is a
   generation without a log. A path segment that does not decode as UTF-8 text is the job read's
   404, as on the other job routes.
3. **The body is streamed.** It is `application/x-ndjson`, an attachment named
   `<jobId>.g<generation>.commlog.jsonl`, with the result route's `Content-Security-Policy`,
   `no-store` and the recorded size as `Content-Length`. A store that announces another length
   for the object is 500 before the answer. Otherwise the server reads the object in pieces and
   hashes them on the way, holding one piece back. The last piece goes out only when the object
   has ended with the recorded length and SHA-256. If it ends early, runs long, differs or cannot
   be read, the body ends with an error: the client receives fewer bytes than the length says,
   which every HTTP client treats as a failed transfer, and the server logs the cause. An empty
   log has nothing to hold back, so it is verified before the answer.
4. **Two logs at once**, one more is 503 with `Retry-After`. The slots are separate from the
   results' (ADR-571 item 6): a log's slot is held for as long as a large download takes, which
   must not stop operators reading results and datasets. A read holds no more than two pieces in
   memory.
5. **The store's idle timeout measures the wait for the store.** A reader that takes pieces as
   slowly as its client accepts them is not the object server stalling.
6. **The browser** asks for a log through the existing request routes, showing the scope first
   (ADR-455), and reads the list again while a log is on its way (the poller of ADR-573). "Open"
   reads the body as a stream, shows the first 5,000 lines as a table of text and cancels the
   rest; "Download" is a plain link to the route, so the whole log is never in the page's memory.

Alternatives rejected:

- **A route for the latest generation's log only.** A log of an earlier generation, which holds
  what an earlier holder of the job did, could not be read at all.
- **Verifying the whole object before sending, under a size cap.** It takes memory by the log's
  size or a second read of the object, and a cap would leave stored logs that nobody can read.
- **A presigned URL to the object server.** As for results (ADR-571): the browser would have to
  trust the object server's self-signed certificate (ADR-505), and the server could verify
  nothing.
- **Download only.** The operator would need another program to see what happened on the bus.

## Consequences

- The status is 200 before the object's content has been judged; only its announced length is
  checked before it. A client that does not compare the bytes
  it received with `Content-Length` can take a damaged log for a shorter one.
- The viewer's lines, and any part of a download read before its end, have not been verified. A
  viewer that shows a truncated log never reaches the check, and says so.
- A client that receives slowly, or not at all, keeps one of the two slots for as long as its
  connection lasts, as a slow reader of a result does.
- The browser reads the log's entries by their field names (design 8.11). A field it does not
  know is only in the download.

# ADR-581: A Completion Answered `InternalError` Is Tried Twice More

**Date:** 2026-12-26
**Status:** Accepted
**Affects:** `crates/server` (`storage/s3`), `crates/server/docs/ngr-server.md`; revises ADR-492 item 8 (no retry)

## Context

ADR-492 item 8 has the S3 store retry no request: an answer the store does not accept is the
error, and the caller decides. On the Windows CI runner the bundled RustFS (1.0.6 and 1.1.0)
now and then answers a CompleteMultipartUpload with a 500 `InternalError`. Its per-drive report
(`RUSTFS_ISSUE3031_DIAG_ENABLE`, ADR-561) shows the completion's move of the upload's data into
the bucket failing with Windows error 32, a sharing violation: another handle held the file for
a moment. A re-run passes. The failure reaches every caller of `complete`: the document route
answers 503, the upload completion answers that the store is unavailable, and the server tests
that store anything fail on Windows about once a day. A Windows deployment of the server with
the bundled RustFS meets the same failure, an empty upload of the agent included.

The cause is inside RustFS and is not fixed by 1.1.0. Until it is, the maintainer chose
(2026-12-26) to let the store repeat the completion briefly rather than retry tests in CI,
which `.config/nextest.toml` and the repository's test rules forbid, and rather than wait for an
upstream fix alone.

`complete` is already safe to call again (ADR-492): it lists the parts, a listing that finds the
upload gone checks that the object exists, and the read-back compares the length and SHA-256
before it answers. So a repeat cannot accept an object the caller did not send.

## Decision

1. **What is repeated.** When the CompleteMultipartUpload request is answered with status 500
   and the error code `InternalError` (the code ADR-563 keeps), `complete` runs again from its
   listing of the parts, under the key's lock it already holds. Any other answer (another
   status, another code, no code, a 200 whose body reports an error) and any failure of another
   step is the error at once, as before.
2. **How often.** At most three attempts in all, with a pause of 100 ms before the second and
   400 ms before the third (`Tuning::complete_retry_delays`; tests shorten them). The failures
   seen took 48 to 250 ms from the request; the pauses keep the whole call well inside a
   caller's wait. The third such answer is the error.
3. **On every platform.** The rule does not branch on the operating system: the answer is the
   object server's, and a repeat is harmless where it does not occur.
4. **Visible, within a bound.** A repeat logs a warning, "the object store retries a
   completion", with the error's text (the operation, the status, the code and the request ID,
   ADR-563), at most once a minute per store (the gate of the other completion warnings, ADR-493
   item 29, sits above the store and does not cover it). A store that meets its first repeat
   logs it, so a CI test's output shows the occurrence and its request ID matches RustFS's own
   lines; a completion that still fails is logged by its caller as before.

## Consequences

- A store fails only when all three attempts meet the object server's passing failure; a repeat
  that succeeds leaves only its warning.
- This works around the failure inside RustFS; it does not remove it.
- The pause comes before the repeat's listing, so the repeated completion follows a fresh
  ListParts as closely as the first did. If the conflicting handle is RustFS's own from that
  listing, a pause between the listing and the completion is the next change to try.
- A completion that the object server fails for good takes up to about 0.5 s longer before its
  error.
- Any other request the store sends, and every other answer of a completion, is still not
  retried (ADR-492 item 8).

# ADR-561: The Server's Tests Run the Real Object Server at `debug`

**Date:** 2026-12-22
**Status:** Accepted (at `debug` the object server also gets `RUSTFS_ISSUE3031_DIAG_ENABLE=true`, so a failed commit's drive errors are logged; maintainer's decision, 2026-12-23)
**Affects:** `crates/server` (`config`, `tests/postgres/object_server_rustfs.rs`, `storage.rs`, `uploads.rs`), `crates/server/docs/ngr-server.md`; supersedes ADR-555 item 2 and revises its item 1; adds a level to ADR-551 item 1

## Context

ADR-555 had the server's tests run the real object server at `info`, and left a `debug` level for
`object_server.log` until a failure at `info` still showed no reason. The completion of a
multipart upload then failed again in `core-windows` with status 500 (the fifth to eighth
occurrence of that failure). RustFS logged its `InternalError` answer and its request log, and no
line saying why.

## Decision

1. **`object_server.log` takes `debug`** besides `error`, `warn` and `info`. It stays a key that
   only a debug build takes (ADR-551 item 2).
2. **The tests ask for `debug`** (`Real::new`); a release build of the tests leaves the key out.
3. **A test that asserts the log holds no object key, upload ID, URL or presigned query asks
   for `info`** (`Real::at_info`): the
   two-part upload's check that no presigned query is logged, and the upload routes' check that no
   key, upload ID or URL is. At `debug` RustFS's own request lines name them, so those assertions
   are about the server's lines only at a level where RustFS writes no request line for a success.
4. **`trace` is not added.** It was tried for this: several times the volume of `debug`, mostly
   storage internals.

## Consequences

Measured with RustFS 1.0.6 on Linux:

- At `debug` RustFS logs each request and steps of a multipart upload, among them the completion's
  check of each part. Whether it logs the cause of a completion's 500 on Windows is not known
  until the next failure.
- One test against the real object server writes about 400 to 550 lines (270 to 370 KB), against
  about 100 lines (50 KB) at `info`. A whole run of the server's `postgres` tests forwards about
  27 000 lines (17 MB), against 6 000 (3 MB). No slowdown showed beyond the variation between
  runs.
- The lines hold object keys, upload IDs, the access key (an identifier) and presigned queries.
  RustFS itself writes each query's signature as `redacted`, its `access_key` fields come masked,
  and no line held the secret key or an `Authorization` header. The keys and upload IDs belong to
  a test's own throwaway object server, and a release build refuses the key (ADR-551).
- A debug server given `log = "debug"` writes the same into its log.
- The forwarder's cut at 1024 characters applies to these lines too, and RustFS's lines at `debug`
  can be longer, so the end of a line can be lost.

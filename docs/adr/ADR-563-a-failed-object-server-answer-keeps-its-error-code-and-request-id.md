# ADR-563: A Failed Object-Server Answer Keeps Its Error Code and Request ID

**Date:** 2026-12-23
**Status:** Accepted
**Affects:** `crates/server` (`storage`, `storage/s3`), `crates/server/docs/ngr-server.md`;
revises ADR-492 items 9 and 10

## Context

The pinned RustFS has repeatedly answered 500 to CompleteMultipartUpload on Windows, in CI only.
Its log has given no reason at `warn`, `info` or `debug`: the lines for the request end in an
`InternalError` answer with nothing saying why.

ADR-492 item 9 kept every word the object server sent out of errors and logs, since its messages
repeat keys. The server's warning therefore named only the operation and the status, and could be
matched with a line of the object server's log by time alone, among the lines of requests running
at the same moment. RustFS 1.0.6 names each request: its answers carry `x-amz-request-id`, and its
log lines carry the same value as `request_id`.

## Decision

1. `StoreError::Server` keeps two optional values from the answer, and nothing else the object
   server sent:
   - the `Code` of an error body (the root element is `Error`), if it is 1 to 64 ASCII letters;
   - the `x-amz-request-id` header, if it is 1 to 64 ASCII letters, digits and `-`.
2. A value that is absent or has another form is dropped, not cut or escaped. The form keeps out
   free text, a URL and a path. It cannot tell a request ID from a key or a secret written in the
   same characters: an object key is a UUID like RustFS's request IDs, and a SigV4 signature and
   the store's access and secret keys are hex, so each would pass as a request ID. What keeps a
   key out of that header is who writes it: the object server is the server's own bundled child
   (ADR-491), reached over loopback under a pinned certificate (ADR-505). It already holds every
   key and could log them itself, so keeping the header exposes nothing beyond the trust already
   placed in that child. The code is letters only, which no UUID written with hyphens fits, and a
   hex value only when it has no digit.
3. The S3 store fills both on every `Server` error that one answer caused, a 200 that reports a
   failure or cannot be read included. A HEAD answer and a success body that is no error body have
   no code. A listing that never ends is no single answer's fault and carries neither.
4. The error's text shows what is present, after the status and the operation, so every warning
   that already logs the error carries them.
5. The message, the resource, the key, the upload ID, the URL and the rest of the body stay out of
   errors and logs, as ADR-492 item 9 has it. `Refused`, `Io` and `Untrusted` errors are as before.

## Rejected

- **Keeping the message text.** An S3 message is free text that may repeat a key or a resource
  path, which no check of its characters can rule out. The code gives the class of the failure,
  and the object server's own log holds the rest under the request ID.
- **Retrying the completion.** A retry would hide a fault whose cause is not known, and ADR-492
  item 8 has the store retry no request. A caller can already repeat `complete`.
- **Dropping a request ID equal to the operation's key.** It catches one value of one child that
  holds all of them, so it gains nothing against that child.
- **Logging the whole body at `debug`.** It puts the server's text in the log after all, and a
  level that is off by default would not be on when the failure comes.

## Consequences

- A warning about a failed answer can be matched with the object server's log lines for the same
  request. It does not say why the request failed.
- How much can be matched depends on the object server's log level. RustFS 1.0.6 puts the request
  ID on its request-completed line for a 500 at every level, its default included, but its error
  line that holds the answer carries the ID only when it logs at `debug` (the tests run it there,
  ADR-561).
- The store now trusts the object server for up to 64 letters of code and 64 characters of request
  ID in its error text.
- A read of an object that is answered with an unexpected status now reads the error body, within
  the error bound and the control timeout, before it fails.
- An error answer whose body cannot be read in full fails as an `Io` error on the other requests,
  and keeps neither value.

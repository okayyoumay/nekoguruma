# ADR-555: The Server's Tests Run the Real Object Server at `info`

**Date:** 2026-12-21
**Status:** Accepted (item 2 superseded by ADR-561, which also raises item 1's level to `debug`)
**Affects:** `crates/server/tests/postgres/object_server_rustfs.rs` (`Real`), `crates/server/docs/ngr-server.md`; refines ADR-551 item 3

## Context

ADR-551 let a debug build ask the bundled object server for its log, and had the server's tests
against the real object server ask for `warn`, so that a failing test shows why RustFS answered
500 to the completion of a multipart upload on Windows. The next such failure in `core-windows`
showed, at `warn`, only RustFS's 500 answer to the completion and its request log, with no error
of RustFS's own. The store keeps no text of the object server's answer (ADR-492 item 9), so the
reason can only come from RustFS's log or from a reproduction on Windows.

The maintainer chose to keep ADR-492 item 9 and look further through the log: a lower level
first, `info`, and a `debug` level for the key only if `info` still shows no reason (the key's
levels are `error`, `warn` and `info`).

## Decision

1. **The tests ask for `info`.** `Real` sets `log = info` in a debug build of the tests; a
   release build still leaves the key out, since it refuses the key (ADR-551 item 2). Everything
   else in ADR-551 item 3 stands: the lines reach the test runner's output capture through the
   one process-wide subscriber, and only a failing test's output is shown.
2. **No `debug` level yet.** The key keeps its three levels. A `debug` level is added only if a
   failure at `info` still shows no reason.

## Consequences

- A failing test's output holds more of RustFS's own lines. Locally (RustFS 1.0.6 on Linux) the
  `info` lines came from its startup, its scanner, heal and capacity tasks and its shutdown,
  about a hundred per start and stop. None was for a request or a multipart step, which it logged
  only at `warn` and above. On Windows the server ends the child without a clean shutdown, so
  RustFS's shutdown lines do not appear there. Whether RustFS logs more at `info` when a
  completion fails is not known until the next failure.
- The forwarded lines also go into the test process's shared log buffer, which grows by a few
  megabytes over a whole run under `cargo test`. The tests that look into that buffer or into a
  capture for secrets, tokens or upload IDs found none of them in these lines.

# ADR-537: The Server Reads and Discards for a Bounded Time Before It Drops an HTTP Connection

**Date:** 2026-12-14
**Status:** Accepted
**Affects:** `crates/server/src/lib.rs` (`serve_connection`, `linger`),
`crates/server/docs/ngr-server.md`, `crates/ngr-server-harness/src/http.rs`,
`crates/server/tests/postgres/redeem.rs`, `crates/server/tests/postgres/serving.rs`; extends
ADR-468 item 5

## Context

Several routes answer before they have read the request body: a declared `Content-Length` over
the route's limit is a 413 before any byte is read, and every refusal up to the body (the guard,
the session layer, the method) leaves the body unread. hyper writes such an answer with
`Connection: close`, flushes it, reads at most one more buffer of the body, shuts its write side
and ends; the accept loop's task then dropped the socket at once.

`redeem::a_declared_length_over_the_limit_is_answered_413_before_the_body_is_read` sometimes read
no answer at all on the Windows runner. A probe run there settled why. Of 2000 connections that
sent a 64 KiB body, 7 read nothing and the read failed with `ConnectionAborted`; with a body that
fits one loopback segment (about 35 KiB still unread at the drop) none of 1000 did; with Nagle
off 5 of 1000 did; and with the last 200 bytes sent 100 ms after the rest, so that they reach a
socket the server has dropped, all 30 did. On Linux every variant kept the answer. Closing with
unread input is therefore not the cause; request bytes that reach a dropped socket are. The
Windows stack aborts that connection and discards the answer still waiting in the client's
receive buffer. RFC 9112 section 9.6 describes the same hazard and the staged close that avoids
it.

## Decision

1. **A connection that ends without an upgrade lingers.** When hyper's connection future
   resolves, with or without an error, `serve_connection` takes the socket back with
   `UpgradeableConnection::into_parts()`, shuts its write side (hyper has done so already on a
   clean end; on an error the shut is the first) and reads and discards until the peer closes, a
   read fails, 5 seconds have passed or the stop signal is set. Only then is the socket dropped.
   An upgraded connection has no parts and its socket stays the hub's (ADR-468).
2. **Early answers stay early.** A declared length over the limit is still answered before any
   byte is read; the lingering comes after the answer, so it adds nothing to the time a client
   waits for it. The peer sees the end of the answer at the shut, not at the drop.
3. **The bound is 5 seconds**, the bound of the request body (`register::BODY_TIMEOUT`) and of
   the control channel's drain and linger (ADR-468 item 8). It is measured from the end of the
   connection, not from the last byte read, so a peer that keeps sending cannot extend it.
4. **A stop cuts the lingering.** The task watches the same stop signal as the connection; once
   it is set, the lingering ends at once and the stop does not wait for the bound. The task stays
   in the accept loop's set, so the grace period and the abort at its end apply unchanged
   (ADR-468 item 5).
5. **Errors linger too.** A connection that ended with an error (hyper's own 400 or 431, a header
   read timeout) lingers like a clean one: an answer hyper wrote before the error has the same
   exposure, and one it did not write loses nothing by the wait.

## Consequences

- A client that keeps sending after an early answer reads the answer on every platform, as long
  as it stops within the bound. One that is still sending after it can still see the connection
  aborted.
- A client that never closes its side holds one task and one socket for at most 5 seconds after
  its connection ended; the bound is per connection, so it adds to the accept loop's open sockets
  under a flood rather than to the request rate.
- Discarded bytes are read at the peer's rate for up to 5 seconds; there is no byte cap.
- An answer given while the server stops is not protected: the stop ends the lingering at once.
- The harness's `exchange_with_late_tail` sends a request's last bytes after the server has
  answered, and the redeem and serving tests check that the late write succeeds, that the server
  stops reading after the bound and that a stop does not wait for it.

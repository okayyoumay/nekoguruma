# ADR-551: A Debug Build May Ask the Object Server for Its Log, So a Failing Test Shows It

**Date:** 2026-12-19
**Status:** Accepted (item 1 takes `debug` too, and item 3's level for the tests is `debug`, since ADR-561)
**Affects:** `crates/server` (`config`, `object_server`, `tests/postgres/object_server_rustfs.rs`), `crates/server/docs/ngr-server.md`; refines ADR-491 and ADR-492 item 9

## Context

The server forwards what the bundled object server writes to its standard output and error into
its own log (ADR-491). At its default settings RustFS 1.0.6 writes only some of its errors
there (seen: a request it could not prepare, a 503 answer, each with its error code or the
request's path, without query, object key or upload ID), and nothing at a lower level. The object store keeps no text of the object server's answer either
(ADR-492 item 9: no server message goes into an error or a log line, since those messages repeat
keys and upload IDs).

On the Windows runner the real object server has answered a request with status 500, or a store
with 503, in the server's database tests, and nothing recorded why. RustFS writes its own log
lines of a level and above, one JSON object a line, to its standard output when
`RUSTFS_OBS_LOGGER_LEVEL` names that level (`RUSTFS_OBS_LOG_STDOUT_ENABLED` changes nothing
there, seen with and without it). The server starts the child with a cleared
environment, so a test cannot set those itself.

## Decision

1. **`object_server.log`** is an optional key of the `[object_server]` table, one of `error`,
   `warn` and `info`. With a level, the server starts the object server with
   `RUSTFS_OBS_LOGGER_LEVEL=<level>`. The forwarder of
   ADR-491 then logs those lines like any other output: target `object_server`, at most 1024
   characters, control characters replaced, the secret key redacted. Without the key nothing
   changes.
2. **Only a debug build takes it.** Those lines name buckets, object keys and upload IDs, and an
   upload ID is a bearer for its upload, which is why ADR-492 item 9 keeps the object server's
   messages out of the log. A release build refuses the key, both when it loads the file and
   when `ObjectServer::start` gets a configuration built in code. This is ADR-492 item 9's one
   exception, for builds that are not deployed. (Decision by the maintainer, 2026-12-19: a
   configuration key that debug builds only honour.)
3. **The server's tests that run the real object server ask for `warn`** (`Real` in
   `tests/postgres/object_server_rustfs.rs`). The test process's one process-wide subscriber
   (`support::process_log`, which the tests that need a process-wide capture share) writes the
   forwarded lines through the test runner's output capture, which shows them for a failing
   test; a test that sets its own subscriber on its thread finds them in that one instead. A
   release build of the tests leaves the key out. The tests that run the server
   binary use the fake object server, which has no log; `ngr-server-harness`'s configuration
   leaves the key out, since other crates' checks may run a release server.

## Consequences

- A failing test against the real object server now shows the object server's warnings and
  errors, which is what a cause of its 500 needs. A passing test's output is not shown.
- A debug server given the key can write object keys and upload IDs into its log; a deployment runs a release build,
  which refuses it.
- The level names are RustFS 1.0.6's. A RustFS update that renames them or the variable
  silences the key without an error; the test that checks the forwarding then fails, since it
  looks for info lines, which RustFS writes only when asked.

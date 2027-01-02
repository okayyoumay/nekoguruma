# `ngr-server`

The server (design 3.2, 12, 13). `crates/server` is a library plus the binary `ngr-server`. This
build serves the local deployment profile (design 13) only: it listens on loopback, uses
PostgreSQL through sqlx and serves the health probe, the redemption of registration codes, the
agent's connection proof and control channel, the local users' login and the creation and reading of jobs. The rules of the listener and the
request guard are in ADR-456; the database, the migrations and the test database are in ADR-458;
the job instruction key is in ADR-462; registration codes and their command are in ADR-463 and
ADR-465; local users, their command and the operator session are in ADR-469; job creation is in
ADR-477; the bundled object server, which the server starts as its child, is in ADR-491; the
object store, a bucket on that server, is in ADR-492 (ADR-474's local-file store is the test
store).

## Running

```sh
ngr-server --config <file>
ngr-server registration-code --config <file> --owner <subject> --name <display name> \
    --agent-key <64 hex digits> [--ttl-minutes <1-60>]
ngr-server user add --config <file> --username <name> --name <display name> [--role <role>]...
ngr-server user set-password --config <file> --username <name>
ngr-server user disable --config <file> --username <name>
```

The first form serves; `--config` is required there. There is no default path, no search and no
environment variable. The second issues a registration code ("Issuing a registration code"
below); `registration-code` is a subcommand only as the first argument, so
`ngr-server --config registration-code` still serves, with a configuration file of that name.
The `user` forms manage local users ("Local users" below), with the same rule for `user`.
Exit codes: 0 after a graceful stop, an issued code or a user change, 1 when the configuration is refused or the
server cannot start or run (including a database that cannot be reached or migrated and an
instruction key, an object server or an object store bucket that is refused, and an object server
that ends before a stop signal), or when a code cannot be issued or a user changed, 2 for a
usage error (for `user add` and `set-password`, also a terminal on standard input).

## Configuration

One TOML file; every table refuses unknown keys, so a misspelt key is an error and not a silent
default.

```toml
profile = "local"            # the only value this build accepts; the default

[http]
port = 8080                  # 1-65535, default 8080
shutdown_grace_secs = 30     # default 30, at most 300

[database]                   # required
url = "postgres://ngr:<password>@127.0.0.1:5432/nekoguruma"
connect_timeout_secs = 10    # default 10, 1-300

[instruction_key]            # required
path = "/etc/nekoguruma-server/instruction.key"   # absolute; Windows: use a TOML literal string

[object_server]              # required in a file
binary = "/opt/nekoguruma/rustfs"          # absolute; what scripts/fetch-rustfs.sh prints
data_dir = "/var/lib/nekoguruma-server/object-server"   # absolute; created when absent
credentials_dir = "/etc/nekoguruma-server/object-server"   # absolute; must exist; not the key's directory
port = 8081                  # default: http.port + 1
bucket = "nekoguruma"        # default; the object store's bucket
# log = "warn"              # debug builds only: error, warn, info or debug

[ui]                         # optional; without it the server serves no UI
dir = "/opt/nekoguruma/ui"   # absolute; holds index.html
```

- The `[database]` table is required, and the file holds the database password: make it readable
  by the service account only. The URL must be `postgres://user:password@host[:port]/database`
  (`postgresql://` also works) with a password and no query string or fragment; it is checked
  when the file is loaded. A parameter is refused because sqlx logs the value of one it does not
  know, and the required parts keep sqlx from filling them from `PGHOST`, `PGUSER`,
  `PGPASSWORD`, `PGDATABASE`, `PGPORT` or `~/.pgpass`. One exception: sqlx reads `PGOPTIONS` and
  cannot be told not to, so that variable still applies if it is set for the service. It is never logged, and its `Debug` output is empty. An invalid
  one is reported with fixed text. The server has no TLS to the database yet (ADR-458).
- The `[instruction_key]` table is required: `path` is an absolute path to the PKCS#8 file of the
  key that signs job instructions (design 11.1, ADR-462). There is no default path, no search and
  no environment variable. The table holds a path, never key material. The directory must exist,
  belong to the server's account (or, on Unix, to root) and, on Unix, not be writable by group or
  others; the server
  creates only the file. Put it beside the configuration, not in the database's data directory,
  and not in a directory that a backup of the database covers.
- The `[object_server]` table is required in a file (a `Config` built in code may leave it out and
  then starts no child): `binary`, `data_dir` and `credentials_dir` are absolute paths, with no
  search of `PATH` ("The object server" below, ADR-491). `port` is the object server's loopback
  port; the default is `http.port` plus one, and 0, the server's own port and an overflow of the
  default (`http.port` 65535) are refused. There is no address, bind, access-key or secret-key key
  (an unknown key is a parse error), the listener is `127.0.0.1` in code, and the table holds no
  credential. `credentials_dir` may not be the directory of `instruction_key.path`; one directory
  nested in another is not detected, so keep the directories apart. `bucket` is the bucket the
  object store keeps its objects in ("The object store" below, ADR-492): 3 to 63 characters of
  lower-case letters, digits and hyphens, not starting or ending with a hyphen, not starting with
  `xn--` (RustFS refuses it), and not `health`, `minio` or `rustfs`; the default is `nekoguruma`. The server creates the bucket when it is
  absent. The size limit of an object (4 GiB) is a constant of the code, not a key. `log` (`error`,
  `warn`, `info` or `debug`) asks the object server for its own log lines of that level and above, which
  the server forwards like the rest of its output ("The child" below); it is absent by default,
  and a release build refuses it, since those lines can name object keys and upload IDs (ADR-551).
  The server's tests against the real object server set `debug`, at which its lines cover each
  request and the steps of a multipart upload; the tests that assert the log holds no object key,
  upload ID, URL or presigned query set `info` (ADR-561).
- The `[ui]` table is optional. `dir` is an absolute path (a relative one is refused when the
  file is loaded) to the directory of the browser UI's files ("The UI files" below, ADR-566).
  Without the table every path that no route serves is a 404.
- There is no `[storage]` table any more (ADR-492): a file that still has one is refused as an
  unknown key. **Migration:** delete the `[storage]` table from existing files. Objects that
  `LocalStore` wrote into its directory are not moved; nothing in this build wrote any (no route
  used the store).
- There is no bind-address key. The listener is `127.0.0.1:<port>` in code, so no configuration
  can make the local profile listen elsewhere, and `[::1]` is not bound (design 13.3).
- There is no pinned-host key. The pinned origin is `http://127.0.0.1:<port>`. Changing the port
  changes the origin, and the browser keeps its per-origin data (design 3.1: edits are saved to
  IndexedDB first) under the old one, so choose the port once.
- A configuration error is logged with the parser's message and the line and column, never the
  source line, and a quoted value in the message is replaced by `...`, because a later key
  may hold a password.
- Port 0 is refused when the file is loaded. A `Config` built in code (a test) may carry it, and
  `Server::start` then derives the pinned origin from the port the system picked.

## Start and stop

1. Arguments, then the configuration file.
2. Logging: `tracing` text on stderr, at `info` unless `RUST_LOG` says otherwise. The operational
   log of design 12.2 replaces it later. A rejected Host or Origin value is not logged. Then, with
   `[ui] dir`, the UI directory is loaded ("The UI files" below); a refused directory ends the
   process with exit 1 before the database is touched.
3. Connect to the database, waiting at most `connect_timeout_secs` (sqlx retries a refused
   connection within it). Then apply the migrations embedded from `db/migrations`, at most 60
   seconds. Any failure ends the process with exit 1, with no retry: the advisory lock sqlx
   takes is per session and counts how often it was taken, so a retry on a session that still
   holds it could leave it held. The run has a connection of its own with `lock_timeout` and
   `statement_timeout` set to that limit, so PostgreSQL itself stops a wait or a statement that
   takes too long (the client waits 5 seconds longer as a backstop), and a failed run closes
   its connection, which releases the lock. A database with a migration the binary does not carry, a changed one or
   one left half applied refuses the start. Two servers starting together are safe: one
   applies the migrations, the other finds nothing to do. Restarting after the database is
   back is the service manager's job.
4. Make the instruction key ready (below). A failure ends the process with exit 1 and nothing
   is retried.
5. Start the object server (below): check its binary, create and lock its data directory, read
   or create its credential files, try its port, spawn it and wait until it answers its readiness
   probe, at most 30 seconds. A failure closes the database pool, stops what was started and ends
   the process with exit 1; nothing is retried. The commands `registration-code` and `user` never
   read the credentials, lock the data directory or spawn the child.
6. Open the object store (below): check the bucket on the object server and create it when it is
   absent, retrying a connection that fails or a 5xx every 100 ms within 30 seconds of its own (after step 5's wait), and stopping
   at once if the object server ends meanwhile. A failure (a refusal of the credentials, a status
   the store does not expect, the budget spent, the child ending) stops the object server, closes
   the database pool and ends the process with exit 1. The commands `registration-code` and `user`
   never open the store.
7. Bind `127.0.0.1:<port>` (a failure stops the object server and closes the pool), install the
   signal handlers, then log the pinned origin: a stop signal sent once the log line appears is
   never lost. A listening port means a migrated schema, a usable instruction key, a ready object
   server and a bucket that is ready. A stop signal during the steps before this one has
   the default disposition and ends the server, and the child ends with it (below).
8. Serve until SIGTERM or SIGINT (Unix) or Ctrl-C or Ctrl-Break (Windows). Then stop accepting,
   let requests in flight finish and close every control channel connection with 1001, for at
   most `shutdown_grace_secs`, and exit 0. A second signal during the grace period ends the wait
   at once (still exit 0). What is still open then is aborted: the HTTP connections first, then
   the hub's tasks (the control channel sessions, the revocation pass, the completion pass, the delivery queue, the
   job expiry task, the removal of expired datasets, the removal of expired job details, the VIN
   deletion task, the communication-log task and the cancel delivery task), then the object server is stopped (SIGTERM, at most 10 seconds, then SIGKILL;
   a second signal kills it at once), then the database pool is closed (see "The control channel"
   below). The tasks are started by `Server::run` before it accepts a request, and each one ends
   at the stop, so none runs against a closed pool. A connection that has not delivered a complete
   request head is held for no longer than the header-read timeout below. If the object server
   ends while the server runs and no stop signal has been received, the server stops as for a
   signal and exits 1 (a stop signal and the child's end together is exit 0). A Windows service
   stop control arrives with packaging.

## The object server

`object_server.rs` and `object_server/`; the decision and its alternatives are in ADR-491. The
local profile bundles RustFS, an S3-compatible server, pinned to a release in `scripts/rustfs-pin.txt`,
and runs it as the server's child. The object store (below) is a bucket on it, opened after the
readiness probe.

- **Getting the binary.** `scripts/fetch-rustfs.sh` reads the pin file (the version, and per
  platform the asset name, the asset's SHA-256, the archive member and the member's SHA-256),
  downloads the asset, checks both hashes, extracts only the named member with mode 0755 into
  `target/rustfs/<version>/` (or `NGR_RUSTFS_DIR`) and prints the binary's path; when the binary
  is in place with the right hash it downloads nothing. Platforms: linux-x86_64, linux-aarch64,
  macos-aarch64, windows-x86_64 (the release has no macOS x86_64 asset; that platform is refused by
  name). `scripts/test-fetch-rustfs.sh` tests the script. The server never hashes the binary; it
  refuses, on Unix, a binary (a symbolic link is followed and the target judged and run) or its
  directory that group or others can write or that belongs to neither its account nor root.
- **Credentials.** Two owner-only files in `credentials_dir`, `object-server-access-key` (20
  upper-case hexadecimal characters) and `object-server-secret-key` (40 lower-case), made at the
  first start by a temporary file, a hard link and a directory sync, as the instruction key is
  (ADR-462, `fs_guard.rs`): "object server credential files created" is logged, without values.
  The directory must exist and, on Unix, belong to the server's account or root and not be
  writable by group or others; it is never created. A symbolic link, FIFO or directory in place
  of a file, a foreign owner or a group or other bit (Unix) ends the start; so does a file that is
  not the shape above (empty, short, long, extra lines, another alphabet, not UTF-8), and it is
  never overwritten or regenerated. Windows checks no ACL: the directory's ACL, set when the
  service is installed, is the protection. A `.tmp` file left by a crash between the link and its
  removal is ignored; delete it. There is no rotation: to reset, stop the server, delete the two
  files and start it (RustFS accepted new keys over its old data in the tests). The server gives
  the child the two paths as `RUSTFS_ACCESS_KEY_FILE` and `RUSTFS_SECRET_KEY_FILE`; that is the
  child's own interface and not configuration of the server by environment (ADR-456 item 7). The
  secret is in no configuration, environment, argument or log line.
- **TLS key and certificate.** Two more owner-only files directly in `credentials_dir`,
  `rustfs_key.pem` (a P-256 key, PKCS#8 PEM) and `rustfs_cert.pem` (a self-signed certificate for
  `127.0.0.1`), under the same rules as the credential files (a temporary file, a hard link and a
  directory sync; the same checks of the directory and the files). The key is made first and read
  back, then the certificate is made from the key as read back, so servers that start together
  end with one pair. At every start the server reads both files and checks that they are one
  certificate, one P-256 key and a pair, and computes the pin of the certificate (the SHA-256 of
  its DER, `ObjectServer::certificate_pin`, ADR-505); the pin is logged as 64 hexadecimal digits
  at creation (with what was made: the key and certificate, or the certificate alone) and when the object server is ready. A key without a certificate (a crash between
  the two links) gets a certificate made from it. Every other fault ends the start with the files
  untouched: a certificate without a key (nothing is created), a certificate and key that do not
  match, a file that is empty, over 4096 bytes, not text or PEM, with two sections or another
  label, a key of another curve, and the unsafe files above. To make a new pair, stop the server,
  delete both files and start it; the pin changes. A file holds one PEM section and only white
  space around it: text before or after the section, or a second section of any label, is
  refused. A `.object-server-tls-*.tmp` file left by a crash between a write and a link holds a
  copy of the key or the certificate, is ignored and is safe to delete; it is the kind of stray
  file the credentials directory must not keep. This directory is the child's
  `RUSTFS_TLS_PATH`, and the object server serves **TLS only** with the two files in it (it
  refuses plain HTTP, ADR-505): keep nothing else of your own in it, since the object server
  reads its TLS directory as a namespace and a stray file there could stop its start.
- **The data directory** holds `.lock` (the local store's lock code: a second server on the
  directory exits 1 before it spawns anything) and `volume/`, which the child is given as its
  volume. The server creates the directory (mode 0700 on Unix) when it is absent and its parent
  exists, and checks it as it checked the local store's directory.
- **The child.** The binary's `server` subcommand, with a cleared environment holding
  `RUSTFS_ADDRESS=127.0.0.1:<port>`, `RUSTFS_VOLUMES`, the two `_FILE` variables,
  `RUSTFS_TLS_PATH=<credentials_dir>`, `RUSTFS_CONSOLE_ENABLE=false` (the pinned RustFS otherwise opens its console on `0.0.0.0:9001`) and the
  minimum a process needs (`HOME` and `PATH` on Unix, `SystemRoot` on Windows), and with `log` (debug builds) `RUSTFS_OBS_LOGGER_LEVEL=<level>`, without which RustFS writes only some of its errors (seen on 1.0.6), plus, at `debug`, `RUSTFS_ISSUE3031_DIAG_ENABLE=true`, with which RustFS 1.0.6 logs each drive's error of a failed commit that it otherwise answers as a bare `InternalError`; standard input
  null; the data directory as working directory; its own process group on Unix and no console on
  Windows, so a Ctrl-C at a terminal reaches the server alone, which orders the stop; no
  inherited descriptor. Its standard output and error are drained and forwarded to the log, one
  event per line (target `object_server`), at most 1024 characters, control characters replaced
  and the secret key redacted. The listener is fixed to loopback: the tests check that the host's
  other IPv4 address and `[::1]` refuse, that the child has one listening socket, and that an
  anonymous request is answered 403.
- **Readiness.** After the spawn, `GET /health/ready` on the loopback port over TLS every
  100 ms, each probe at most 1 second with its connect and handshake, until it answers 200, the
  child ends or 30 seconds pass. The probe connects with `ngr_pinned_tls::connect` and the pin of
  the certificate in `credentials_dir`: a peer that presents another certificate, the right one
  without its key, or no TLS at all is "not ready" ("the port did not present the object
  server's certificate", "the port did not complete a TLS handshake"), is retried until the
  budget is spent and never ends the start by itself (a process sharing the port may catch
  some of the connections), and it receives no byte of the request. The failure names the last
  probe ("status 503", "cannot connect", "no answer within 1 s", "unparseable answer", the two
  sentences above) or how the child ended, and the output the child wrote is in the log above it.
- **Ending with the server.** The server stops the child in its own stop (above) and in every
  failed start. If the server is killed or aborted instead: on Linux the child has a parent-death
  SIGKILL, bound to the thread that spawned it, which is why a thread of its own spawns it and lives
  as long as the handle; on Windows the server joins a kill-on-close job object before it spawns
  (the stop there is a termination, and the job covers the server's death only); other Unix systems
  can leave an orphan, and the next start fails at the port check, naming `object_server.port`.
  A service manager should signal the server alone first: with systemd, `KillMode=mixed` (SIGTERM
  to the server, SIGKILL to what remains in the control group after the stop timeout).
  `a_killed_server_takes_the_child_with_it` (with the fake object server) and
  `a_killed_server_takes_the_real_child_with_it` (with RustFS) kill the server and check that the
  child ends, on Linux and on Windows.
- **A termination and the data.** On Windows every stop of RustFS is a termination, so RustFS gets
  no chance to finish anything on its way out. A part it acknowledged before the termination is
  there after the next start, and the upload completes from it
  (`storage::an_upload_survives_a_restart_of_the_object_server`, which runs on Windows too). A
  request in flight at the termination gets no answer; the server treats it as any failed store
  call, and the agent's uploader sends that part or completion again (5.2, ADR-493), since every
  store call is safe to repeat.
- **The stop's tail.** After the child is reaped the server kills its process group (Unix), so a
  grandchild that holds the child's pipes or port does not outlive the stop, and then joins the
  two log forwarders together for at most 1 second, aborting what is left.
- **Not covered.** A hung child is not detected (no probe after the start). A process of the
  same account that shares the object server's port (Linux lets one with `SO_REUSEPORT` bind it;
  Windows probably lets any with `SO_REUSEADDR`) gets some of the connections, and can only deny
  service: it receives the client's handshake records and nothing else, since the store, the
  probe and the agent send no byte before they have accepted the pinned certificate.

## The instruction key

`instruction_key.rs`; the decision and its alternatives are in ADR-462. The key is one ECDSA P-256
key per deployment. Its private half is the PKCS#8 file at `instruction_key.path`; its public half
is the one active row of `instruction_keys` (`db/README.md`), which is what keeps two servers of a
deployment, or a restart with another file, from signing under two identities.

| File | Active row | Start |
|---|---|---|
| absent | none | the file is created (mode 0600), the key is recorded, "instruction key file created" is logged |
| valid | same key | starts |
| valid | none | the key is recorded, starts |
| absent | present | exit 1 |
| unreadable, not a P-256 PKCS#8 key, or too open | any | exit 1; the file is never overwritten or regenerated |
| valid | another key | exit 1 |

- Every start logs `instruction key ready` with the key ID (64 hex digits, the SHA-256 of the SPKI
  document, the value of `jobs.signing_key_id`). There is no endpoint and no command for the key
  yet; registration returns the public key as SPKI PEM.
- On Unix the server opens the file with `O_NOFOLLOW`, `O_NONBLOCK` and `O_NOCTTY` (as the agent
  opens its lock files, ADR-262 item 6), so a symbolic link, dangling or not, is refused and a
  FIFO never blocks the start. On the open handle it then refuses what is not a regular file,
  what is not owned by the server's effective user, and any group or other permission bit. By
  path it refuses a directory that is writable by group or others or owned by neither the
  server's user nor root. On Windows the file is opened as a reparse point and refused if it is
  one. Errors are fixed text plus the OS error kind, never
  the path's contents or key bytes. Only the server's account should read the file; a user-mode
  agent that runs under the same account can read it too, which design 6.6 accepts for a personal
  installation.
- On Windows the file is a plain file protected by the ACL of its directory, which the
  installation sets; the code checks no ACL. DPAPI wrapping is not done.
- Creation writes the bytes to a temporary file of a unique name in the same directory, links it
  to the final name (which fails when the name exists, so a second creator loads the first one's
  key), removes the temporary file and syncs the directory. The file system must support hard
  links. A file left from a crash between the temporary file and its removal is named
  `.instruction-key-<hex>.tmp` and may be deleted.
- The file is in neither a database dump nor the export of design 13.3. Losing it costs the
  agents' re-registration, not data.
- `server::InstructionKey` is `AppState.instruction_key`: `public_key()`, `key_id()` and the
  asynchronous `seal(&JobInstruction)`, which encodes the instruction and joins the envelope of
  `shared_crypto::instruction`, and `seal_approval(&ApprovalToken)`, which does the same for an
  approval token with `shared_crypto::approval` (ADR-562). It holds a `Signer`, so a signing
  service or an HSM can replace
  the file; such a signer must cache its public key, because `seal` asks for it on every call.

**Resetting the key** (a new key; every agent must then register again, and jobs signed under the
old key are not delivered; those never sent fail with `instructionKeyRetired` at the next pass, and
those sent and never acknowledged, which no agent of the old registration can reconcile any more, at
their start deadline through the expiry task, ADR-591): stop the server; in the database, set `retired_at = now()` on the row
of `instruction_keys` where it is null; remove the key file; start the server, which creates a new
key and records it. Also remove any `.instruction-key-*.tmp` beside the key file: a crash between
the link and the removal of the temporary file leaves a second link to the key. A file restored over a retired row is refused ("only a retired record"). A
command that does this is not written.

## The object store

`storage.rs` (the `MultipartStore` trait and its types), `storage/s3.rs` with `s3/http.rs` and
`s3/xml.rs` (`S3Store`); the decision, the alternatives and the known limits are in ADR-492. The
store holds the large bodies that the database refers to by key (the `storage_key` columns,
`db/README.md`) in the bucket `object_server.bucket` of the bundled object server. The server does
not carry the bytes of uploads: the writer PUTs each part to a presigned URL. The one exception
is the document store, which receives an IR document itself and sends it with `put_part`. The trait's futures are boxed by
hand, so `Arc<dyn MultipartStore>` works, and `Server::object_store()` returns the store
`Server::start` opened (`None` for a `Config` with no `[object_server]`, and for a server made by
`bind`). The data channel's routes and the document store route use it.

- `begin()` issues the key (a version 4 UUID in lowercase text) and starts a multipart upload;
  the result is `Upload { key, id }`, which the caller's row keeps whole, since the store records
  nothing. The upload ID is a bearer of access to the upload: its `Debug` shows nothing, it has
  no `Display`, and it is never logged.
- `presign_part(upload, part)` computes a presigned PUT URL for part 1 to 10000 (else
  `InvalidPartNumber`), valid 300 seconds, signed for `127.0.0.1:<port>` and the object server's
  region `us-east-1`, path style. It does no I/O. `PartUrl` has a redacting `Debug` and no
  `Display`; `expose()` gives the text for the writer. The URL does not bind the length of what is
  sent (ADR-492's known limits).
- `put_part(upload, part, bytes)` sends one part from the server, for a body the server already
  holds (the document store, ADR-500): the same signed PUT a writer would be given, with the body
  and its length, bounded by the control request timeout (30 seconds). A part number outside 1 to
  10000 is `InvalidPartNumber` and a body over the store's object limit `ObjectTooLarge`, both
  before any request; 403 and 401 are `Refused`, a 404 that names a missing upload `NotFound`, any
  other status `Server`. Only the status is read: the entity tag comes again with the listing at
  completion. The part is checked by `complete` like any other, and the last may be any size.
- `presign_get(key)` computes a presigned GET URL for an object, valid at most 60 seconds
  (`GET_URL_EXPIRY`; the signing time is cut to the second, so it lapses 59 to 60 seconds after its
  issue), signed as `presign_part` signs. It does no I/O, so it does not know whether the object
  exists. `GetUrl` has a redacting `Debug` and no `Display`, as `PartUrl` has
  (ADR-497).
- `list_parts(upload)` pages through the object server's listing (1000 a page) and returns each
  part's number and size, not its entity tag. A listing that is not strictly ascending within 1 to
  10000, or a continuation that does not advance, is `PartsChanged`. An upload that is gone is
  `AlreadyFinished` if the object exists and `NotFound` if not.
- `complete(upload, sha256, length)` takes the key's lock, lists the parts and checks them itself
  (`NoParts`; numbered consecutively from 1, else `MissingPart`; each but the last at least
  5 MiB, else `PartTooSmall`; the sizes add up to `length`, else `PartsLengthMismatch` with the sum,
  answered before anything is completed so the upload stays as it is; at most 10000 parts,
  else `PartsChanged`; at most 4 GiB, else `ObjectTooLarge`), sends CompleteMultipartUpload with the entity tags the
  listing gave (a refusal of a part is `PartsChanged`), then reads the object back, streaming its
  SHA-256, and compares length and digest. A mismatch deletes the object (the delete order below)
  and is answered as `LengthMismatch` (the read-back's length) or `HashMismatch` only once the delete has succeeded; a
  failed delete answers its own error, since the object is still there. A read-back that fails
  (cut, idle for 30 seconds) is an I/O error and deletes nothing. A retry after the upload was
  completed finds the upload gone and the object present and reads the object back again, so a
  completion whose answer was lost is finished by calling it again; with no object it is
  `NotFound`. A CompleteMultipartUpload answered with 500 and the code `InternalError` (on
  Windows, RustFS fails its move of the data when another handle holds a file for a moment) makes
  `complete` run again from its listing, under the same lock, after 100 ms and then 400 ms, with a
  warning `the object store retries a completion` at most once a minute; the third such answer is the error,
  and any other answer is the error at once (ADR-581).
- `get(key)` returns the object's length (from its `content-length`) and an `AsyncRead` that
  fails when one wait for the store's next bytes lasts 30 seconds, and has no total bound; the
  time its reader takes between reads does not count. It verifies nothing; `NotFound`
  for a missing key.
- `delete(key)` takes the key's lock, lists the uploads whose key starts with the key, aborts
  those whose key is exactly it, repeats while any were found (at most 3 rounds), then deletes
  the object. Deleting what is not there is `Ok`.
- `list_unfinished()` pages through the uploads of every key in the bucket and returns the
  ones this store could have issued (key, ID, start time); the others are counted in `skipped`
  and not returned. The listing request is built by hand (rusty-s3 has no action for it).

The rules the implementation keeps:

- Every request is a presigned `https` URL built by rusty-s3 and sent over its own HTTP/1
  connection to `127.0.0.1:<port>` (`connection: close`), over TLS to a peer that presents the
  pinned certificate only (`S3Store::open` takes the pin; a refusal is `StoreError::Untrusted`,
  and nothing, the signed URL included, is written before the handshake accepted the peer): no
  pool, no retry (apart from the readiness probe and the completion above), no redirect, no
  HTTP/2. The object server may close the connection without a TLS
  close_notify after a response: a body that is complete by its length is read in full, and a
  body that is cut short, or that has no length and ends in such a close, is an error.
  `presign_part` and `presign_get` return URLs with the scheme `https` and the pin they were
  signed for (`PartUrl::pin`, `GetUrl::pin`), which the part-URL and download routes put in their
  proved answers as `certificatePin`. A request
  with a body always sends `content-length`, `0` included. A control request is bounded by 30
  seconds, a presigned URL of the store's own is valid at most 60 seconds, an XML answer is read up to
  4 MiB and an error body up to 64 KiB (the rest is not read).
- Nothing logs or puts into an error a URL (it carries a signature), an object key, an upload ID
  or text the object server sent. An error is a fixed message, an operation name and an HTTP
  status or an `ErrorKind`. The one exception (ADR-563): a `StoreError::Server` keeps the answer's
  error code (1 to 64 ASCII letters, from an error body) and its `x-amz-request-id` (1 to 64 ASCII
  letters, digits and `-`), drops either if it has another form, and shows them in its text, so a
  warning reads `the object server answered 500 to complete the upload (code InternalError,
  request <id>)`. The object server's log names the request by the same ID: RustFS 1.0.6 puts it on
  its request-completed line for a 500 at every level, its default included, but its error line
  that holds the answer, and its lines about the steps of the request, carry it when it logs at
  `debug` (the tests run it there, ADR-561); at the default and at `info` that error line has no
  ID. A 401 or 403 is `Refused`; any other status the operation does not
  expect is `Server`. A 404 means gone only with the code that says so (`NoSuchKey`, `NoSuchUpload`, or an
  empty answer to a HEAD); `NoSuchBucket` or any other code is `Server`. An error answer is read
  up to the error bound whatever the operation's XML bound.
- The key lock serialises `complete` and `delete` on one key within this process; other calls
  take none. It does not cross processes.
- At open the bucket is checked (HeadBucket) and created if absent (409 "owned by you" counts as
  present); a refusal or an unexpected 4xx ends the open at once, a connection failure, a peer
  that is refused (`Untrusted`) or a 5xx is retried.
- The bounds above are the constants of a hidden `Tuning` that tests shorten; the store has no
  configuration key.

`ObjectStore` and `LocalStore` (`storage/local.rs`, ADR-474: resumable append by offset into a
directory) stay in the code with their unit tests (`storage/local/tests.rs`); the server does not
use them, but the object server's data directory shares their directory-locking code (`.lock`,
`ensure_area`, `open_locked_dir`). Their settings, `StorageConfig`, are built in code and are not
read from the configuration file.

## Issuing a registration code

`registration.rs` and `main.rs`; the decisions are in ADR-463 and ADR-465. A code lets one agent
register (design 6.4, 6.7): it is bound to an owner (an operator, by subject) and to the agent
key's fingerprint, which `ngr-agent identity` prints. Whoever can read the server's configuration
is the Administrator (design 6.8).

```sh
ngr-server registration-code --config <file> --owner alice --name "Bench PC" \
    --agent-key <64 hex digits> [--ttl-minutes 10]
```

- The flags come in any order, each at most once, as `--flag value`. The lifetime is 10 minutes
  unless `--ttl-minutes` gives a whole number from 1 to 60. The name is 1 to 128 characters
  without control characters; the owner is not empty; the fingerprint is accepted in either case
  and stored in lower case. Anything else is exit 2 with the usage text, before the database is
  touched.
- The flow: the configuration, the database connection (within `connect_timeout_secs`), a
  read-only check that the applied migrations equal the embedded ones, then one transaction that
  reads the active `instruction_keys` row, finds exactly one enabled operator with the subject and
  inserts the row (`agent_registration_codes`). The expiry is the database's `now()` plus the
  lifetime. The command never applies a migration and never reads or creates the instruction key
  file: a database that was never migrated (the migrations table is not created), one behind or
  ahead of the binary, or one with a changed or half-applied migration is exit 1, and so is a
  server that is applying migrations at that moment (rerun it). No active key row, an owner that
  is unknown, disabled or present in more than one tenant (the subject is unique per tenant only)
  are exit 1 with a message each.
- Standard output is one JSON line after the commit, for example
  `{"code":"ngr1-...","expires_at":"2026-11-12T10:20:30Z","server_key_id":"<64 hex digits>"}`.
  The operator gives the agent the code (standard input or a file, never an argument) and the
  server key ID (`--server-key`). If writing the line fails, the row stays and expires unused.
  Only the code's SHA-256 is stored; the code is never logged and appears nowhere else. Errors
  are `ngr-server: <fixed text>` on standard error, without the database URL or the code. Two
  commands at once make independent rows, and an earlier unused code stays valid.

## Registration

`register.rs` is the route that redeems a code issued by the command above (ADR-463, ADR-465
"Redemption design", which tables every case). The steps, in order, and the first that applies
answers:

1. The request guard ("The request guard" below).
2. A method other than POST: 405 with `Allow: POST`.
3. The body, read within 5 seconds (408), at most 4096 bytes (413; exactly 4096 passes).
   A declared `Content-Length` over 4096 is answered 413 before any byte is read. A streamed
   (chunked) body has no declared length and is cut with a 413 when it grows past 4096. The
   server keeps reading after such an answer for a bounded time ("The request guard" below), so a
   client that is still sending reads the 413 if it stops within that time; one that is still
   sending after it can see the connection aborted instead.
4. `Content-Type` and shape, with no database lookup: 400 unless there is one `Content-Type` of
   `application/json` (parameters allowed), a JSON object with `code`, `publicKey`, `mode` and
   `proof` exactly once each as strings, at most one `approvalPort`, an integer from 1 to 65535
   (the port of the agent's loopback listener, which the proof does not cover, ADR-578), and no
   other field, a code of at most 64 characters that
   `RegistrationCode::parse` accepts (case, `I`, `L`, `O` and outer whitespace are normalized
   before hashing), a `publicKey` of at most 512 characters that is an SPKI PEM, a `mode` that is
   exactly `user` or `device`, and a `proof` of at most 128 characters that is strict standard
   padded base64 of 64 bytes.
5. The proof, with no database access: the signature must verify over the code's hash, the key's
   fingerprint, the mode and this server's in-memory key ID. A 64-byte value that is no signature,
   or one made for another mode, code or server key, is a refusal.
6. One transaction, begun explicitly at read committed whatever the database default: `lock_timeout` and `statement_timeout` of 5 seconds; one
   conditional `UPDATE` consumes the code (unused, not revoked, not expired by the database's
   clock, bound to this agent key and to the in-memory key ID, that key still active, the owner in
   the code's tenant and enabled); on zero rows one `SELECT` classifies why, for the log only, and
   the transaction rolls back. Then a transaction-scoped `pg_advisory_xact_lock` (two-integer
   form, a fixed class and the first four bytes of the key's fingerprint) serialises registrations
   of one key; the key's unrevoked `agents` rows in every tenant are revoked; the agent row is
   inserted (preset `personal` and remote use off are the values that are signed, and
   `approval_port` is the request's `approvalPort` or null); the owner's
   `agent_allowed_operators` row is inserted; the agent ID is recorded on the code; the response is
   signed with the instruction key; then the commit. Any failure before the commit rolls back and
   leaves the code redeemable. No `audit_log` row is written.

Answers: 201 with `agentId`, `ownerId`, `preset`, `allowRemote`, `instructionKey` (SPKI PEM),
`instructionKeyId` and `signature` (base64); 403 for every refusal, the same bytes whatever the
reason; 429 with `Retry-After` instead of a 403 once ten refusals were given within the last
minute; 503 when the pool, the connection or a statement fails or times out (an unknown commit
outcome too, after which the code is used and the agent needs a new one); 500 when the signer
fails. Only a 403 counts toward the limit: a redemption never consults it, and 400, 405, 408, 413,
429 and the 5xx are never counted. The limiter and the log gates belong to one `router()`, not to
the process.

Each refusal is one warning line with a fixed reason word (`proof`, `absent`, `revoked`, `used`,
`expired`, `other_key`, `instruction_key`, `owner`, `state_changed`) and the code's redacted
`Debug`, at most once a minute per reason; a 503 and a 500 have a gated line of their own; a
success is one info line with the agent ID and the number of revoked rows. The code, the display
name and the owner are never logged, and a database error is logged as its SQLSTATE only.

## The UI files

`ui.rs` (ADR-566) serves the browser UI of `[ui] dir` on the paths outside `/api/`.

**At start.** Before it connects to anything, the server reads the whole directory into memory,
subdirectories included, and serves from there: a request never reaches the file system, and a
change on disk takes effect at the next start. The directory must be writable only by accounts
trusted with the server, since whoever can write it can serve any script to operators. The load
refuses a link even when one is swapped in while it reads: a file is opened without following a
link and checked on the handle it is read from, and a directory is checked again once it is read.
A writer that swaps a directory and swaps it back between those checks is not detected, and on
Windows neither is a directory replaced by another directory. The start fails, naming the path and the cause,
when:

- the directory is missing, unreadable or not a directory (`dir` itself may be a link to one);
- it holds a link or another entry that is neither a regular file nor a directory;
- a name in it is not UTF-8, or holds a space, a control character, `\`, `?`, `#` or `%`;
- it has no `index.html` at its top;
- its files together hold more than 64 MiB (`ui::MAX_TOTAL_BYTES`);
- a directory is found to have been replaced while it was read.

**Routing.** The request path is percent-decoded once, and the query is ignored. `GET` and `HEAD`
of a path that names a file answer with it (`HEAD` without the body); `/` and a path ending in
`/` name that directory's `index.html`. A directory without the `/` is not redirected. Every
other path is the 404 problem document, as is one that decodes to something that is not UTF-8 or
holds a `..` segment, a backslash or a NUL. Another method on a path outside `/api/`, whether or
not it names a file, is a 405 problem document with `Allow: GET, HEAD`. `/api` and everything
under `/api/` belong to the API: the UI files never answer there.

**Content types** come from the file name's extension, ignoring case: `.html`, `.js` and `.mjs`
(`text/javascript`), `.css`, `.json` and `.map` (`application/json`), `.svg` and `.txt`, each
with `charset=utf-8`; `.png`, `.jpg` and `.jpeg`, `.gif`, `.webp`, `.ico`, `.webmanifest`
(`application/manifest+json`), `.wasm`, `.woff` and `.woff2`; anything else is
`application/octet-stream`.

**Headers.** Every answer of the UI files' handler to a path outside `/api/`, its 404 and 405
included, carries:

```text
Content-Security-Policy: default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self';
    font-src 'self'; connect-src 'self' http://127.0.0.1:*; manifest-src 'self';
    media-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'
X-Content-Type-Options: nosniff
Referrer-Policy: no-referrer
```

(the policy is one header line). Beside the server's own origin, `connect-src` allows every port
of `127.0.0.1`, for the on-site approval the page hands to the agent's listener on the browser's
device (ADR-582): each agent registers its own port. A file also carries `Cache-Control: no-cache`; the problem
documents carry `no-store` as everywhere. Inline scripts and styles do not run, so the UI's
build must emit them as files. The request guard below covers the UI's paths like every other,
and it answers before the handler: its 307, 421, 400 and 403 answers carry
`X-Content-Type-Options: nosniff` and neither the policy nor `Referrer-Policy`, on a UI path too.
The API's answers likewise carry `nosniff` and none of the other UI headers.

## The request guard

`local_guard.rs` is one middleware that wraps the whole route table as a service (`router()` in
`lib.rs`), so that it runs before routing for every request, unknown paths included. The decision
is `ngr-local-guard`'s; the server gives it the listener's port and the pinned origin, lets a missing Origin pass, and answers its
rejections as problem documents. With P the listener's port, the first row that matches decides:

| # | Request | Answer |
|---|---|---|
| 1 | Request target not in origin form | 400 |
| 2 | Host missing, repeated, empty, with userinfo or malformed | 400 |
| 3 | Host is `localhost:P` | 307 to `http://127.0.0.1:P` plus the path and query |
| 4 | Host is anything but `127.0.0.1:P` | 421 |
| 5 | More than one Origin header, or one that is not the pinned origin | 403 |
| 6 | Origin absent or the pinned origin | the route |

A port may be left out of Host or Origin only when P is 80. Names compare ignoring ASCII case;
nothing else is normalized. Bodies are `application/problem+json` and never repeat a rejected
value. The 307 carries `Cache-Control: no-store` and an absolute `Location`.

- A missing Origin passes: the agent, curl and same-origin browser GETs send none. Origin never
  authorizes (design 5.7.1); the login and the agent's key will.
- A browser always sends Origin on a WebSocket handshake, so row 5 refuses a cross-site
  handshake before any upgrade. The agent's control channel sends none and passes row 6.
- A browser sends no Origin on a cross-site navigation or a no-cors GET, so a GET route must
  never change state, and what a GET returns must be protected by the login, not by this guard.
- The UI addresses the server by relative URLs or the pinned origin: a script request from a
  pinned-origin page to `localhost` is redirected with an Origin that row 5 refuses.
- No CORS header is sent and `X-Forwarded-Host` is not read.
- Only HTTP/1 is served, since with HTTP/2 the authority would arrive without a Host header.
  `axum::serve` is not used: another crate in the workspace build (tonic) turns hyper's HTTP/2
  on, and `axum::serve` would then accept cleartext HTTP/2. `Server::run` drives hyper's HTTP/1
  connection builder itself, so the protocol does not depend on which features the build unifies.
- A connection must deliver a complete request head within 5 seconds (`HEADER_READ_TIMEOUT`);
  a client that sends nothing, or one byte at a time, is dropped.
- A connection that ends without an upgrade, cleanly or with an error, is not dropped at once
  (ADR-537): the task takes the socket back from hyper, shuts its write side and reads and
  discards until the peer closes, a read fails, `LINGER` (5 seconds) has passed or the stop
  signal is set. An early answer (a 413 before the body, any refusal that leaves the body
  unread) is otherwise lost on some stacks: request bytes that reach a dropped socket make
  Windows abort the connection and discard the answer the client has not read yet.
- The guard wraps the whole route table, so a request it rejects never gets a method router's
  405 with `Allow`, the fallback's 404 or a UI file. One layer outside the guard adds
  `X-Content-Type-Options: nosniff` to every answer, its refusals included.

## The answer proof

`answer_proof.rs` (ADR-504, design 14.4). The proof exchange authenticates the agent, not the
server, and on the local profile another OS user could answer in the server's place while the
server is down. The server therefore signs the answers an agent acts on with its instruction key
and sends the signature in `Ngr-Server-Proof`; the transcript binds the answer to the agent's
nonce, the request's method, target and body, and the answer's status and body
(`shared_crypto::answer`).

- One `Prover` is built per router, with the key, the audience (the pinned origin of the
  listener's port) and the log gate of a failed proof. The session route's 200 is always proved,
  to the nonce of its body; it reads no `Ngr-Nonce` header. The control upgrade's 101 is proved
  when the request carries `Ngr-Nonce` (the proof is a header of the 101); a request without it
  is served as before. The five data routes (begin, part URL, status, completion, download) prove
  every answer they send after the token and the agent's row are judged, whatever its status, when
  the request carries `Ngr-Nonce` (`Prover::prove` signs the finished response; the request digest
  is that of the body read, and of zero bytes on the routes with none; for a HEAD request, which
  the status route takes as a GET, the answer's digest is over zero bytes, the body actually
  sent). No refusal before that
  point (the guard, the method, the body, the shape, the token, the agent's row), no challenge
  answer and no registration answer carries a proof.
- The new 400s: on the session route the target joins the shape step (the challenge is not
  taken); on the upgrade they come after the method (405), the token (401), the WebSocket
  request (400) and the subprotocol (400), in this order: the nonce, then the target. Neither
  consumes the token or registers the connection. On a data route they come last in the shape
  step, after the route's own shape error and begin's length (413) and before the token: the
  nonce, then the target. The target rule is `answer::check_target`; the title is the guard's
  "Unsupported request target".
- A proof that cannot be made (the signer fails) is an unproved 503, logged once a minute without
  the target. At the session route the minted token is discarded; at the upgrade the proof is
  signed before the upgrade, so no connection exists; on a data route the work is done (a begun
  row exists, a completion ran) and the repeated request is answered, proved.
- The proof rests on nobody else being able to receive connections to the server's address. The
  listener (`loopback_listener`) is bound to `127.0.0.1` itself, never the wildcard address, and
  sets neither `SO_REUSEPORT` nor, on Windows, `SO_REUSEADDR` (mio sets `SO_REUSEADDR` on Unix, which
  Linux does not let share a listening address). The unit test `the_listener_shares_its_address_with_nobody`
  pins it: the local address is `127.0.0.1`, a second bind with address reuse (and, on Unix, with
  port reuse) fails, a wildcard bind fails on Linux, and where one succeeds 16 connections to `127.0.0.1` still reach
  the server's listener.
- The browser side is unchanged: the guard still decides on Host and Origin, and a browser sends
  no nonce.

## Local users

`local_user.rs` and `main.rs`; the decisions are in ADR-469. On the local profile an operator logs
in with a username and a password instead of OIDC (design 6.4, 13.3). The username is the
operator's `subject` in the local tenant, whose ID is fixed in the server
(`4e475200-0000-4000-8000-000000000001`, named `local`); `user add` creates that tenant if it is
absent. The password is kept only as an Argon2id hash (19 MiB, two passes, one lane, a random
salt; the parameters are in the stored string) in `operator_credentials`. Like
`registration-code`, the command writes the database directly: whoever can read the server's
configuration is the Administrator (design 6.8).

```sh
printf '%s\n' "$PASSWORD" | ngr-server user add --config <file> --username alice \
    --name "Alice" --role worker --role admin
ngr-server user set-password --config <file> --username alice < password.txt
ngr-server user disable --config <file> --username alice
```

- The flags come in any order, each at most once except `--role`. The username is 1 to 64 of
  `a-z`, `0-9`, `.`, `_`, `@` and `-`; the display name is 1 to 128 characters without control
  characters; a role is one of `viewer`, `worker`, `reprogrammer`, `remote`, `approver`, `admin` and
  `actuatorTester`, each at most once, and no role is given implicitly. Anything else is exit 2 with the
  usage text, before standard input or the database is touched. The configuration path is taken
  as given, as for `registration-code`: a path need not be UTF-8.
- `add` and `set-password` read the password from standard input, never from an argument. A
  terminal on standard input is exit 2 with a hint to pipe or redirect it, since the password
  would echo. One trailing line break (LF or CRLF) is removed and nothing else is trimmed. The
  password must be valid UTF-8 without a byte order mark, one line, without control characters,
  at least 12 characters and at most 1024 bytes; otherwise the command exits 1 and writes nothing.
- The configuration, the database connection and the check that the applied migrations equal the
  embedded ones are those of `registration-code`: the command never migrates. `add` refuses a
  username that exists in the local tenant (exit 1, also when two run at once); it then writes
  the tenant if absent, the operator, its roles and the credential in one transaction.
  `set-password` refuses an unknown or a disabled operator and otherwise replaces (or creates)
  the credential. `disable` refuses an unknown operator, sets `disabled_at` (an operator already
  disabled is exit 0 and unchanged) and keeps the credential. A disable or a new password ends
  the operator's open sessions at their next request.
- Standard output is one JSON line after the commit: `add` prints
  `{"operator_id":...,"username":...,"roles":[...]}`, `set-password` prints the ID and the
  username, `disable` adds `disabled_at` and `already_disabled`. If writing the line fails, the
  change stays and the exit is 1. The password and its hash are never printed or logged.

## Logging in

`operator_session.rs`; the decisions are in ADR-469.

- **`POST /api/v1/login`, in this order, the first step that applies answers.** The guard; the
  method (405 with `Allow: POST`); the Origin (403 "Origin required" unless it is the pinned
  origin); the body (4096 bytes within 5 seconds: 413, 408, 400); the shape (an `application/json`
  object with exactly a string `username` and a string `password`: 400); the lengths (a username
  of 1 to 256 bytes without control characters, a password of 1 to 1024 bytes: 400); the limiter
  (ten admitted attempts within a sliding minute; while ten are recorded every attempt is 429
  with `Retry-After`, a right password included, and only a 200 gives its place back); one read
  of the operator, its credential and its roles (503, 500); one Argon2 verification; then the
  session. An unknown username, an operator without a credential, a disabled operator and a
  wrong password get one 401 body with `WWW-Authenticate: Ngr-Session`, and each costs one
  verification (against a dummy hash made once from 32 random bytes when there is none to check). A stored hash that is
  not an Argon2id string is 500. Verifications run one at a time on the blocking pool.
- **The session.** A 200 answers `{"operatorId","username","displayName","roles"}` and sets
  `ngr_session` (43 base64url characters; `HttpOnly; SameSite=Strict; Path=/`, no `Max-Age`). The
  server keeps the token's SHA-256 with the operator, the tenant and the SHA-256 of the verified
  stored hash. Sessions a login request presents are ended, never adopted. A session ends 8 hours
  after login or 30 minutes after its last use, judged on both tokio's clock and the wall clock
  (exactly at the limit counts as ended); an operator keeps at most 16, and the next login drops
  the least recently used. A restart ends them all.
- **The session layer** sits on each operator route's method router (`MethodRouter::route_layer`),
  so 404 and 405 answer first. Then: a method other than GET or HEAD needs the pinned Origin
  (403); exactly one well-formed `ngr_session` among the request's cookies (other pairs are
  ignored; none is 401, a malformed or repeated one is 401 that clears it); the session, judged
  at the request's arrival (401, cleared and removed when it expired); one read of the operator's
  `disabled_at` and stored hash (503 keeps the session and does not refresh it); a disabled or
  deleted operator, or a stored hash whose SHA-256 differs from the session's, is 401 and ends it;
  a session removed meanwhile is 401. Only a request that passes refreshes the last use.
- **`POST /api/v1/logout`** needs the pinned Origin and an empty body, ends every well-formed
  token presented and clears the cookie: 204, with or without a session, and no database access.
  **`GET /api/v1/me`** answers the session's operator with its name and roles read at that
  request.
- **Logging.** At login the reasons `unknown_user`, `no_credential`, `disabled` and
  `wrong_password` (with the operator ID when there is one) and `login limited`; in the session
  layer `operator_gone`, `operator_disabled`, `no_credential` and `credential_changed`; `login`
  and `logout` at info. Every reason has its own gate, once a minute, so one never silences
  another. The password, the typed username of a failed login, the
  cookie, the token and the hashes are never logged.

## Creating a job

`jobs.rs`; the decisions are in ADR-477 and, for the vehicle lock, ADR-480.

- **`POST /api/v1/jobs`, in this order, the first step that applies answers.** The guard; the
  method (405 with `Allow: POST`); the session layer of "Logging in" (403 for the Origin, 401,
  503, 500), which answers before the body is read; the body (16384 bytes within 5 seconds: 413,
  408, 400, each closing the connection); exactly one `Content-Type` of `application/json` (400);
  exactly one `Idempotency-Key` of 1 to 128 bytes, each a visible ASCII character, compared as
  bytes (400); the JSON (one object of the eleven `JobRequest` names, each at most once, none
  null, of the right type, nothing after it: 400); the values (400); then one transaction.
- **The values.** `kind` is `acquire`, `writeSettings` or `actuatorTest` (the other five kinds are 400 "not
  supported"); `agentId` a lowercase hyphenated UUID; `vciId` 1 to 1024 bytes without a control
  character; `vin`, when present, well-formed (the agent's rule, `shared_proto::is_well_formed_vin`);
  `irDigests` 1 to 128 entries of 64 lowercase hex digits, in any order and with repeats (stored
  sorted and unique); `artifactDigest`, when present, 64 lowercase hex digits. `remote: true`, a
  non-empty `parameters`, an `executionWindow` and an `onSiteContact` are 400 "not supported";
  `remote: false` and `parameters: {}` count as absent. `startDeadline`, when present, is a
  string that `agent_events::epoch_seconds` reads (the grammar of the device time: upper-case `T`
  and `Z`, an offset of at most 15:59, one to nine fractional digits, a real date from the year 1,
  a second of at most 59), kept as UTC whole seconds with the fraction floored; anything else
  (not a string, null, a duplicate property included) is 400 with no database access. A 400
  means the request can never be valid; a 422 that the key is another request's, that the
  deadline is out of bounds or that a named object is not stored (next item).
- **The transaction** (read committed, 5 second lock and statement timeouts). (a) The row of
  `(tenant, key)`: when it exists, the same operator with an equal request hash is answered with
  the stored job (202) if the caller may still read it (the rule of `GET /api/v1/jobs/{jobId}`,
  ADR-567) and else with the 403 of `not_allowed` below; any other request is answered with 422
  and no data of the job, whatever the caller's permission (the key is judged before the
  creation's permission). (b) One read of the permission:
  the role `worker` with an empty scope (and, for an `actuatorTest` job, the role
  `actuatorTester` with an empty scope, ADR-558), an agent row of the session's tenant that is unrevoked,
  an allow-list row, and whether the process's key is the active `instruction_keys` row, with
  the database's clock (the second is rounded down). A refusal is one 403 document; the reason (`not_worker`, `not_actuator_tester`,
  `agent_unknown`,
  `agent_revoked`, `not_allowed`) goes to the log through its own gate. Then the deadline's
  bounds, when the request names one, against the issue time (the floor of this read's second):
  60 to 86400 seconds after it, both inclusive, else 422 with the Problem `code`
  `START_DEADLINE_OUT_OF_BOUNDS` (nothing written, the key unbound, no audit row, no lock). Then
  one read of what the job names (ADR-501): every named IR digest must have an `ir_documents` row
  of the kind `ecuDocument` of the session's tenant, else 422 with the `code` `DOCUMENT_NOT_STORED`, then each row's `actuator_test` mark must
  agree with the kind (every document marked for `actuatorTest`, none for another kind), else
  422 with `ACTUATOR_TEST_MISMATCH` (ADR-558), and the artifact digest,
  when present, an `artifacts` row of the tenant, else 422 with `ARTIFACT_NOT_STORED`, and that
  row's `software_version`, else 422 with `ARTIFACT_VERSION_NOT_RECORDED` (ADR-534); the
  documents are judged first, then the artifact's row, then its version, the problem names no
  digest, nothing is written and the key stays unbound. The read takes no row lock, since nothing deletes those rows. A key that is not the
  active one is 503 and one logged error, judged after these. (c) The kind's confirmation level is read from
  `confirmation_defaults` (ADR-488) with, for a level that has one, the end of its grace period
  (`statement_timestamp() + grace_seconds`); a kind without a row is 500 and nothing is signed or
  written, and a start deadline less than 10 seconds after that end is 422 with the `code`
  `START_DEADLINE_WITHIN_GRACE` (ADR-603), judged here, with nothing written and the key unbound. The ID (UUIDv7 from the database's milliseconds and ten random bytes) and the instruction (layout version 4, generation 1, the session's operator, the level read above, the
  sorted unique hashes, the artifact's recorded software version as its bytes when the job names
  an artifact, no plan, issued at the database's second, start deadline the request's
  second or, with none, 900 seconds later) are sealed; a signer's failure is 500 and nothing is written. (d) `INSERT ... ON
  CONFLICT (tenant_id, idempotency_key) DO NOTHING RETURNING`. On a returned row, and only
  then, the winner takes these steps in this order: the `audit_log` row (`jobCreated`, ADR-484),
  the vehicle's lock (next item), then the agent's unrevoked row and the active key's row,
  locked `FOR SHARE` before the commit, and the commit, so a revocation or a retirement waits for it or is seen; a row gone is a rollback
  and the 403 `agent_revoked` or the 503 for a key that is not active. The commit is the 202.
  The locks come after the insert so that an insert waiting behind another insert of the key
  holds neither row and does not block the agent's connect stamp. Between the insert and these
  locks a job that names a VIN takes the vehicle's lock (next item). (e) No row means another request inserted the key first: the row is read again and
  decided as in (a); a row that is gone again is 503. The conflict path takes no lock. Each lock wait is bounded by the 5 second `lock_timeout`
  (per wait, not per request); one past it, for example on an uncommitted insert of the same
  key, is 503.
- **The row and the answer.** The row holds the signed bytes, the key's ID, the sorted hashes as
  hex (`ir_digests`), the confirmation level (read in the same transaction from
  `confirmation_defaults` for the kind, step (c), ADR-488: `notifyOnly` for `acquire`,
  `gracePeriod` for `writeSettings` and `onSiteApproval` for `actuatorTest` as seeded; the server holds a `gracePeriod` job before delivery, see **The grace period** below, and the agent holds a job for `onSiteApproval` after delivery, ADR-564) and `request_hash`: SHA-256 over a tagged, length-prefixed
  encoding of the normalized request (kind, agent, VCI, VIN, hashes, artifact, and, only when the
  request names one, the name `startDeadline` and its normalized seconds, so that a request
  without it hashes as before and another deadline, or the field added or dropped, is another
  request: the existing 422), with the operator left out (the row's operator is compared). A
  replay is answered before the bounds are judged. A job whose VIN was deleted has no hash, so a
  repeat of its request is that 422 (ADR-604). The 202 body is the `Job`
  (`jobId`, `kind`, `state`, `progressPermille`, `confirmation.level`, `graceEndsAt` when the job
  had a grace period, and `failure.code` and
  `failure.procedureCode` when the job has a failure code, never the detail), built by one function
  from the row for a creation, a replay and a read, the last two showing the current state;
  `Cache-Control: no-store` and `Location: /api/v1/jobs/{jobId}`. The delivery queue sends the stored bytes (ADR-476).
- **The grace period** (design 6.3, ADR-603). The creation writes `jobs.deliver_after`, null for
  a level without a grace period. The queue's take, and the reads that share its conditions, leave a
  job with a `deliver_after` in the future, so it stays `received` with no attempt and no mark and a
  cancel ends it as a job never sent. The column outlives a restart. The `Job` shows it as
  `graceEndsAt`, also after the period.
- **The vehicle lock** (design 8.8, ADR-480). After the insert wins, a job with a VIN runs one
  `INSERT INTO vehicle_locks ... ON CONFLICT (tenant_id, vin) DO UPDATE ... WHERE expires_at <=
  now() RETURNING 1`. A new row, or an expired one replaced, is the take; no returned row means a
  live lock of another job, and the transaction rolls back (no job row, the key unbound) and
  answers 409 with a Problem whose `code` is `VEHICLE_LOCKED` and which names no holder, expiry
  or VIN. The row's `expires_at` is the instruction's start deadline (at most 24 hours after the
  issue time) plus `Kind::lock_secs` (acquire 600 s, writeSettings and actuatorTest 1800 s). The replace condition reads only the lock row, so a
  concurrent take of the same VIN waits for the other transaction and re-checks the row it left;
  a wait past the 5 second lock timeout is 503. A replay answers 202 before any lock is read,
  and a job with no VIN takes no lock. The take comes before the agent and key locks, so its wait
  holds neither. No sweeper removes expired rows: the next take replaces them, and a VIN deletion
  removes the VIN's row. A creation with a VIN also takes `vin_deletion::lock_for_creation`
  before the insert, while it holds no row lock (see "VIN deletion").
- **The audit row** (design 8.2.3, 4.3, ADR-484). The first statement after the job insert
  wins, before the vehicle lock is taken, in `audit.rs`: `INSERT INTO audit_log ... SELECT ...
  FROM jobs` for the job just inserted, so the row is the job's own values: tenant, operator,
  agent, job, `vin` (NULL when the job has none), the action `jobCreated` and the confirmation
  level, with the database's clock as `recorded_at`. The detail is the kind, `irDigests`,
  `artifactDigest` when there is one and `signingKeyId`; it holds no VIN, request hash,
  idempotency key or VCI ID. A count other than one row, or a failed insert, is 500 or 503 like
  any statement, and the transaction rolls back. A replay and every refusal (409, 403, 503) write
  none: they end before the insert or roll it back. The order is the insert, the audit row, the
  vehicle lock, the agent's lock, the key's lock, the commit. `audit_log` locked for more than
  the 5 second lock timeout is 503 with no job and the key unbound.
- **Not part of creation.** The request cannot set the execution window, remote execution, an
  on-site contact or parameters.
- **Logging.** `job created` at info with the job and operator IDs; each refusal reason, a
  key that is not the active one, a locked vehicle, a 503 and a 500 have their own gate, once a minute. The body,
  the idempotency key, the VCI ID and the VIN are never logged.

## Cancelling a job

`jobs.rs` (the route) and `cancel_requests.rs` (the delivery); design 5.3, ADR-568.

- **`POST /api/v1/jobs/{jobId}/cancel`**, behind the session layer. The path's ID and the read
  rule as for `GET` (the same 404), then the role `worker` with an empty scope, whatever the job's kind (403, logged once
  a minute as `not_worker`), then one row lock on the job (`FOR UPDATE`, in a read committed
  transaction with the 5 second timeouts). A finished job is 409 `JOB_FINISHED`, except one that
  is `cancelled` with its request recorded, which is a repeat. A request that is
  already recorded writes nothing. Otherwise a job that was never put on a connection (`received`,
  `delivery_attempts` 0, no mark, no delivery time) is set `cancelled` with its end time and loses
  its vehicle lock in one statement; any other job gets only `cancel_requested_at` and
  `cancel_requested_by`. Both cases set those two columns and write one `jobCancelRequested`
  row of `audit_log`, whose detail `endedByServer` tells them apart; the job the server ends also
  gets its `jobEnded` row, written after the request's. 202 with the `Job`, as a creation's, for
  the first request and every repeat.
- **What a recorded request changes.** The `Job` shows `cancelRequested` while the job is
  unfinished, while the `state` column keeps the agent's reports, so a later report cannot take
  it back and the expiry task and the retired-key sweep judge the row as before. A `reconcile`
  ends a sent, unacknowledged one as `cancelled` (see the delivery queue below), and a report that
  reopens a `needsOnSiteRecovery` job clears the request.
  The delivery queue's take leaves the job out, and no on-site approval token is issued for it.
- **The delivery task** is one of the hub's tasks, on with `Server::start`. A pass reads the
  unfinished jobs with a request whose agent is connected and unrevoked, at most 16 of each agent
  and 100 in all, and queues `cancelCommand` on the current connection. A due job this process
  never sent goes before any it sent, and those go the longest-unsent first, so more open cancels
  than a pass sends are all reached in turn; that order also ranks an agent's own jobs. Among jobs
  equal in it, each agent's first goes before any agent's second, the oldest request first. For
  the order it remembers, past the lease, the pass that last sent each job, and drops the jobs
  that are no longer open cancels. It
  remembers in memory the connection that took each one, and leaves it out while that connection
  is current and 90 seconds have not passed. A pass runs every 10 seconds, at once when a request
  is recorded, and after the delivery queue applies an agent's `reconcile`, which also makes that
  agent's jobs due, as does a job frame the delivery queue has just queued for an agent. In both
  cases only the commands queued before the reconcile was applied or the job frame was queued are
  forgotten: the hub numbers these wakes and each send, so a command queued since is not sent twice
  because the task acted on the wake late. After a restart of the server the memory is empty, so every open request is
  due. A failed pass is logged at most once a minute.

## The audit row of a job's end

Every statement that ends a job inserts its `jobEnded` row (design 5.6, ADR-596, `db/README.md`) as a
data-modifying CTE over the ended rows (`audit::insert_job_ended`), so the end and its row commit
or roll back together: the report's end (`agent_events`), the expiry task, the cancel of a job
never sent, `reconcile`, and the delivery queue's sweep of retired keys, too-large instructions and
refused commands. The report's end passes whether it changes the job's end, since a later
report may repeat an end it may replace; such a report writes no row, except the agent's `expired`
over the server's at a deadline, which makes the end the agent's. The report's row holds the
event's device time in `agent_reported_at`.

Ending a job therefore depends on `audit_log` (ADR-596): a lock on the table, or an attach of a
range partition that waits on the default partition, makes the ending statement wait and, past the
5 second lock timeout, fail. An end whose row cannot be written does not happen, and the
transaction that holds it rolls back whole: a delivery pass marks and queues nothing, a batch of
agent events is neither stored nor acknowledged, the answers written with a refusal stay unwritten,
and an expiry pass, a `reconcile` or a cancel ends nothing. The sweep and the expiry pass do not
run their statement with no tenant to end, that is, none with a job the pass may end (a retired
key, or a large instruction). The statements of `reconcile` and of an agent's report that ends a
job run whenever they are reached, and take their lock on `audit_log` even when they write no row.

## Routes

Every route is mounted through `Mounts::mount` in `lib.rs`, which records its method and path.
`tests/postgres/api_spec.rs` checks the recorded routes against `api/openapi.yaml` (and the
control route against `api/asyncapi.yaml`): an operation the server does not serve carries
`x-ngr-status: planned` there, and every other one must be served (`api/README.md`). The test
also refuses a route mounted any other way.

- `GET /api/v1/health` (`api/openapi.yaml`): runs `SELECT 1` on the pool. 200
  `{"status":"ok"}` when it succeeds within 2 seconds, otherwise 503 `application/problem+json`
  with no detail (the cause goes to the log, in a field named `external`). Both carry
  `Cache-Control: no-store`; no login.
- `POST /api/v1/agents/register` (`api/openapi.yaml`; `register.rs`; ADR-463, ADR-465): redeems a
  registration code. No login: the code and the agent key's proof authorize it. See
  "Registration" above.
- `POST /api/v1/agent/challenge` and `POST /api/v1/agent/session` (`api/openapi.yaml`;
  `session.rs`; ADR-466, ADR-467): the server's side of an agent's connection proof. See "The
  agent's connection proof" below.
- `GET /api/v1/agent/control` (`api/asyncapi.yaml`, `agentControl`; `control.rs`, `hub.rs`;
  ADR-466, ADR-468): the agent's WebSocket. See "The control channel" below.
- `POST /api/v1/login`, `POST /api/v1/logout` and `GET /api/v1/me` (`api/openapi.yaml`;
  `operator_session.rs`; ADR-469): the local users' login and the operator session. See "Logging
  in" above.
- `GET /api/v1/agents` (`api/openapi.yaml`; `agents.rs`; design 6.6, ADR-463, ADR-469): lists, for
  the operator of the session, the agents of its tenant that are not revoked and whose
  `agent_allowed_operators` rows name it, ordered by display name in byte order (code-point
  order of UTF-8, `COLLATE "C"`), then agent ID, without paging. No role is asked for (design
  6.6): the allow-list is the authorization. `online` is true while the hub of this
  process holds a control connection of the agent (not `last_seen_at`). `capabilities` is the
  stored report (`agents.capabilities`, written by the delivery queue, ADR-521 item 5), left out
  while `capabilities_at` is null, and when the stored value does not read as a report (logged, at
  most once a minute). Nothing is written.
- `POST /api/v1/jobs` (`api/openapi.yaml`; `jobs.rs`; ADR-477): creates an acquisition or a
  configuration write job behind the operator session. See "Creating a job" above.
- `GET /api/v1/jobs/{jobId}` (`api/openapi.yaml`; `jobs.rs`; design 6.8, ADR-469, ADR-567): answers the
  `Job` as its creation does, behind the operator session, with `Cache-Control: no-store`. It is
  read by an operator of the job's tenant whom `agent_allowed_operators` names for the job's
  agent; no role is asked for, the caller need not be the creator, and a revoked agent's jobs
  stay readable. Every other case (no such job, an ID that is not a lowercase UUID, another
  tenant's job, a caller not listed) is the same 404. A replay of a creation follows the same
  rule (ADR-567), except that a job whose VIN was deleted replays for nobody (422, ADR-604). A failed read is 503 (500 for a fault of
  the query or its row), each logged at most once a minute. Nothing is written, the audit log
  included.
- `GET /api/v1/jobs/{jobId}/result` (`api/openapi.yaml`; `job_results.rs`; design 6.8, ADR-571):
  answers the bytes of the job's `finished` `result` object of the ownership generation its stored
  instruction names, as `application/json` with `Cache-Control: no-store`, behind the operator
  session and under the job read's rule (the same 404). A readable job without such an object is
  404 `RESULT_NOT_AVAILABLE`, whatever its state. The object is read whole, at most 64 MiB
  (begin refuses a larger `result`), and its length and SHA-256 compared with the row before
  anything is sent: a mismatch, an object the store does not hold while the row, read once more, still names it, a
  larger recorded size, or a row or instruction that does not parse is 500; an object the retention
  pass removed in the meantime is the 404 above (ADR-590). Any other failed object-store read, or a server
  without a store, is 503. The answer carries `Content-Security-Policy: default-src 'none';
  sandbox`, since its bytes are the agent's. Two reads at most hold a result in memory, from the store
  read until the answer's bytes are dropped; one more is 503 with `Retry-After`. A warning names
  the job and the cause, at most once a minute per reason, never the content, digest or key.
  Nothing is written.
- `GET /api/v1/jobs/{jobId}/comm-logs` and `.../comm-logs/{generation}` (`api/openapi.yaml`;
  `comm_logs.rs`; design 8.11, ADR-601): what is known of the job's communication logs per
  ownership generation, and one stored log as `application/x-ndjson`, behind the operator session
  and under the job read's rule (the same 404). A generation without a finished `commLog` object
  is 404 `COMM_LOG_NOT_AVAILABLE`. A store that announces another length than the row records is
  500 before the answer. The body is streamed from the object store with the recorded
  size as `Content-Length`; its last piece is sent only once the length and SHA-256 matched the
  row, else the body ends with an error and a warning names the job and the cause. Two logs at
  most are sent at once, apart from the results' slots; one more is 503 with `Retry-After`.
  Nothing is written.
- `GET /api/v1/datasets/{datasetId}` (`api/openapi.yaml`; `datasets.rs`; design 4.3, ADR-583):
  answers the dataset's metadata with `values`, the job's result as uploaded, behind the operator
  session and under the job read's rule, judged on the dataset's job (the same 404, also for an
  unknown dataset or one of no job). Only the kind `procedure` is served. The object is read and
  verified as the result route does it (`JobResults::read_verified`), so a mismatch or a lost
  object whose row still names it is 500 (one the retention pass removed is 404, ADR-590), a failing store 503, and the two routes share the two read slots. A dataset is
  made by `datasets::settle_dataset`, which the transaction that completes a job
  (`agent_events`) and the one that finishes a `result` upload (`uploads`) both call with the
  job's row locked; `jobs.dataset_id` or `jobs.dataset_error` is what it wrote, and both show in
  the `Job` document. Nothing is written by the read.
- `POST /api/v1/jobs/{jobId}/cancel` (`api/openapi.yaml`; `jobs.rs`; design 5.3, ADR-568): asks
  for a job to be cancelled, behind the operator session. See "Cancelling a job" above.
- `POST /api/v1/jobs/{jobId}/on-site-approval-token` (`api/openapi.yaml`; `approval_tokens.rs`;
  ADR-559, ADR-562, ADR-580): gives an operator on the agent's allow-list the token for a job that
  waits for on-site approval (level `onSiteApproval`, not started, start deadline not reached, no
  approval recorded, no cancel asked for), behind the operator session. The body,
  `{"decision":"approve"}` or `{"decision":"refuse"}`, is signed into the token. It is read within
  the small-body bounds (408, 413) and judged before the job is looked up: 400 unless it is sent as
  `application/json` and is an object of exactly that string (`register::json_strings`, which the
  login route uses too). One read then judges 404 (no such job in the
  tenant), 403 (agent revoked or caller not listed; logged once a minute), 409
  `NOT_AWAITING_APPROVAL` and 503 (the instruction key is not the active one), in that order.
  The 200 holds `token`, `expiresAt` and `approvalPort`, the agent's `approval_port` or 8099 when
  it registered none (ADR-578). Nothing is written. The `onSiteApproved` or `onSiteRefused` audit row is written when the
  agent's `onSiteDecision` event is stored ("The control channel" below, `agent_events.rs`).
- `PUT /api/v1/documents/{sha256}` (`api/openapi.yaml`; `documents.rs`; ADR-500): stores an IR
  document, or an identification plan (`?kind=identificationPlan`, ADR-600), for the caller's
  tenant behind the operator session. See "Storing a document" below.
- `GET /api/v1/documents` (`api/openapi.yaml`; `documents.rs`; design 8.2.6, ADR-570): a page of
  the IR documents and identification plans of the caller's tenant, behind the operator session, with
  `Cache-Control: no-store`. The session layer answers first, then the query (400: at most one
  `limit`, digits from 1 to `documents::MAX_LIMIT`, 200, default `documents::DEFAULT_LIMIT`, 50,
  at most one `cursor` and at most one `kind`, nothing else, no percent decoding), then the permission (the role
  `worker` with an empty scope, else 403), then one read (503, 500 for a fault). The order is
  variant name then digest, both `COLLATE "C"`, a plan having the empty name (ADR-600); the read takes one row more than the limit to
  know whether `nextCursor` is written. The cursor is the unpadded base64url of the JSON array of
  the last document's variant name and digest, both held to what a row may hold before they reach
  the database. A refused query is logged at `debug`; the 403 and the database failures share the
  gates of "Storing a document". Nothing is written.
- `POST /api/v1/record-templates`, `GET /api/v1/record-templates` and
  `GET /api/v1/record-templates/{templateId}/versions/{version}` (`api/openapi.yaml`;
  `record_templates.rs`; design 4.3.1, ADR-584): the record-template store, behind the operator
  session. See "Record templates" below.
- `GET /api/v1/retention-settings`, `PUT` and `DELETE /api/v1/retention-settings/{kind}`
  (`api/openapi.yaml`; `retention_settings.rs`; design 4.3, ADR-587): the tenant's retention
  settings, behind the operator session. See "Retention settings" below.
- `POST /api/v1/vin-deletions` and `GET /api/v1/vin-deletions/{id}` (`api/openapi.yaml`;
  `vin_deletion.rs`; design 4.3, ADR-604): VIN deletion requests, behind the operator session.
  See "VIN deletion" below.
- `POST` and `GET /api/v1/datasets/{datasetId}/records`, `GET /api/v1/records/{recordId}`,
  `PUT /api/v1/records/{recordId}/items/{itemId}` and `GET /api/v1/records/{recordId}/history`
  (`api/openapi.yaml`; `work_records.rs`; design 4.3.1, ADR-585): the work records of a
  `procedure` dataset, behind the operator session. See "Work records" below.
- `POST` and `GET /api/v1/datasets/{datasetId}/annotations` (`api/openapi.yaml`;
  `annotations.rs`; design 4.3, ADR-586): the annotations of a `procedure` dataset, behind the
  operator session. `DELETE .../annotations/{annotationId}` deletes one (ADR-599). See
  "Annotations" below.
- `GET /api/v1/changes` (`api/openapi.yaml`; `change_feed.rs`; design 4.4, ADR-597): the change
  feed of work records and annotations, behind the operator session. See "The change feed" below.
- `GET /api/v1/comm-log-uploads/scope` and `POST /api/v1/comm-log-uploads` (`api/openapi.yaml`;
  `comm_log_uploads.rs`; ADR-508): show the scope of a request for jobs' communication logs and
  write the request for the scope shown, behind the operator session. See "The communication-log
  Web API" below.
- `POST /api/v1/agent/uploads`, `POST /api/v1/agent/uploads/{uploadId}/parts/{part}`,
  `GET /api/v1/agent/uploads/{uploadId}` and `POST /api/v1/agent/uploads/{uploadId}/complete`
  (`api/openapi.yaml`; `uploads.rs`; ADR-493): the data channel's begin, part URL, status and
  completion. See "The data channel" below.
- `POST /api/v1/agent/downloads` (`api/openapi.yaml`; `downloads.rs`; ADR-497): a presigned GET
  URL for a job's IR document, artifact or identification plan, or an offline kit's documents and
  plan. See "The download route" below.

## The data channel

`uploads.rs` serves begin, the part URL, the status and the completion (ADR-493 items 1 to 8 and 15 to 23). The
routes are built from `AppState::uploads` (`uploads::Backend`: the object store, which is `None`
on a server without `[object_server]`, and the part size), so a store set after the router is
built does not reach them; `Server::start` passes the store it opened, and tests use
`Server::bind_with_store`.

A request is judged in this order: the guard, the method (405), the body (4 KiB, within 5
seconds: 413, 408, 400; the part URL and the status take no body), the shape (400), begin's length
(over 4 GiB, or a `result` over 64 MiB, ADR-571: 413), the token (401 with `WWW-Authenticate: Bearer`, the same answer as for control
and for a revoked or missing agent row), the agent's row (a revoked or missing row drops the
agent's tokens; 503 when it cannot be read), the job or the upload (404, also for another
agent's or tenant's), the request against the row (a part past the count 400, a row that is not
`open` 409 with its `state`) and the store (503, or 500 for a stored key or upload ID that does not
parse and for a store without randomness). Begin compares the declared generation with the one in
the job's stored instruction (404 on a difference) and does so in any job state. For kind
`commLog` it then reads the row of the declaration, and when none exists, or the row is an
`open` one of the calling agent that the begin would replace, it requires a
`comm_log_requests` row of the calling agent for the job and generation in a state other than
`refused`, `expired` included (`uploads::is_requested`, in the lookup's transaction): none is a
404, the answer for an unknown job, with nothing begun in the store (ADR-508). A repeated begin of
an existing row is answered from the row whatever the request's state has become, and kind
`result` needs no request. One function judges a row against the declaration for every read
(`Row::verdict`): the same declaration is 200; another declaration of the calling agent's `open`
row is replaced (ADR-526); a `finished` row of another declaration and another agent's row are
409; everything else is 503: a `completing` row, and an `open` row of another declaration found on a re-read.
A begin that would start an upload (no live row, or a replacement) is refused with 409 and starts
nothing once the job, generation and kind have started `MAX_UPLOADS` (8) uploads, counting their
rows in every state but `removing` (ADR-590) over the `job_objects_slot` index. The count is read in the lookup's
transaction, after a `commLog`'s request is judged, so a begin already over the cap calls no
store, and again in the insert's transaction under an advisory lock named by the slot, which
orders a slot's inserts; a begin refused there aborts the upload it began (ADR-531). Either count
refuses only when the slot's live row, read in the same statement, is none at the insert, or the
one the lookup judged: a live row answers first, so a racing begin of the same declaration gets
its 200. The replacement, on the
first read only, begins the new store upload, moves the old row `open` to `failed` by its ID
(`transition`, committed), inserts the new row, and then deletes the old store upload; a failed
delete is a warning and the answer stays 201. Everything from the store's `begin` on
(`uploads::begin_stored`) runs as a task of the hub that the request awaits, so a request
dropped meanwhile (a closed connection) does not leave an upload that no row names or a
replacement half done. The stop waits for the task within the grace period and cuts it after.
A begin that reaches its task after the stop began is dropped unrun by the hub and answers 503;
one cut at the end of the grace period gets no answer, since the server aborts the request's
connection before the hub's tasks, and any store upload it leaves without a row is left to the
unfinished-upload cleanup. A task that panics answers 500, or 503 once the stop has begun. The request rows are written by the communication-log Web API and by the communication-log task (below). Every
database call is a short transaction of its own, and none is held while the store is called; the row is
inserted with `ON CONFLICT ... DO NOTHING` on the partial unique index, and the loser of a race
deletes the upload it began and answers the winner's row (200 for the same declaration, 409 when the winner's row of another
declaration has finished meanwhile, else 503).

The status counts the leading parts the store lists with the expected size. The part size of a row
is the 5 MiB the server had when the row was begun (`uploads::PART_BYTES`; the test override is
`Backend::with_part_bytes`). A status that finds the store without the upload reads the row once
more and answers the state it is in when it is no longer `open` (a completion moved it on). A row
that still is `open` goes to the upload's completion task (`hand_over`: `Completer::completion`
with `Start::Request`, so the registry joins it to a task a request or the pass runs), and the
status waits for the outcome through `wait_outcome`, which the complete route uses too, at most
the backend's `complete_wait`. It answers 200 in its usual shape with the state the task wrote
(`finished`, `failed`, or `open` with a fresh listing's `partsHeld`, which the agent requires of
an `open` answer) or `completing` when the wait runs out; an error outcome is the complete
route's 503 or 500, and the row is as the task left it (`completing` once its compare-and-set
was made), for a repeat, a request or the pass to finish (ADR-493 item 30). The status route (and
`HEAD`, which axum serves through the `GET` handler) can thus write the row.

**The download route.** `downloads.rs` serves `POST /api/v1/agent/downloads` behind the same guard
and from the same `uploads::Backend`; the token and the agent's row are judged by the code the
upload routes use (`agent_caller.rs`). The order is the guard, the method (405), the body (4 KiB,
within 5 seconds: 413, 408, 400), the shape (`jobId` and `generation`, or `kitId` in their place,
then `kind` and `sha256`; any other, duplicate or null member, or both forms, is 400), the token and the agent's row (401, 503 or 500 as for the
uploads), then the job or the kit. A kit (ADR-615) is a row of `offline_kits` of the caller's
tenant and agent whose `expires_at` is after the database's clock; it names its
`document_digests` and the documents of its plan as `document`, its `plan_digest` as `plan` and no
artifact. No part of the server writes `offline_kits` yet. A job: unknown or another agent's or tenant's, an instruction generation other
than the request's, a digest the stored instruction does not name (a `document` among its
document hashes, an `artifact` as its artifact hash; for an identification instruction with a
plan hash, that digest as a `plan` and as a `document` the digests
`identification_plan_documents` holds for the tenant and that plan, ADR-600) and a digest with no
`ir_documents` row of the kind asked for, or `artifacts` row, for the tenant are all one 404 with
one body. A stored instruction that does not
decode and a stored key that does not parse are 500; no store is 503. The job's state plays no
part. The answer is 200 with the URL, the `certificatePin` of the object server and `expiresInSecs: 60` and `Cache-Control: no-store`; the
route writes nothing and calls the store for no I/O. Nothing logs the URL, the token, the digest or
the body (ADR-497 items 1 to 5). Its log gates are its own, apart from the upload routes', and
every reason has one: the database unavailable (503), a statement that failed (500), the store, an
instruction that does not decode, a named object with no row and a key that does not parse, so a
flood of one (a caller can make the no-row warning at will) cannot silence another.

**Completion.** The handler only reads: after the body, the token, the agent's row and the upload
(404), a `finished` row is answered 200 and a `failed` row 409 with `state: failed`; a missing
store is 503 and a row that does not parse 500. Otherwise it joins or starts the upload's
completion task, kept in a registry inside `Uploads` (tenant and upload ID to a `watch` of the
outcome, get-or-insert under one lock) and adopted by the hub (`Hub::adopt`, never called with the
registry's lock held), so the task outlives the request, and the stop ends it at once (a `select!`
against `Hub::stopping`); a guard built before the task's future removes the entry however the
task ends. The task moves the row from `open` to `completing` by a compare-and-set in a
transaction of its own (no row changed: a `completing` row is verified, any other state is the
outcome), calls the store's `complete` with no transaction open and makes one write conditional
on `state = 'completing'`. The store's answer maps to the outcome (ADR-493 item 19): success is
`finished` with `finished_at` (200); a part problem (`NoParts`, `MissingPart`, `PartTooSmall`,
`PartsLengthMismatch`, `PartsChanged`, `ObjectTooLarge`) returns the row to `open` (409 with
`state: open`); `HashMismatch`, `LengthMismatch` and `NotFound` make it `failed` (409 with
`state: failed`; the store has already deleted what was left, the route deletes nothing); any
other error, a failed delete included, writes nothing and answers 503 (`Random` 500), and a
database failure answers 503 or 500 with no further write. A request waits for the outcome at
most `uploads::COMPLETE_WAIT` (20 seconds; the test override is `Backend::with_complete_wait`)
and then answers 202 `{"state": "completing"}`; a task that ended with no outcome (a panic, the
stop) answers 503 and the row stays as it was. The next request resumes a row the stop cut, and so
does the completion pass.

**The dataset of a result (ADR-583).** A store success for a `result` is not yet `finished`: the
completion task first reads the object back (`storage::read_whole`), compares its SHA-256 with the
row and judges it (`datasets::judge`), in a blocking task and one result at a time in the server,
with no transaction open. A read that fails or a digest that differs writes nothing and answers
503; the row stays `completing` for a repeat or the pass. An identification job's result and one
over 64 MiB are not judged, and neither is a communication log. The final write then locks the
job's row (`datasets::lock_job`), moves the object's row to `finished` with its `verdict` and, when
that changed a row, runs `datasets::settle_dataset`, in one READ COMMITTED transaction. The store
of the agent's events runs READ COMMITTED too and calls the same function after it ends a job as
`completed`. `settle_dataset` writes only for a `completed` job that is no identification job and
has neither `dataset_id` nor `dataset_error`, and whose instruction's generation has a `finished`
result with a verdict: the dataset, its `vmstate/1` chunk and `dataset_id` for `ok`, else
`dataset_error`. A stored instruction that does not decode writes nothing and is logged after the
commit.

**The completion pass (`uploads::run_completion_pass`, ADR-493 item 29).** One task of the hub's
set, adopted by `Server::run` beside the revocation pass when the backend has a store. The routes'
`Uploads` and the pass each hold a `Completer` (the pool, the hub, the registry and a log gate for
each warning reason); the registry (`uploads::Completions`) is the server's own, built in
`Server::bind_with_store` and handed to the router's state and to the pass, so a pass and a
request for one upload join one task and two servers never share one. A pass runs as the task starts and then every `uploads::PASS_PERIOD` (60 seconds; the test
override is `Backend::with_completion_pass_period`), a missed tick giving one pass. It reads the
100 oldest `completing` rows of all tenants (`created_at`, then `id`) in a read-only transaction
that ends before any store call, then takes them one at a time: it starts the upload's completion
task, or joins the running one, and waits for its outcome, which is item 19's (`finished`,
`failed`, `open`, or `completing` kept on a store or database error until the next pass). No grace
period: every `completing` row is taken, including that of an agent revoked since (the object was
declared and its completion requested while the agent was authorized). A pass's task only resumes
a row that is still `completing` (it makes no `open` to `completing` compare-and-set): a row a
request returned to `open` since the pass read it is left, the task ends with no outcome (a joined
request answers 503 and repeats), and a `finished` or `failed` row is that state's outcome. A row whose key, upload ID, part size or digest does not
parse is skipped and left as it is, with a rate-limited warning that names nothing; the pass
writes nothing for it. A failed read warns with the SQLSTATE only and the next pass retries. A
task that ends without an outcome (a panic, or the `open` row above) leaves its row to the next
pass and the pass goes on with the next row. The stop ends the pass in its wait and in its work,
so `Server::run` sees the hub's set empty.

**The cleanup of unfinished uploads (`upload_cleanup::run`, ADR-533).** One more task of the hub's
set, adopted beside the completion pass when the backend has a store. It runs a pass as it starts
and then every `upload_cleanup::CLEANUP_PERIOD` (1 hour; the test override is
`Backend::with_cleanup_period`), a missed tick giving one pass, and ends at the stop in its wait and
in its work. A pass lists the store's unfinished uploads (`MultipartStore::list_unfinished`) and
aborts, with `MultipartStore::delete`, the key of each upload that was initiated at least
`upload_cleanup::UNFINISHED_AGE` ago (24 hours; the test override is `Backend::with_cleanup_age`)
and that no live row names. A key with one younger upload stays. The age keeps out of reach the
upload a begin has started and not yet written a row for. A row names a key when it is in
`artifacts` or `ir_documents`, or in `job_objects` in any state but `failed` and `removing` (ADR-590; a `removing` row's key is the retention sweep's to delete): a failed row's upload
is never used again, and the abort of a replaced upload that failed (ADR-526) is left to this pass.
The rows are read after the listing, 500 keys at a time with `storage_key = ANY(...)`, across
tenants (the keys are unique), in a read-only transaction with the statement timeouts that ends
before any store call. It writes nothing to the database. A failed abort is a rate-limited warning
with the store's (fixed-text) error and the pass goes on; a failed listing or read warns (the
SQLSTATE only for the database) and ends the pass, and the next one tries again. A pass logs one
line with the counts of aborted, failed, named and young keys, and a warning with the count of
listed uploads the store left out as not its own (`skipped`) when it is nonzero. `Backend::cleanup_passes`
counts the ended passes for tests.

Never logged: the token, the body, the digest, the job, an object key, an upload ID, a URL and the
text of a database error (the SQLSTATE only).

- `GET /api/v1/offline-kit/documents`, and `PUT` and `DELETE
  /api/v1/offline-kit/documents/{sha256}` (`api/openapi.yaml`; `offline_kit.rs`; design 5.7.2,
  ADR-612): which stored documents the tenant's offline kits carry, behind the operator session.
  See "Offline-kit marks" below.

## Offline-kit marks

`offline_kit.rs`; ADR-612. All three routes need the role `admin` with an empty scope (else 403),
judged before the name and again in the writing transaction. A mark is the column
`ir_documents.offline_kit`. `PUT` answers 200 with the digest and kind, `DELETE` 204, and the list
200 with the marked documents.

- **Check at marking.** A document that is not marked yet is read from the object store and
  judged by the check the agent applies to it in a kit: `diag_ir::policy::check_kit_procedure`
  for an ECU document, and `diag_ir::plan_check::check_plan` over the plan and every document it
  names for an identification plan. A refusal is 422 `OFFLINE_KIT_DOCUMENT_REFUSED` with the
  reason in `detail`. At most two checks run at once; another is answered 503 with
  `Retry-After`. A store failure is 503, and a stored object that is not what its row says is
  500. Marking a marked document reads nothing.
- **One plan.** A tenant has at most one marked plan (a partial unique index). Marking another
  unmarks the earlier one in the same transaction; changes of one tenant's marks take turns
  through an advisory transaction lock.
- **Audit.** Each change writes `offlineKitDocumentMarked` or `offlineKitDocumentUnmarked` with
  the digest and kind, and for a replaced plan the digest it replaced, in the same transaction.
  A request that changes nothing writes none.

## Storing a document

`documents.rs`; the decisions and the table of the route's answers (R1 to R24) are in ADR-500.
The route is built from `AppState::uploads` for the object store, like the data channel's, so a
store set after the router is built does not reach it; its slots and log gates are its own.

- **`PUT /api/v1/documents/{sha256}`, in this order, the first step that applies answers.** The
  guard; the method (405 with `Allow: PUT`); the session layer of "Logging in" (403 for the
  Origin, 401, 503, 500); the path (64 lowercase hex digits, else 400); the query (nothing, or one
  `kind` of `ecuDocument` or `identificationPlan`, else 400); exactly one `Content-Type`
  of `application/octet-stream`, parameters allowed (400); the declared length (over
  `documents::MAX_BYTES`, 16 MiB, 413, and exactly 16 MiB passes); the permission (the role
  `worker` with an empty scope, as job creation needs, else 403); the slots (two stores at a
  time, `documents::MAX_CONCURRENT`; a third is 503 with `Retry-After: 5`); the body (413, 408
  after `documents::BODY_TIMEOUT`, 30 seconds, and 400; the test override is
  `Backend::with_document_body_timeout`); then the work below. Every refusal up to the body
  closes the connection and leaves the body unread.
- **The work.** The body is hashed (off the runtime's threads) and compared with the path
  (`DIGEST_MISMATCH`, 400, even when a row exists). A row of the tenant for the digest is a 200
  when it is of the request's kind, with no parse, no store call and no write, and 409
  `DOCUMENT_KIND_CONFLICT` when it is not. For a plan, `IdentificationPlan::decode` must accept the
  body (`INVALID_IR_DOCUMENT`, the cause logged) and every document it names must be an
  `ecuDocument` row of the tenant (409 `PLAN_DOCUMENTS_MISSING` with `missing` and
  `missingCount`); the transaction
  below also writes `identification_plan_documents` (ADR-600). For a document,
  `load_ecu_document` must accept the body
  and its metadata must be within bounds (`INVALID_IR_DOCUMENT`, 400): a variant with a name, every
  text at most 256 bytes without a control character, at most 1024 part numbers and 1024 software
  versions. The row also records whether the procedure program declares itself an actuator test
  (`actuator_test`, ADR-558); the loader treats the procedure as opaque bytes, so a document
  whose procedure is absent or is not exactly one program is stored without the mark. Then, with
  no transaction open, `begin`, `put_part` (part 1) and `complete`, which
  reads the object back. A store failure up to there is 503 (500 for `Random`) and deletes the
  object, best effort. Last, one transaction inserts the row (`extension_id` NULL) with
  `ON CONFLICT (tenant_id, digest) DO NOTHING`, guarded by `NOT EXISTS` on the key in `artifacts`,
  `job_objects` and `ir_documents`, and the `documentStored` audit row (`audit::document_stored`: operator,
  detail with the digest, the size and the kind), then commits: 201. No row inserted means either a
  concurrent store won (the row is there: the object is deleted, 200) or the guard held the key back
  (500, the object kept, since it may be another row's). A statement that fails before the commit
  rolls back and deletes the object (503, or 500 for a fault in this code). A commit that fails
  has an unknown outcome: 503 and the object is kept.
- **The answer** is `{"sha256": <name>}` with `Cache-Control: no-store`, 201 for the store that
  wrote the row and 200 otherwise, with no `Location`. A problem carries a `code` for
  `DIGEST_MISMATCH`, `INVALID_IR_DOCUMENT`, `DOCUMENT_KIND_CONFLICT` and
  `PLAN_DOCUMENTS_MISSING`; the last lists the first 100 of the plan's missing document hashes, in
  the plan's order, with their total in `missingCount`, and no problem repeats another value of
  the request.
- **Logging.** Each reason has its own gate, once a minute: the refusal of a caller without the
  role (the operator's ID), the database unavailable, a statement that failed, the store, a key
  another table holds, an object that could not be deleted and a body that is no plan (whose
  reason may name one of the plan's identifiers or document hashes). `document stored` is logged
  at info with the operator's ID. The body, the digest, a key and an upload ID are never logged.

## Record templates

`record_templates.rs`, with the shape and rules of a template in `record_templates/template.rs`
(design 4.3.1, ADR-584).

- **`POST /api/v1/record-templates`, in this order, the first step that applies answers.** The
  request guard, the method (405), the session layer (403 for the Origin, 401, 503, 500); the
  permission (the role `admin` with an empty scope, else 403, logged once a minute, before the
  body is read); the body (at most `record_templates::MAX_BODY`, 64 KiB, 413; within 5 seconds,
  408; broken, 400); the Content-Type (`application/json`, else 400); the template
  (`template::judge`, 400 `INVALID_RECORD_TEMPLATE`, the cause logged at `debug`); then one
  READ COMMITTED transaction (503, 500): an advisory lock on the tenant and ID, the latest
  version, and either 200 with it when it holds the same bytes, or the insert of the next version
  with its `recordTemplateStored` audit row and 201.
- **The reads** ask for no role. `GET /api/v1/record-templates` answers the latest version of
  each ID of the tenant, in byte order, without bodies and unpaged. The version read answers the
  stored text as it is; a path that names no version of the tenant's is one 404.

## Retention settings

`retention_settings.rs` (design 4.3, ADR-587).

- **Requests**, all three for the role `admin` with an empty scope, in this order, the first step
  that applies answers: the request guard, the method (405), the session layer; the permission
  (403, logged once a minute); the kind (only `jobResult`, else 404); for `PUT`, the body (at
  most `retention_settings::MAX_BODY`, 1024 bytes, 413; 408; broken, 400), the Content-Type and
  an object of exactly the integer `months` (else 400), its bounds 1 to 1200 (422
  `RETENTION_MONTHS_OUT_OF_BOUNDS`); then one READ COMMITTED transaction (503, 500) that takes
  the setting's exclusive lock, judges the permission again, and either finds the setting as
  asked and writes nothing, or writes it, recomputes the jobs' and then the datasets' dates and
  writes the `retentionSettingChanged` audit row. `PUT` answers 200 `{kind, months}`, `DELETE`
  204. `GET` answers 200 `{"settings":[{kind, months}]}` with the kinds that are set.
- **A new end of a job.** Code that writes `jobs.finished_at` writes `retain_until` with the
  macro `job_retain_until!` in the ending statement, after taking the shared lock
  (`lock_shared`, or `lock_shared_each` for several tenants) before it locks any job's row, as
  ADR-587 items 4 and 5 order it. A pass that does not know the tenants beforehand reads them
  without locking and ends only jobs of those it locked.
- **The recomputation** runs inside the 5-second statement timeout; a tenant with 200,000 ended
  jobs or fewer can already exceed it and gets 503 with nothing changed (ADR-587 Consequences).

## Removal of expired datasets

`dataset_retention.rs` (design 4.3, ADR-588). One task of the hub's set, spawned by `Server::run`
when it is on (`Server::start` turns it on; `Server::bind` leaves it off, and a test turns it on
with `with_dataset_retention`, whose `retention_pass::Settings` also set the period, the batch limit
and the counters a test waits on). The first pass runs at once, then one every
`retention_pass::PERIOD` (1 hour), a missed tick giving one pass. A pass reads the tenants that
have a dataset with `retain_until` before the UTC date and, for each, removes batches of at most
`retention_pass::LIMIT` (1000), oldest date first, while a batch locked that many and removed at
least one. A batch is one READ
COMMITTED transaction with the 5-second timeouts: the shared retention-setting lock, the datasets
(`FOR UPDATE SKIP LOCKED`), their jobs' rows (`FOR NO KEY UPDATE SKIP LOCKED`; a dataset whose
job is held is left, its own row staying locked until the batch ends, so a creation for it waits
that long), the delete with the mark on the jobs, the delete of the removed datasets' change-feed
rows, and the `retentionRecordsRemoved`
audit row. A failed batch writes nothing, ends that tenant's part of the pass and is one gated
warning (60 seconds); the next pass tries again. The stop ends the task in its wait and in a
batch, which rolls back, before the pool closes. A pass that removes something logs the count at
info. `dataset_retention::remove_expired` runs one pass for a test.

The ingest (`datasets.rs`) has `dataset_removed_at IS NULL` in every condition that selects the
job, so a marked job gets neither a dataset nor a `dataset_error`.

`retention_pass.rs` holds what this pass and the next share: the period, the limit, the
`Settings`, the task's loop and its stop, the start of a batch (READ COMMITTED, the timeouts, the
shared retention-setting lock) and the gated warning of a failed batch.

## Removal of a job's failure detail and events

`job_retention.rs` (design 4.3, ADR-589, ADR-590). A second task of the hub's set, run and stopped as the
dataset pass is (`Server::start` turns it on, `Server::bind` leaves it off, a test turns it on with
`with_job_retention`; `job_retention_enabled` tells). A pass takes each tenant with a `jobResult`
setting in turn. First come batches of at most 1000 jobs whose `retain_until` is before the UTC date
and whose `details_removed_at` is NULL, found through the partial index `jobs_details_due` on
`(tenant_id, finished_at, id)` and locked `FOR NO KEY UPDATE SKIP LOCKED`. Each moves their `open` uploads
begun more than 24 hours ago to `removing`, keeps the jobs left with no `open` or `completing`
upload, locks the kept jobs' `procedure` datasets (waiting, so the dataset pass and this one cannot
keep leaving each other's rows), moves their `finished` and `failed` uploads to `removing`, deletes
their `comm_log_requests` rows, removes their datasets with `dataset_retention::remove_datasets`,
deletes their events, nulls their `failure_detail`, sets the mark and commits when it marked a job,
also when it removed nothing. A job it did not keep stays unmarked for a later pass. Each batch starts after the last job the previous batch of the pass locked, by `(finished_at, id)`, and the jobs' batches go on while one was full, so jobs left waiting do not hold up the ones behind them. Then come batches of at most 1000 receipt-dated events (no `job_id`, no job row of the
tenant, or a marked job), locked `FOR UPDATE OF e SKIP LOCKED`. A tenant's part goes on while a batch
was full. The pass sweeps the `removing` rows of every tenant as it starts and after the tenants'
batches, in pages of 500 read outside any transaction, starting after the row where the last pass stopped: for each row it calls
`MultipartStore::delete` (which aborts the key's uploads; a missing object is no error) and then
deletes the row. Three store failures in a row end that sweep, under a warning gate of its own, and
a pass that left a row counts as failed; a server without a store sweeps nothing and the rows wait.
No reader, upload route, completion or count sees a `removing` row, and a result or dataset read
that finds its object gone reads the row again and answers 404. A begin locks the job's row `FOR
SHARE` in the transaction that inserts its row and answers 404 for a marked job, aborting the upload
it started; both log-request writes lock the jobs `FOR SHARE` in ID order and answer 422
`JOB_RETENTION_PASSED`. A batch that removed something writes one `retentionJobDetailsRemoved` audit row, whose detail
also counts `objects`, `commLogRequests`, `datasets`, `workRecords` and `annotations`. A
failed batch is undone whole, ends that tenant's part and is one gated warning. `agent_events.rs`'s
move, reopen and end statements clear the mark, so a job opened or ended again is taken again at its
new date (none of them runs for a job whose VIN was deleted, ADR-604). No deletion touches `agent_event_cursor`. The removal of a set of jobs' details is
`remove_job_details`, which the VIN deletion calls too.

## VIN deletion

`vin_deletion.rs` (design 4.3, ADR-604).

- **Requests**, both for the role `admin` with an empty scope, in this order: the request guard,
  the method (405), the session layer; the permission (403, logged once a minute); for `POST`, the
  body (at most `vin_deletion::MAX_BODY`, 1024 bytes, 413; 408; broken, 400), the Content-Type and
  an object of exactly the text `vin` (else 400), then its form (400 `Invalid vin`); for `GET`, the
  ID (404). The serde error of a refused body is not logged, since it can quote a VIN. `POST` is
  one READ COMMITTED transaction: it judges the permission again, takes the advisory lock of the
  tenant and VIN exclusively (a creation of a job with a VIN takes it shared until it commits, so
  no job created before is missed), inserts the request unless the
  VIN has one in progress (`ON CONFLICT DO NOTHING` on the partial unique index), and for a new
  one records its target jobs and the `vinDeletionRequested` audit row. It answers 202.
- **The task** is one of the hub's set (`Server::start` turns it on, `Server::bind` leaves it off,
  a test turns it on with `with_vin_deletion`; `vin_deletion_enabled` tells). It passes at start
  and then every `vin_deletion::PERIOD` (10 seconds), with `retention_pass`'s loop, stop and
  `Settings`; `limit` is the page of jobs it reads at a time and the rows of one completion batch. `vin_deletion::delete_requested`
  runs one pass for a test.
- **A pass** takes each request in progress: every ended target that is not done, in a
  transaction of its own (`retention_pass::begin_batch`, the job `FOR NO KEY UPDATE SKIP LOCKED`,
  `job_retention::remove_job_details`, the audit rows, the job's columns, the target's `done_at`
  and the request's counts). An audit row copies a job's VIN only under the job row's lock
  (`audit.rs`, ADR-604 item 5), so a writer and the redaction of a job do not pass each other. A failed job is warned about (once a minute, with no VIN) and the
  others go on. Then it sweeps the `removing` rows with the retention sweep, and last judges each
  request: `waiting`, `pending`, or the completion of ADR-604 item 5, in as many transactions as
  the datasets and audit rows without a job take, `limit` of each at most in one.
- **A redacted job** has no `signed_job`: `uploads::stored_instruction` answers `Redacted`, which
  a result read takes as no result and the upload and download routes as no job, and the
  communication-log scope shows generation 1 and judges the job as one whose details were removed.
  It is also final: `job_state::decide` answers `AfterDeletion` for any report but `received`,
  which `agent_events.rs` records as a `jobReportAfterVinDeletion` audit row, and after the commit
  `job_queue.rs` warns and, when the reported state is not an end and the server had ended the
  job at its deadline, queues one `cancelCommand`; a recovery run on a `needsOnSiteRecovery` job
  is never cancelled (ADR-569, ADR-604).

## Work records

`work_records.rs` (design 4.3.1, ADR-585).

- **Access.** `datasets::readable_job` is the read rule, shared with the dataset read; creating
  and writing an item also need `worker` with an empty scope. A caller who cannot read the
  dataset gets `jobs::no_such_job`.
- **`POST /api/v1/datasets/{datasetId}/records`, in this order, the first step that applies
  answers.** The request guard, the method (405), the session layer; the dataset ID (404); the
  read rule (404) and the role (403) in a transaction of their own; the body (at most
  `work_records::MAX_BODY`, 4096 bytes, 413; 408; broken, 400); the Content-Type and the body
  (exactly `recordId`, `templateId` and `templateVersion`, the ID a UUIDv7, else 400); then one
  READ COMMITTED transaction (503, 500): the access again, with the job's row locked
  `FOR SHARE` and then the dataset's `FOR KEY SHARE`; the template version (422 `RECORD_TEMPLATE_NOT_STORED`); the insert
  `ON CONFLICT DO NOTHING`, tried once more when it made nothing and no record has the ID (the
  record that held it may have gone with its dataset). An insert that made nothing answers 200 for a record of the same ID,
  dataset and template version, 422 `RECORD_ID_IN_USE` for the ID on another, and 409
  `RECORD_EXISTS` when the place is another record's. A made record commits with its
  `workRecordCreated` audit row and 201.
- **The reads** ask for no role and write nothing. The list is by creation time, then ID, without
  items and unpaged; the read of one record carries the items that have a row, in the byte order
  of their IDs. The history is by edit time, then item ID, then item version, unpaged.
- **Verdicts and completeness** (ADR-602). `work_records/judgement.rs` is the rule; the write
  judges with it, and `work_records/document.rs` judges an item that has no stored verdict and
  adds `complete`, `missingRequired` and `failed` (in a list, `complete` and `failedCount`) to a
  record. A record's document, its items and its template version come from one statement, so a
  concurrent write cannot make them disagree. The stored values pass through as the database's
  text. A template version that does not read back is a 500, logged, for the record, the list and
  a creation's answer. The history answers the stored verdicts only.
- **`PUT /api/v1/records/{recordId}/items/{itemId}`, in this order, the first step that applies
  answers** (`work_records/item.rs`). The request guard, the method (405), the session layer; the
  path (404); the read rule (404) and the role (403) in a transaction of their own; the body (at
  most `work_records::item::MAX_ITEM_BODY`, 65536 bytes, 413; 408; broken, 400); the
  Content-Type and the body (`baseVersion`, `value` and optionally `reason`, at most 1000 scalar
  values, else 400); then one READ COMMITTED transaction (503, 500) that first locks the record's
  row `FOR UPDATE`, which orders the writes of a record and keeps a removal of its dataset
  waiting: the access again; the record's template version, read back as a template (500 when it
  does not); the item (404 `NO_SUCH_ITEM`); an item with `autoFill` or of type `attachment`
  (422 `ITEM_NOT_WRITABLE`); the value, by `work_records/value.rs`, which every writer of
  work-record values is to use (422 `INVALID_ITEM_VALUE`); the stored item: an `autoFilled` row
  (422 `ITEM_NOT_WRITABLE`), the same value (200, nothing written), another `baseVersion` (409
  `STALE_ITEM_VERSION`), a numeric value that changes without a reason (422 `REASON_REQUIRED`).
  An applied write stores the item with its verdict, its history row with the same verdict and the
  record's next version together.
- **Numbers** are stored as the value they denote: the body's text is parsed with round-trip
  precision (serde_json's `float_roundtrip`), so a value written back as it was read is the same
  value.

## Annotations

`annotations.rs` (design 4.3, ADR-586, ADR-599).

- **Access** is that of a work record; the role check, the refusals and the body reading are
  `work_records.rs`'s.
- **`POST /api/v1/datasets/{datasetId}/annotations`** is judged in the order of a record's
  creation, with a body of at most `annotations::MAX_BODY`, 65536 bytes: `annotationId` (a
  UUIDv7), `target` (one line) and at least one of `text` and `verdict`, neither string white space
  alone, else 400. One READ COMMITTED
  transaction judges the access again with the job's row locked `FOR SHARE` and then the
  dataset's `FOR KEY SHARE`, inserts
  `ON CONFLICT DO NOTHING` (tried once more when it made nothing and no annotation has the ID) and
  answers 200 for the same dataset and content, 422 `ANNOTATION_ID_IN_USE` for the ID on another,
  or commits the annotation with its `annotationAdded` audit row and 201. The same request for a
  deleted annotation is 409 `ANNOTATION_DELETED`.
- **`DELETE /api/v1/datasets/{datasetId}/annotations/{annotationId}`** takes no body. One READ
  COMMITTED transaction judges the access (404, 403) with the job's row locked `FOR SHARE` and
  then the dataset's `FOR KEY SHARE`, sets `deleted_at` where it is null and commits that with the `annotationDeleted`
  audit row and change (204). Where nothing was marked, it reads the row: a deleted one is 204
  with nothing written, none is 404 `NO_SUCH_ANNOTATION`, and a live one, whose creation committed
  in between, is marked by running the update once more.
- **The list** asks for no role and writes nothing; it leaves out deleted annotations and is by
  creation time, then ID, unpaged.

## The change feed

`change_feed.rs` (design 4.4, ADR-597). `cursor.rs` holds the cursor text it shares with the
document list.

- **Writing.** `change_feed::append` is the last statement before the commit of a record's
  creation, an applied item write and an added or deleted annotation: it raises the tenant's row of
  `change_feed_head` and inserts the feed row under that number, so the tenant's writers wait for
  each other from there to the commit. A repeat, an unchanged value and a refusal append nothing,
  and a failed append fails the write.
- **`GET /api/v1/changes`**, in this order: the request guard, the method (405), the session
  layer; the query (at most one `cursor` and nothing else, else 400); then one statement (503, 500)
  that reads the tenant's last number, the next 500 changes after the cursor and, of those, the
  ones whose dataset the caller may read (`datasets::procedure_dataset_condition` and
  `jobs::listed_job_condition`, the conditions of the dataset's read rule). A cursor beyond the
  last number is 410 `CURSOR_GONE`.

## The agent's connection proof

`session.rs` holds both routes, the challenge store, the token table and their tests (design 6.4,
14.4, 16.3; ADR-466 items 1 to 4, ADR-467). No login: the proof authorizes the session.

- **Challenge route.** The body must be empty (any byte is 400; `Content-Type` is not looked at),
  read within 5 seconds (408) and at most 4 KiB (413). 200 `{"challenge": <44 characters>}`, with
  `Cache-Control: no-store`. The store keeps 32 random bytes for 60 seconds, oldest first, with at
  most 1024: a new one first drops the expired ones from the front, then the oldest while 1024
  remain. Issuing is capped at **60 per sliding 60 seconds** per router (a `register::Limiter`
  with its own numbers); past it the answer is 429 with `Retry-After` (1 to 60), a gated warning,
  and nothing is recorded, drawn or stored. A request that passed the body rules counts even if
  the random source then fails (500). With the cap, at most 60 challenges are live, so the bound
  of 1024 is the store's own invariant, tested directly. A caller that uses the whole cap denies
  challenges to honest agents for up to a minute.
- **Session route, in this order, the first step that applies answers.** The guard; the method
  (405); the body (413, 408); the shape (400): one `application/json` `Content-Type`, a strict
  object of `agentId`, `challenge`, `nonce` and `proof` (each once, as a string), `agentId` in
  lower-case hyphenated UUID form, `challenge` and `nonce` strict standard padded base64 of 32
  bytes, `proof` of 64. A 400 consumes nothing. The challenge (401): taken from the store, which
  removes it whatever the answer, so a missing, already presented or 60-second-old one is the
  same 401 with `WWW-Authenticate: Bearer`, with no database access, not counted and never
  turned into a 429. The agent's row (503, 500): one read of `public_key` and the revoked flag
  in a transaction that is dropped, with a 5 second lock and statement timeout; nothing is
  written (`last_seen_at` belongs to the control channel). The key and the proof (403, or 429):
  an unknown agent, a revoked row (its signature is not checked) and a proof that does not verify
  over the version, this server's audience, `agentId`, challenge and nonce are one 403 document;
  the third includes a wrong key, audience, agent ID, challenge or nonce and a high-S signature.
  A stored key that does not decode is a 500, not counted. The ten-refusals-in-a-minute limiter
  is the route's own (`register::Limiter::default()`), counts only 403, and answers 429 with
  `Retry-After` for the eleventh; a valid proof is never limited. Last the token: 200 `{"token",
  "expiresInSecs": 300}`.
- **The audience** is `ngr_local_guard::pinned_origin(port)` of the bound port, parsed once as a
  canonical `shared_crypto::proof::Audience`; nothing from a request is used.
- **Tokens.** `Sessions` (`Server::sessions()`, `AppState.sessions`) maps the SHA-256 of a
  token's 32 bytes to its agent and an expiry. A token is a multi-use bearer for 300 seconds;
  an agent may hold several, and nothing replaces an earlier one. Every token costs one
  challenge, so at most 360 are live; expired ones are dropped at each issue.
  `Sessions::authenticate(token)` and `revoke_agent(agent)` are for the control channel route.
- **Clock.** The stores, limiters and log gates read tokio's clock and take the instant as a
  parameter.
- **Logging.** A refusal logs a warning with the word `unknown_agent`, `revoked` or `proof` and
  the agent ID, once per word per minute; a wrong audience cannot be told from a bad signature
  and is `proof`. A 503, a 500 and a limited challenge have a gate of their own; a 401 logs at
  debug; a session issued logs at info. No token, challenge, nonce, proof or body is logged.

## The control channel

`control.rs` holds the route and the connection's task, `hub.rs` the registry of connections and
the tasks that run them (design 5.2, 13.3, 14.1; ADR-466, ADR-468). The accept loop serves each
connection with hyper's `with_upgrades()`.

- **The route, in this order, the first step that applies answers.** The guard (before routing);
  the method (405 with `Allow: GET` for every other method, HEAD included: the route takes every
  method and the handler refuses them itself, so that this 405 is a problem document too); the
  token (401 with `WWW-Authenticate: Bearer`); the WebSocket request (400); the subprotocol
  (400); then the 101 with `Sec-WebSocket-Protocol: ngr-control.v1` and no extension. Every refusal is a problem
  document, and a caller with no token learns nothing else about the route: a request with
  neither a token nor an upgrade is 401, and a valid token on a plain GET is 400.
- **The token.** Exactly one `Authorization` header, visible ASCII, the scheme `Bearer` in any
  case, one or more spaces, a non-empty token text, which goes to `Sessions::authenticate`
  unchanged (so a comma, a second word, another alphabet or a wrong length is a 401). One body
  for every reason, no limiter, one gated debug line, never the token in the log. The token is
  judged at the upgrade only: it is not consumed, not bound to the connection and not checked
  again, so one that expires while the connection is open ends nothing, and a second upgrade
  with the same token is accepted and replaces the first connection. A 400 after a valid token
  leaves it usable.
- **The subprotocol.** Every `Sec-WebSocket-Protocol` header is read, each value split at
  commas and trimmed, then compared byte for byte with `ngr-control.v1`: a list, two headers or
  the name twice select it; another case, quotes, another version or no header is 400. A request
  that cannot be upgraded (HTTP/1.0, no key, a version other than 13) is 400, never 426.
- **One task per connection,** spawned by `Hub::adopt` into the hub's own `JoinSet` (axum's
  callback only hands the session over), with one writer, since the socket is not split. It
  stamps `agents.last_seen_at`, registers as the agent's current connection, writes `hello
  {heartbeatSecs: 20}` (there is no configuration key for the interval), and then selects on the
  hub's close instruction, the stop, the frames the hub queued, the next message and the idle
  deadline. Every write is bounded by `WRITE_TIMEOUT` (10 seconds); one that fails or times out
  ends the connection with no frame.
- **The stamp (ADR-468 item 11).** One statement, `UPDATE agents SET last_seen_at =
  GREATEST(last_seen_at, now()) ... RETURNING revoked_at IS NOT NULL` and the transaction's `now()`
  in seconds since the epoch, which the registration keeps as the connection's start (ADR-520
  item 4), in a transaction with
  `db::statement_timeouts`, inside a 5 second bound (`stamp` in `control.rs`, `db::stamp_agent`).
  At connect it runs after the 101 and before the registration and `hello`, so a client that has
  read `hello` knows it is done. A failure or timeout is one gated warning and the connection
  goes on. A row that is revoked or missing (the stamp is committed either way) drops the agent's
  tokens and closes with 4002 as the first frame, without registering: no earlier connection is
  displaced and no disconnect is written. At disconnect it runs for a connection that was the
  agent's current one (`Hub::leave` returned true), after the Close frame (after the reply to the
  agent's own Close) and before the drain, with its result ignored and a failure one gated
  warning. A replaced connection, one that is aborted, a heartbeat, a message, a send, the
  revocation pass and a refused upgrade write nothing.
- **What it reads.** Text only. `heartbeat` is echoed. Another valid message is read and
  given to the hub's inbox (`Hub::inbox`, below). A text that does not decode closes with 1002
  (1009 when `decode` reports the size), a binary message with 1003, and a Close from the agent
  is answered by the stack on one more read. Both transport limits are 131072 bytes: a frame
  of 131073 bytes is refused on its header with 1009, one of 131072 is read. A read error is
  classified by the stack's own error (`tungstenite::Error`, hence the direct dependency): a
  capacity error is 1009, invalid UTF-8 or a framing violation 1002, a reset or an I/O error
  gets no frame. The Close reason is a fixed word per code, never anything the peer sent.
- **Idle.** Any complete text message, ping or pong resets the clock, which starts when `hello`
  has been written; three intervals (60 seconds) without one close with 4003. A partial frame
  resets nothing, a command written to the agent resets nothing, and time spent waiting for a
  full inbox is not idle time.
- **Commands and the inbox (ADR-468 item 12).** `Hub::send_job_command(agent, signed_job)` is not
  async: it draws a `commandId` (`c-<n>`, hub-wide, from 1; a failed call uses its number),
  encodes the frame outside the lock and queues it on the agent's current connection, whose
  queue holds 16 frames and which the task drains after `hello`, each write within
  `WRITE_TIMEOUT`. `Delivery { connection, command_id }` means queued, not written;
  `Hub::reserve_job_command_on` takes the place and encodes the frame without queuing it, and
  the `Reservation` it returns queues it (`send`) or gives the place back when dropped;
  `SendError::NotConnected` (no current connection, or it is closing), `Busy` and `TooLarge`
  (the frame over 131072 bytes with the widest command ID, `c-` and the 20 digits of `u64::MAX`, so that the verdict does not depend on the counter; judged before the connection is looked at). A frame queued on a
  connection that has been told to close, or at a stop, is not written. `Hub::send_log_upload_command(agent, job_id,
  generation)` queues a `logUploadCommand` the same way, on the same queue of 16 frames, and
  returns the connection whose queue took it, or the same `SendError` (it draws no `commandId`).
  `Hub::send_in_order` is the loop both senders use: it sends in the order given and leaves an
  agent whose queue is full or which is not connected (`Busy`, `NotConnected`) alone for the rest
  of the call, so its later items keep their place and other agents' items are still sent. `Hub::inbox()` gives its
  receiver (256 messages) to the first caller: `commandAck`, `commandRejected`, `agentEvent`,
  `reconcile` and `logUploadAnswer` arrive as `Inbound { agent, connection, message, text }` in read order, never a
  heartbeat; `text` is the exact frame text of a numbered `agentEvent` (the event is stored as
  it was sent) and `None` for every other message. The task asks the hub per message: with no receiver (not taken yet, or dropped) the
  message is dropped with a gated debug line, never buffered. With the inbox full the task holds
  the message and waits, reading nothing (so the agent sees no echo), while it watches its close
  instruction and the stop. The hub keeps no delivery table. `Hub::close_agent(agent, code)`
  gives the current connection's close instruction once (a code that is not one of the server's
  own close codes is refused with `false`), `Hub::connected()` lists the
  current connections, and the events' answer goes through two more calls (ADR-479):
  `Hub::ack_events(agent, connection, seq)` raises the connection's one-value slot of the
  latest number to acknowledge and wakes its task, and `Hub::close_connection(agent, connection,
  code)` gives the close instruction by connection number. Each returns `false`, and does
  nothing, unless the connection is still the agent's current one and has not been told to close
  (`ack_events` also not after the stop began), so a replaced connection's events never
  acknowledge or close its successor. The task writes one `eventAck {latest}` when its slot
  changes, never after a close instruction or a stop, and its read loop does not look at the slot
  while it waits on a full inbox (it is inside the hand-over then).
- **The revocation pass (`revocation.rs`).** One task of the hub's set, spawned by
  `Server::run`: a tick every 30 seconds (the first one 30 seconds after the start, a missed
  tick delayed, so a long jump gives one pass), no query when nobody is connected, otherwise one
  read-only statement (`db::live_agents`) over the connected agent IDs. An agent that is
  connected and not returned (a missing row included) has its tokens dropped, then its
  connection told to close with 4002, with one warn line; a failed read is one gated warning
  and closes nobody. It ends when the stop begins, in its wait and in its read.
- **Capabilities reports (ADR-521 items 5 and 6).** The control channel does not put an agent's
  `capabilities` message in the inbox: it hands the report to `Hub::set_capabilities(agent,
  connection, report)`, which records it on that connection only while the connection is the
  agent's current one, each new report replacing the last. A connection starts with none, so a
  replacement connection is never judged by its predecessor's report. `Hub::reports()` lists the
  current connections that have one. On each tick the delivery queue writes a report it has not
  stored yet (compared by identity) to `agents.capabilities`, with `capabilities_at` and
  `agent_version`, in one transaction under the lock and statement timeouts; a failed write is
  one warn line, is tried again on the next tick, and the pass goes on. The stored copy is for
  operators and is never read for delivery. A job is taken only for a connection whose report
  lists the job's `vci_id` as loadable and, for every digest in `ir_digests`, the
  `schema_version` of that stored IR document; a digest with no document blocks it too. Any other
  job is held: it stays `received`, gets no attempt and no mark, and the sweep expires it at its
  start deadline. A held job is logged once per job and connection at info, with whether the VCI
  or a schema version was missing (at most 64 jobs looked at per pass, leaving out those already logged on the current connection, so a later pass reaches the next ones); the record of logged
  pairs drops a connection once it is gone. The queue reserves the instruction's place with
  `Hub::reserve_job_command_on(agent, connection, report, signed_job)`, which answers
  `NotConnected`, leaving the job for a later pass, when the agent's current connection or its
  latest report is no longer the one that allowed the job.
- **The delivery queue (`job_queue.rs`, ADR-476).** One task of the hub's set, spawned by
  `Server::run` when the queue is on (`Server::start` turns it on with a 2 second period and a 90
  second lease; `Server::bind` leaves it off, and a test turns it on with `with_job_queue`), and
  the only consumer of the hub's inbox. Each iteration takes the connection snapshot, drains the
  inbox, settles what it holds and releases the deliveries of connections that are no longer
  current, then, on a tick, runs a pass: one transaction that ends the jobs of a retired key for which no frame was ever queued
  (`delivery_attempts = 0`; `failed`, `instructionKeyRetired`; a sent one is left to a `reconcile`, ADR-591), takes the `received` rows of the connected, unrevoked
  agents that its connection's capabilities report allows (above) `FOR UPDATE SKIP LOCKED`, reserves a place for each stored instruction (base64 of the stored bytes) on the queue of
  that connection (`Hub::reserve_job_command_on`), marks the reserved rows (`delivery_attempts`,
  and `delivery_sent_at` and `delivery_marked_at` as the time of the mark statement, which the
  flight keeps as the token of that delivery) and commits. Only then are the frames queued, in the
  order reserved, and registered; a pass that fails drops the places and queues nothing
  (ADR-569). The
  take reads, for each connected agent, a lateral select of its oldest rows (at most the outbound
  queue's 16), ranks them within the agent and keeps the first 64 of all by (rank, creation time,
  ID): every agent with work gets its oldest job into the pass before any agent gets its second,
  an idle agent takes no place, the transaction stays short and no state is kept between passes.
  A job whose `deliver_after` is still ahead is not among them (ADR-603).
  Those two steps lock nothing (a window function cannot be combined with `FOR UPDATE`, and locking
  before the limit would hold rows the limit drops); a last step locks the chosen rows `FOR UPDATE
  SKIP LOCKED` and checks their conditions again, so a row another pass holds is skipped and
  becomes free when that pass commits. The sweep skips rows another pass holds too. The take
  also returns the row's mark as it was (null or an expired one): a flight keeps that mark
  (`prior`) and the mark its own statement returned (`returned`); after a commit that succeeded
  only `returned` counts, after one that failed either does, as a failure can be reported for a
  commit that happened. The answer's writes compare the row's mark and attempts with them: `prior`
  goes with n attempts and `returned` with n + 1.
  A frame over the limit (`SendError::TooLarge`) is not like a full queue or a missing connection
  (`Busy`, `NotConnected`: the job stays queued): it can never be sent, so the job is ended as `failed`
  with `internal`.
  Every statement that ends a job here (the sweep, the too-large end, a rejection) is one
  statement that also deletes the vehicle lock the job holds (`WITH ended AS (UPDATE ... RETURNING
  ...) DELETE FROM vehicle_locks ... WHERE job_id = ended.id`, ADR-480), so a lock of another job
  on the same VIN stays and a rejection that ends nothing frees nothing; the sweep counts the
  jobs it ended, not the locks it freed. Each also writes the job's `retain_until`. A pass first
  takes the retention-setting locks of the tenants with a job it may end (a job of a retired key,
  or one whose signed instruction is large enough that it may be over the frame limit) and ends
  only their jobs; the write of the answers takes those of the tenants of the refused commands
  before its first statement, and its deliveries and releases take none (ADR-587 item 5, "Retention settings"). A create
  that holds a lock row (also on the 409 path,
  since `ON CONFLICT DO UPDATE` locks the conflicting row) can make the ending statement wait; past
  the 5 second lock timeout that pass fails and the next tick retries.
  While a pass or a write waits for the database the task keeps reading the inbox into a buffer
  (4096 messages at most, applied by the next iteration), and an answer that could not be
  written is kept and written again on the next tick (not on every message); what was buffered during a write is applied right after it, and at the latest on the next tick. Two instances never hold one row at once; a commit that went through
  though it was reported as failed leaves a mark with no frame, and the job is sent after the lease. An
  acknowledgement sets `delivered_at`; a rejection ends the job
  (`failed`, `instructionRejected`, the agent's reason as the detail); both, and a release, write only while the
  job is neither finished nor delivered and still carries that delivery's mark and attempt
  number. `logUploadAnswer` messages are handed to the communication-log task
  (below) and `progress` messages are dropped with a debug line. A `reconcile` (ADR-520 item 4,
  `reconcile.rs`) waits until the iteration's events are stored, and only each agent's latest
  one on its current connection waits; it ends, in one transaction, every open job of the agent
  in its tenant whose `delivered_at` is before the connection's start and that `heldJobs` does
  not name (an ID that is not a canonical UUID is left out): `acquire`, `identify`,
  `monitorSession` and `monitorCapture` end `failed`, every other kind `needsOnSiteRecovery`,
  both with `failure_code = 'notHeldByAgent'`, which makes the end final. It also ends, as
  `cancelled` with no failure code, a `received` job with a recorded cancel and no `delivered_at`
  whose `delivery_marked_at` is before the connection's start and that `heldJobs` does not name
  (ADR-569), and, on the same conditions, ends one whose key is not the active one `failed` with
  `instructionKeyRetired` and the pass's detail (ADR-591; a recorded cancel decides when both hold). The job's own vehicle lock is deleted in the same statement. Each ended job is one log line: `info` for a `cancelled` end, `warn` for the others. A failed write
  keeps the message for the next tick. The connection's start is the database's time of the
  connect stamp, which the hub keeps with the connection (`Hub::connected_since`); a
  `reconcile` whose connection is no longer current, or whose stamp failed, ends nothing. The numbered `agentEvent`s are split out of the buffered messages before the
  answers are applied and stored by `agent_events.rs` (ADR-478 item 6, ADR-479): the answers of
  the iteration are written first, then each agent's events, in the order read, in one
  transaction per agent (at most 64 agents per round). The transaction takes the tenant from the
  agent's unrevoked row (a revoked or missing agent gets nothing stored or answered), inserts the
  cursor row `ON CONFLICT DO NOTHING`, locks it `FOR UPDATE` (so two instances take turns), and
  applies the pure rule `Plan` to each event: a number at or below the cursor is a repeat whose
  text is compared with the stored row's in SQL (equal, or no row because it was deleted, is
  answered with the cursor; a different text stores nothing, acknowledges nothing and ends that
  connection with 1002 and one gated warning with the agent ID and the number, never the text);
  the next number is inserted with its kind, job ID (only when a canonical UUID), device time
  (only when `strict_device_time` accepts it) and the exact text, and a `jobState` event is then
  applied to the sender's own job in the same transaction (design 5.6, ADR-481): `job_state.rs`
  reads the event into a `Report` (the state, the failure code kept for failed and
  preconditionFailed only, the server-only codes and unknown names read as `other`, the
  procedure code only for failed with `procedure` and 1 to 128 bytes without U+0000, never cut, the detail
  only for failed, preconditionFailed and needsOnSiteRecovery with U+0000 replaced by U+FFFD and
  the text cut to 1024 bytes on a character boundary, empty as none), the row is locked
  (`SELECT ... FOR UPDATE` on the tenant, job ID and the sender as `agent_id`: another agent's
  job is no row) and the pure `decide` picks one write: nothing (no row, which a job ID that is
  not canonical is too; finished and final;
  unknown name; a `received` on a finished needsOnSiteRecovery or on an `expired` the expiry task
  wrote), the `received` stamps
  (`last_reported_at`, `delivered_at` when null; never the state), the report time alone (the
  state is the row's), a move (the state and both stamps; on a reopened needsOnSiteRecovery also
  the end and the failure columns cleared, no lock taken again), a reopen of an `expired` the
  expiry task wrote at a deadline (`expired_at_deadline`, ADR-520 item 6, never for a job whose
  VIN was deleted, ADR-604: the state and both
  stamps, the end cleared, and in the same statement the vehicle lock taken again under the
  creation's rule with the job's run limit as its expiry; when another job holds an unexpired lock
  the job stays open without it, a `jobReopenedWithoutLock` audit row names the holder, and the
  queue logs one warning per such job after the commit, with the two job IDs and no VIN) or an end
  (the state, the failure
  columns, `finished_at` and the stamps, in one statement with the deletion of the job's own
  vehicle lock, `WITH ended AS (UPDATE ... RETURNING) DELETE FROM vehicle_locks ... WHERE job_id
  = ended.id`, ADR-480). An `onSiteDecision` event writes, in the same transaction, the audit
  row `onSiteApproved` or `onSiteRefused` for the sender's own job (ADR-562), and an approval
  stamps `jobs.on_site_approved_at`, the first stamp kept; a decision about another agent's or an
  unknown job, or with an operator ID that is not a canonical UUID, records nothing and is
  counted and logged as ignored. Every time is the transaction's `now()`, except the audit row's
  `agent_reported_at`, the device's time of the decision. A report that wrote nothing
  because the job is not the sender's or does not exist, is final, or the state name is unknown
  (not a late `received` on a finished job) is stored and acknowledged and counted as ignored;
  after the commit the queue logs one line per answer under a gate of its own (not the 1002
  gate): the count of such reports and the first one's agent ID, job ID (when canonical),
  number and the two states' names (`unknown` for no job), never the text; any other number, one no
  `bigint` holds included, is a gap that closes its connection with 1002 and ends its later
  events in the round. The cursor is moved to the last number stored and the transaction
  commits; only then are the answers given through the hub (`Hub::ack_events` for each
  connection, `Hub::close_connection` for each close), and the counters of `Settings::events`
  (seen, stored, repeats answered, applied; for tests) are raised. The events of a connection that ended
  are stored and not acknowledged. A failed transaction (the statements run under the 5 second
  lock and statement timeouts, so a held cursor row is a failure after 5 seconds) keeps its
  events and those of the agents not yet tried, ends the round and is tried again on the next
  tick, with one gated warning, the failed agent's events behind the others' so that only that
  agent waits; a store failure and a failure to write answers are kept apart, so the first does
  not delay settling an answer. A connection the queue closed with 1002 keeps its later events
  from being stored, in later rounds too, until it leaves the hub's snapshot; the stop is checked
  between agents. The kept events count with the buffered messages against the
  4096 bound, and past it the inbox is not read. A failed pass sends nothing and is one gated warning (60 seconds). The task ends
  when the stop begins, in its wait and in its read.
- **The job expiry task (`job_expiry.rs`, ADR-487).** One task of the hub's set, spawned by
  `Server::run` when it is on (`Server::start` turns it on with a 30 second period; `Server::bind`
  leaves it off, and a test turns it on with `with_job_expiry`, which also takes the counters of
  passes and failures a test waits on). The first tick is one period after the start, a missed
  tick is delayed (one pass, not a burst). A pass is `expire`: one READ COMMITTED transaction with the 5
  second timeouts, which reads the tenants that have a job past its time
  (`EXPIRING_TENANTS_SQL`, no row locked), takes their retention-setting locks (see "Retention
  settings") and runs one statement (`EXPIRE_SQL`) that sets those tenants' jobs with
  `state = 'received' AND finished_at IS NULL` and past their time to `expired` with
  `finished_at = now()`, `expired_at_deadline = true` (ADR-520 item 5) and their
  `retain_until`: the time is `start_deadline` while `delivered_at`
  is null and `run_until` (the deadline plus the kind's allowance, written by the creation route;
  `start_deadline` for a row without one) once the delivery was acknowledged, chosen
  inside `WHERE (tenant_id, id) IN (SELECT ... FOR UPDATE SKIP LOCKED)` as the retired-key sweep
  does, and deletes the vehicle lock row that names each ended job in the same statement (the
  fragment `db::delete_own_lock!`, shared with the queue's ends and the agent's reported end). It
  compares only the database's clock, has no term for the mark or the lease, and
  leaves the failure columns, `delivered_at`, `last_reported_at` and the mark as they are. It
  writes no `agent_events` row, moves no cursor and writes no `change_feed` row; it writes each
  ended job's `jobEnded` audit row (below). A
  row another transaction holds is skipped and ended by the next pass. A pass that ends jobs logs
  the count at info; a failed pass writes nothing and is one gated warning (60 seconds), tried
  again at the next tick. The task ends when the stop begins, in its wait and in its statement
  (the dropped statement rolls back), before the pool closes. A report past `received` that the
  agent sends after this end replaces it (an end) or reopens the job (any other state), since the
  agent may have started the job before its report arrived (`job_state::decide`, ADR-520 item 6).
  A job whose VIN was deleted takes neither (ADR-604).
- **The communication-log Web API (`comm_log_uploads.rs`, ADR-508 items 1 and 2).**
  `GET /api/v1/comm-log-uploads/scope?jobId=...` and `POST /api/v1/comm-log-uploads`, both behind
  the operator session layer (the POST also checks the Origin). Both take 1 to 32 distinct
  lowercase UUIDs (a query of `jobId` parameters and nothing else; a JSON body of `jobIds` and
  `scopeDigest` in at most 4 KiB, each property once) and judge that shape (400) before the
  database is asked. Then one transaction with the 5 second timeouts: the permission (the role
  `worker` with an empty scope, one 403 whatever the IDs), then `comm_log_uploads::load`, one
  statement that reads the caller's own jobs among the IDs (the tenant and `operator_id` filter,
  so an unknown, another tenant's and another operator's job are one 404) with each job's agent,
  its `commLog` objects and its request rows at every generation. The generation is the stored
  instruction's (`uploads::decode_instruction`; an instruction that does not decode is a 500), and
  the log state and the request shown are those of that generation. A job is requestable when its
  agent is not revoked and still lists the caller (`agent_allowed_operators`), the agent acknowledged it (`delivered_at`) and it has an end time
  (`finished_at`); the POST answers the first class any job fails (403 for a revoked agent or an operator off the allow-list, with the agents' rows held `FOR SHARE` from the read to the commit; 422
  `JOB_NOT_DELIVERED`, 422 `JOB_NOT_ENDED`, 422 `JOB_RETENTION_PASSED` for a job the retention pass
  has marked, with the jobs' rows held `FOR SHARE` in ID order, ADR-590) and the GET lists the job with `requestable` false.
  The scope digest (`ngr-comm-log-scope-v1`, 64 lowercase hex digits) is computed over the jobs
  in ID order by `scope_digest`, which encodes as `Spec::request_hash` does; the POST compares it
  after eligibility (409 `SCOPE_CHANGED`). Then, in job-ID order, `comm_log_requests::request`
  inserts a row (`ON CONFLICT DO NOTHING`) or renews a `refused` or `expired` one in one
  statement, and the job's audit row (`audit::comm_log_upload_requested`: the caller, the job's
  agent, VIN and confirmation level, the generation alone in `detail`) is written for each job
  inserted or renewed. A job whose `commLog` object is `finished` is not written. The answer is
  202 with each job's request after the write, `no-store`. A lock wait over 5 seconds fails the
  call with 503 and rolls everything back, so a retry is safe. Nothing in a log line, a problem
  document or an audit row holds a VIN or the digest.
- **The communication-log task (`comm_log_requests.rs`, ADR-508 item 4).** One task of the hub's
  set, spawned by `Server::run` beside the delivery queue when it is on (`Server::start` turns it
  on with a 10 second period and a lease of 90 seconds; `Server::bind` leaves it off, and a test
  turns it on with `with_comm_log_requests`, which also takes the counters of passes and failures a
  test waits on). It runs only with the delivery queue, which hands it the agents' answers. The
  first tick is one period after the start, a missed tick is delayed. A pass reads in one transaction with the 5 second timeouts and stamps in a second one. The first sets `state = 'expired'` on the `requested` rows whose
  `requested_at` is more than 24 hours old, then reads the rows that are `requested`, of an agent
  the hub holds a connection for (`Hub::connected`, passed to the statement) whose `agents` row is
  not revoked, never sent or sent more than the lease ago (or, see below, last sent on a connection
  that is gone), and whose job and generation have no `commLog` row in `job_objects` that is live
  (`uploads::live_state!`, the begin gate's definition: neither `failed` nor `removing`). The statement ranks each
  agent's rows, the ones sent longest ago first, and takes at most 16 rows of an agent (what its
  queue holds) and 100 in all, the lowest ranks first, so that no agent's backlog keeps another
  agent's row from the pass. The rows are sent in that order with `Hub::send_in_order`, so an agent
  whose queue is full or which has left is not tried again in the pass. The second transaction is
  one statement that stamps `sent_at = now()` on the rows whose frame the connection's queue took,
  and only while the row is still `requested`; a row that was not taken stays as it was and is read
  again at the next pass. An answer is applied only to a row that has a stamp, so an answer to a
  command from before a renewal (which clears the stamp) changes nothing. The task also remembers, in memory, the connection each row was last sent
  on for one lease (at most the rows sent in that time): a row whose agent has a newer connection
  is due at the next pass without waiting for the lease, since the old connection may have lost
  the frame. After a restart of the server the memory is empty and the lease alone applies. An
  answer reaches the
  task on a channel of 64 answers that the delivery queue feeds from the inbox without waiting
  (a full channel drops the answer, with a gated debug line: the agent answers again at the next
  command). One statement per answer sets `state` to `accepted` (`queued`) or `refused` with the
  `refusal` (any other outcome) and `answered_at = now()`, for the row of the sender's tenant (the
  sender's `agents` row, which must not be revoked), the
  job, the generation and the sender as `agent_id`, and only while its state is `requested`; an
  answer for another agent's row, a revoked agent's, an unknown row, a row that is answered or `expired`, a job ID
  that is not a canonical UUID or a generation beyond `bigint` changes nothing. A failed pass or
  answer is one warning (60 seconds, a gate for each) with the SQLSTATE and is tried again at the next tick
  or command. The task ends when the stop begins, in its waits and its statements, before the pool
  closes.
- **After a close.** The task leaves the registry first, then writes the Close frame, then the
  disconnect stamp (above), then drains (reads and discards until the peer's reply, at most `CLOSE_WAIT`, 5 seconds). After a
  read error the stack allows no read, so the task waits `CLOSE_WAIT` without reading (a stop
  ends the wait) before it drops the socket: dropping at once with input unread can reset the
  connection and lose the Close at the peer.
- **Replacement.** `Hub::register` makes the new connection current and tells the displaced one
  to close with 4001 under one lock; a replaced connection removes nothing when it ends, since
  the entry it finds is its successor's.
- **The stop.** After the accept loop ends: signal the HTTP connections (each task calls
  hyper's `graceful_shutdown`, because hyper-util's graceful watch does not cover a connection
  that allows upgrades), begin the hub's stop (every session closes with 1001, also one that registers
  after the stop began; a connection whose upgrade completes after it is dropped without a
  frame), wait for both sets
  within `shutdown_grace_secs` or until the second signal, abort the HTTP connections (a pending
  upgrade then fails), abort the sessions, close the pool.
- **Logging.** One info line at the connect and one at the end, with the agent ID, a connection
  number and a word for the end; no token and no message text.
- **Scope.** The hub holds no job state and writes no table of its own: the connection tasks
  write `agents.last_seen_at` through the stamp, the revocation pass reads `agents`, the delivery
  queue reads and marks `jobs`, the cancel task reads `jobs`, the communication-log task reads and writes `comm_log_requests`,
  and everything else the agent says goes to the inbox, which the queue takes.

Any other path answers 404 with a problem body, after the guard.

## Database access

sqlx 0.9 with default features off and `runtime-tokio`, `postgres`, `migrate` and `macros`. There
is no `query!` macro (it needs `DATABASE_URL` or a committed cache in every job that compiles the
server): queries are `sqlx::query` with static SQL, and the database tests are their check. There
is no TLS feature; the standard profile adds it. `build.rs` makes cargo watch `db/migrations`, so
a new migration file rebuilds the crate. How migrations are written and applied is in
`db/README.md`.

## Tests

- `cargo test -p server` needs the machine's PostgreSQL server binaries (`initdb`, `pg_ctl`,
  `psql`): the database tests start a throwaway cluster per test through `ngr-server-harness`'s
  `postgres::TestPostgres` (ADR-514), with password authentication on 127.0.0.1 and no Unix
  socket, stopped when the test ends. Each cluster is a copy of a template that `initdb` makes
  once per installation and account (ADR-529), with 1 MB WAL segments and only the `postgres`
  database (ADR-530). The templates stay in the temporary directory between runs, about 14 MB
  each, in `ngr-test-pg-templates` (on Unix `ngr-test-pg-templates-<uid>`, which must be a
  directory only that account owns and can enter; the tests refuse any other and say to remove
  it). Removing the directory is safe at any time. The binaries are looked up in the directory
  `NGR_TEST_PG_BIN`, then on `PATH`, then in the highest `/usr/lib/postgresql/<version>/bin`, then
  in `PGBIN`; a missing PostgreSQL fails the test and never skips it. When the tests run as root,
  the helper runs PostgreSQL as the `postgres` account, which then needs access to the temporary
  directory (`TMPDIR` and its parents). A test killed by a timeout can leave its postmaster
  behind.
- The object server's tests need the pinned RustFS binary: run `scripts/fetch-rustfs.sh` and set
  `NGR_TEST_RUSTFS_BIN` to the path it prints (CI does this in the `core-linux` and
  `core-windows` jobs). A missing binary fails the real-binary tests with one message that names
  the script. The tests of the child's lifecycle run against a fake child, the second binary of
  this package, `ngr-fake-object-server` (`src/bin/`; an installation does not use it: the
  binary is built only with the `fake-object-server` feature, which the package's own
  dev-dependency turns on for its tests, so a release build does not have it), which
  takes RustFS's arguments and environment, serves TLS from the files in `RUSTFS_TLS_PATH`
  (`tls off` makes it speak plain HTTP) and is steered by `fake-object-server.cfg` in its data
  directory: late or never ready, garbage or no answer, ending at once or later (by a code or a
  signal), ignoring SIGTERM, printing the secret, leaving a grandchild on its pipes, reporting
  its environment and descriptors.
- The tests are one test binary, `postgres` (`tests/postgres/`). `migrations.rs` covers the
  migrations: applying them, a second start as a no-op, a changed, unknown or half-applied
  migration refusing the start, two starts at once, and the connect and migration timeouts.
  `serving.rs` runs the server in the test process on an ephemeral port and drives it over TCP
  with hand-written HTTP/1.1 requests, which gives the test every header; most of its tests
  serve over a pool that points at no database, the ones that need health 200 or 503 with the
  database up or down start a cluster. It also covers the stop: a request in flight finishes
  during the grace period, a stalled one is dropped at its end, a second signal ends the wait.
  `registration.rs` covers issuance: a stored row (hash only, the database clock's expiry, the
  exact 1 and 60 minute lifetimes), a missing or retired key, an unknown, disabled or ambiguous
  owner, two issuances at once, and the command as a process (one JSON line that matches the row,
  usage errors with no connection, a database never migrated and left untouched, behind, ahead,
  changed and half-applied migrations, a database that is down, no key file read or created).
  `object_server.rs` covers the child against the fake (ADR-491): the binary and data directory
  checks before anything is made, the credential files at a start, readiness (never ready, 503,
  garbage, hung probes, just under the bound), a child that ends early or later or by a signal,
  the stop sequence (TERM, the bound, KILL, a second signal, a failing wait, a pipe held by a
  grandchild), what the child inherits (environment, working directory, descriptors, process
  group), the output forwarded without the secret, the guards (a failure after the spawn, a
  dropped handle or start future, a thread that ends), the start with the server (a failure
  before, in and after step 5, a taken port, the run ending with the child, the stop signal and
  the child's end together), and the server as a process (the commands touching nothing, the
  listening line after readiness, a signal during the start and a kill taking the child with it,
  on Linux). `object_server_rustfs.rs` runs the real binary: readiness, 403 for an anonymous
  request, the stop, the loopback-only listener, the one listening socket, no secret in the
  command line, environment or log, new keys after the files are deleted, and a killed server
  taking the child. `object_server_tls.rs` runs it over TLS: the readiness route to a client that
  trusts the pin and not to one that trusts another, no HTTP answer to plain HTTP, and (Linux) a
  same-account process sharing the port with `SO_REUSEPORT` receiving, during forty store
  operations, handshake records only. Units are in `src/` (`config.rs`,
  `object_server/credentials.rs`, `object_server/forward.rs`, `object_server.rs`, whose probe
  test runs listeners that present another certificate, the right one without its key and no TLS).
  `redeem.rs` covers the route over TCP. Without a database (a pool that points at nothing): a 400
  for each shape rule, 405, 4096 and 4097 bytes, the 408 after 5 seconds, eleven bad proofs giving
  ten identical 403s and then a 429 with `Retry-After` while 400, 405 and 413 stay as they were,
  and valid proofs giving 503 that are never counted. With a database: the happy path's rows, the
  signature verifying and an `audit_log` that stays empty; typed variants of a code; every refusal
  (a bad proof, used, unknown, revoked, expired, another key, a disabled owner, an owner outside
  the tenant, a retired key) giving the same 403 bytes and its reason in the log, with the right
  key redeeming a code that another key was refused; a code issued under a replaced key; the same
  key registering again, in another tenant, and another key; one code twice at once and two codes
  for one key at once (20 rounds each on the multi-thread runtime); a statement failure from a test
  trigger and a failing signer, each rolling back and leaving the code redeemable; and an unknown
  code limited while a valid registration is not. No log line holds a code, a name or an owner.
  `migrations.rs` also upgrades a database that holds duplicate agent rows (newest kept, ties by
  id, revoked rows untouched, cross-tenant duplicates).
  `session.rs` (unit tests in `src/session.rs`) covers the stores at their boundaries (59.999 and
  60 seconds, 299.999 and 300, 1024 and 1025 challenges, fifty threads taking one challenge), the
  shape table, the judgement of a row and a proof with no database, the cap's numbers and the
  log gates; `tests/postgres/session.rs` runs the two routes over TCP. Without a database: the
  challenge route's body, method and size rules, both routes' 408, the cap (60 issued, the 61st
  429, a challenge issued before it still live), each shape rule giving 400 with the challenge
  still live afterwards, unknown challenges giving 401 and never 429 or 503, and the guard's
  answers on both routes. With a database: a valid exchange (a token that authenticates twice,
  `last_seen_at` untouched, which the control channel alone writes); a challenge used once whatever the outcome; every refusal (unknown
  agent, revoked by SQL, revoked by registering the key again, another key, another audience,
  another challenge, another agent ID, high-S) giving the same 403 bytes, one gated log line per
  reason and no secret in the log; the eleventh refusal 429 while a 401, a 400 and a valid
  exchange are answered as before; a 503 from a locked table that is not counted; a challenge
  and a token expiring under a moved tokio clock (`pause`, `advance` and `resume` back to back
  with no request in flight); and one valid request sent twice at once giving one 200 and one 401.
  `job_queue.rs` (unit tests in `src/job_queue.rs`) covers the queue: unit tests for the dispatch
  (a full queue, no connection, a frame over the limit, a stop between two sends) and for the
  settling of answers; over PostgreSQL, fake agents on WebSocket and rows the test inserts:
  delivery with the stored bytes and the acknowledgement, an agent that is not connected, two
  servers on one database (every job on one socket, the take skipping held rows, the plan using
  `jobs_pending`), a dropped take, a server that goes away and the lease, a dropped socket and a
  replacement, a rejection, answers that write nothing, a retired or missing key, a revoked
  agent, a past deadline, the stop, a failing pass, and `Server::start` turning the queue on.
  `job_cancel.rs` covers the cancel route and its delivery (design 5.3, ADR-568, ADR-569): who
  may ask and on what job, the server's own end and the one a `reconcile` makes, repeats, a
  reopened job, the audit row, the `cancelCommand` passes and a cancel racing the delivery pass.
  `documents.rs` covers the document store route (the case names in its comments are the rows of
  ADR-500's table): the order of the refusals, with bodies announced and never sent where a
  refusal must not read them, the permission cases, two held stores turning a third away, a body
  past the bound, a stalled one and a broken one, a body under another name, a second store and a
  stored row for bytes that are no document, what the loader refuses, a failed begin, part and
  completion (each deleting the key), the row's columns and its audit record, two racing stores on
  the real object server, a key another table holds, a failed audit insert rolling the row back, a
  digest per tenant, and a small and a 16 MiB document read back byte for byte from the real object
  server and signed by the download route. It covers the document list too (ADR-570): who may
  read it, tenant isolation, the fields, the order, paging with a store between two pages and the
  refused queries. The metadata bounds are unit tests in `src/documents.rs`.
  `comm_log_uploads.rs` covers the Web API (ADR-508 items 1 and 2) against the real router: the
  shape rules before the permission, the session and Origin, the permission and its loss between
  the calls, the 404 that is one answer for an unknown, another tenant's and another operator's
  job, every job state that is or is not delivered and ended, a revoked agent, a stored
  instruction that does not decode, the class of an answer over several jobs in either order of
  the IDs, the generation of the instruction, each log and request state of a job (inserted,
  left, renewed, a stored log left alone) with its audit row, a mixed batch, 32 jobs, what the
  scope shows and its period, what changes the digest and what does not (a repeat after a lost
  answer), two requests at once for a new and a refused row, two in opposite order of the IDs,
  and an audit log held for 5 seconds (503, nothing written, a retry succeeds); the pure parts
  (the shape, the digest's encoding, the class order, the log state, the period) are unit tests in
  `src/comm_log_uploads.rs`.
  `agent_upload.rs` also runs the whole path of a communication log (ADR-508 item 5) with the real
  `ngr-agent connect` and the bundled object server: two jobs delivered by the queue and
  acknowledged by the agent, a log with a torn last line placed for each, a request for one made
  through the Web API, and the stored object equal to that log up to its last line end while the
  other job has no object and no request row.
  `comm_log_requests.rs` covers the task (ADR-508 item 4) and its meeting with the Web API's
  writes: an answer and a request for one row in each order, the expiry and a request in each
  order, a repeated request before the agent connects, and the answers to a command sent before a
  renewal ignored until the row is sent again: a request of a connected agent sent and
  stamped and not sent again within the lease, and sent again after it with the stamp advanced; an
  agent that is not connected sent nothing until it connects; every outcome of an answer and its
  row; an answer of another agent of the same or another tenant, for an unknown or an answered
  row, a job ID that is no canonical UUID and a generation beyond `bigint` changing nothing; a row
  a day old expired, not sent and kept expired by a late `queued`; answered, expired and
  live-object rows never sent while a `failed` object does not stop a request; an agent with a backlog not keeping another's row from the first passes; a revoked agent that is still connected getting no command and no answer applied; a reconnect inside the lease getting the command on the new connection; and a stop during
  the pass's statement ending the task without a failed pass. The forwarding of the answers and
  `Hub::send_log_upload_command` and `send_in_order` are unit tests in `src/job_queue.rs` and `src/hub.rs`.
  `dataset_retention.rs` covers the removal of expired datasets (ADR-588), pausing a pass with a
  lock one of its statements needs. `job_retention.rs` covers the removal of a job's failure
  detail and events (ADR-589) and its objects, log requests and dataset (ADR-590): the date boundaries, the mark and its clearing by a reopen, a move
  and a re-end, receipt-dated events, the cursor and a repeat of a removed event, held rows, two
  passes at once, the batch limit, the audit rows and the stop, the sweep and its crash points and store
  failures, the 24-hour `open` boundary, a begin and a log request refused for a marked job, the
  meeting with the dataset pass and the migration's unmarking. `vin_deletion.rs` covers the VIN
  deletion requests (ADR-604): what is removed and redacted, who may ask, waiting for a running
  job, the batches, the advisory lock against job creation, and a redacted job's replay, uploads,
  downloads, log requests and later reports. `job_expiry.rs` covers the expiry statement and its task (ADR-487; the case names in its
  comments are the rows of the ADR's table): a job ended from its deadline and not before,
  delivered or not, with no failure, no write to the event, cursor or feed tables and no audit row
  but the end's `jobEnded`; the
  deadline's own instant against the queue's take in one transaction; every other state and every
  finished job untouched and a second pass rewriting nothing; the lock row of the ended job
  deleted and no other (a job with no VIN, a row naming another job, none, another tenant's); the
  one-statement end (a deletion that fails leaves the job `received`); a row another transaction
  holds skipped at once and ended by the next pass; two passes at once; a revoked agent's job;
  an answer or a departure after the end writing nothing; the task's end of what was past at its
  start, its stop during a statement, and its failing pass logged once and retried; and
  `Server::start` turning it on. The
  agent binary's refusal of a forged stored command, and its acceptance of a job created through
  the route, are in `agent_connect.rs`, which also follows three accepted jobs' `received` events
  through a held cursor row, a kill of the agent, a restart (every event a repeat, answered) and a
  fourth job's event stored and acknowledged, with nothing sent or closed after a further restart.
  `job_end_to_end.rs` (debug builds, on Linux and Windows) runs an `acquire` job and then a
  `writeSettings` job, both created through the route, on the real agent, the real worker and the
  simulators with the bundled object server: each job's stored events and result object, one
  `jobCreated` audit row each, the second job created only after the first's lock is freed, and
  the coding the write job changed in the simulated ECU. A job cancelled through the Web API
  while it runs, its program having no safe sections, ends `cancelled`. One cancelled while it is inside an uninterruptible section, the ECU keeping
  the section's reads pending, still sends the section's second read while it is
  `cancelRequested`, then ends `cancelled` without the read after the section. A second `writeSettings` job, whose
  read-back of the new coding the ECU refuses, rolls back: the procedure writes the saved coding
  back and reads it again, the ECU keeps its old coding, and the job ends `failed` with the
  procedure code `CODING_ROLLED_BACK`, no result object, its one `jobCreated` row and its lock
  freed. It also kills the agent and its worker
  (SIGKILL to their process group on Unix, the termination of their job object on Windows) while
  an `acquire` job waits for a response-pending VIN read, with the run started and
  journaled, and starts `connect` again: the agent finds the job in its received-jobs ledger, goes
  on from the journal in its default journal directory and the job completes, with `running`
  reported by both runs, no second `received`, the same journal file extended and its result
  stored (ADR-513). The acquisition's reads are declared safe to repeat, so the restarted run is a
  plain start from a clean journal; the same program without that declaration ends
  `needsOnSiteRecovery` (an unconfirmed request) after the same kill, and a checkpoint resume is not
  covered end to end here.
  `agent_events.rs` (database; the pure rule, the strict device-time check and the event's
  derivation are unit tests in `src/agent_events.rs`, the queue's split, grouping, bound and
  failure in `src/job_queue.rs`, and the hub's slot and scoped close in `src/hub.rs`) covers the
  storing of events with fake agents: events in order stored once with their exact text and the
  cursor, an acknowledgement never read before its row and cursor are visible, a repeat with the
  same text answered with the cursor, a repeat with another text (nothing stored or
  acknowledged, 1002 on that connection only, the warning without the text), a repeat of a
  deleted row, a gap beside a sibling agent, numbers beyond `bigint`, a repeat in one batch, a
  refused commit (kept and stored later), a commit that went through though reported as failed
  (staged), a connection replaced or gone between the store and the acknowledgement, two servers
  and a held cursor row, a first store beside a concurrent creation of the cursor row, a revoked
  or missing agent, tenants and the job an event names, a `received` event only stamping its job, a
  NUL escape, a frame of the limit and device times, the apply rules (received, running,
  completed, the failure columns, a NUL and an oversized detail, a repeat, a later `received`,
  the same state twice, a report after an end and its warning, a reopened needsOnSiteRecovery,
  another agent's, another tenant's, an unknown and a non-canonical job, a job the server ended,
  the delivery settled by `received` beside a late `commandAck`, a report and an answer in one
  round in both orders, a refused commit retried), `progress` and `reconcile` not stored, and
  a re-registered agent's own cursor, and an on-site decision's audit row (an approval, a
  refusal, a repeat, a report about no job of the sender's).
  `approval_tokens.rs` covers the approval token route: the signed token with its decision and
  expiry, the body's shape, each refusal, and no audit row for the issue.
  `jobs.rs` (unit tests in `src/jobs.rs` for the shape rules, the request hash, the job ID, the
  largest request, the deadline's bounds and the pure decisions; the parser's are in
  `src/agent_events.rs`) covers `POST /api/v1/jobs` over PostgreSQL: the layer
  and the body bounds, creation and its row, the stored instruction verifying under the key, the
  idempotency key (replay, conflict, a key of another tenant, a replay after delivery, the key
  judged before the permission), concurrent requests (two at once, two servers, a key held by an
  uncommitted insert that then commits or rolls back, a lock wait of 5 seconds), each refusal of
  permission, a key that is not active, a failing signer, a locked table, and delivery to a fake
  agent, and the lock's end with the agent's reported end (held by a state that is not one,
  freed by completed or needsOnSiteRecovery, another job's later row left alone) and the replay
  showing the failure code and procedure code and no detail, and the audit row (one `jobCreated`
  row per created job with its columns and detail, none for a replay, a conflict, a refusal or a
  rolled-back creation, one per job under concurrent requests, the same VIN in two tenants, rows
  left as they were by a job's end (which adds its own `jobEnded` row) and by the deletion of its
  row, and a locked `audit_log` as a 503 that
  leaves no job and blocks no connect stamp), and the request's `startDeadline` (signed, stored
  and the lock's base in every form of one instant, refusals outside the bounds with their code
  and nothing left, 403 before 422 before 503, malformed values as 400, replays with another
  deadline or the field added or dropped as the key's 422, a replay not judged again, two requests
  at once, and an expired job freeing its vehicle with its replay showing `expired`). The migrations are checked in
  `migrations.rs`.
  `control.rs` (unit tests in `src/control.rs` and `src/hub.rs`) drives the control channel over
  TCP with `tokio-tungstenite` as the client. Refusals: every way of having no valid token is
  the same 401 (no header, another scheme, a bare scheme, two headers, 43 characters, an unknown
  token, a lower-case scheme, nothing else valid in the request), the guard and the method answer
  before the token (307, 403, a 405 problem document with `Allow: GET` for POST, PUT, DELETE and
  HEAD), an expired token (a jump of
  301 seconds) and a token sent twice are 401, and a valid token on a plain GET, with no
  subprotocol, another case, quotes, another version, version 12, no key or over HTTP/1.0 is 400
  and still usable. Connection: the subprotocol from a list and from two headers with `hello`
  first and no extension, the heartbeat echo and the idle close under moved clocks (jumps of 50,
  50, 50 and 61 seconds with a ping in between, so that the ping is shown to count), binary
  giving 1003, 131073 bytes giving 1009 and 131072 bytes read, each malformed text giving 1002,
  a text frame that is not UTF-8 giving 1002 (a read error),
  valid outcomes and events read and the connection kept, a Close from the agent answered, a connection outliving its token
  (seven heartbeats 50 seconds apart, after which the token itself is refused),
  replacement (the old connection reads 4001, the new one is echoed). Stop: 1001 within the grace
  period, a peer that never answers aborted at the end of the grace period, a stop ending the wait
  after a read error, and a second signal
  dropping the connection at once. Last-seen time: NULL before a connection, set when `hello`
  is read and unchanged by three heartbeats and an event, later once the agent has gone (a
  Close from the agent, and a dropped transport), a refused upgrade writing nothing, a revoked
  or missing row closing with 4002 as the first frame (the stamp committed, the tokens
  dropped, an earlier connection left alone), a failed stamp (a renamed column) giving one
  warning each way with the connection served, a locked table delaying `hello` by about five
  seconds with the row unchanged, a second connection stamping again and the replaced one
  writing nothing, a stamp that never moves back, a stop during the stamp closing with 1001
  first, the Close written while the disconnect stamp waits on a lock, a stop writing the
  disconnect before `run` returns, and an aborted connection writing nothing. The pass: one
  jump of 31 seconds closing a row revoked by SQL (or deleted) with 4002 and dropping its
  tokens while a second agent is still echoed, live agents left alone, and a failed read
  closing nobody before a normal next period. Commands and the inbox: commands read in call
  order with the exact 131072 byte frame accepted, `TooLarge` and `NotConnected` returned,
  the inbox giving `commandAck`, `jobState`, `commandRejected` and `reconcile` in order with the
  agent and connection and no heartbeat, 300 events dropped while nobody takes the inbox and
  an inbox taken later used, a full inbox holding the task (no echo, no idle close across a
  jump of 61 seconds, handed over in order when a slot frees), and a close instruction and a stop
  ending a task that waits; a command written to a silent agent not restarting the idle clock.
  The unit tests cover the `Authorization` table, the close for each decode error, the
  classes of read errors, the hub's registration, replacement, stop, queues (`Busy`, the size
  boundary, the numbering, the close instruction), the event acknowledgement slot, the scoped
  close and `leave`, and the pass (`revocation.rs`
  under a paused clock: cadence, no query for nobody, the agents that change after the
  snapshot, a failed read, the stop in the wait and in the read). The plain-HTTP stop tests in `serving.rs` are the check that the loop's own watch did
  not change that behaviour.
  `binary.rs` starts `ngr-server` as a process (on a port that was free a moment before, trying
  again when another process takes it): usage and start failures, a refused database and a
  changed migration (exit 1, nothing listens, no password in the log), health over TCP, and the
  SIGTERM stops on Unix.
  `instruction_key.rs` (database) covers the key's start outcomes: the first start creates the
  file and records the row, a restart keeps both, a valid file without a row is recorded, a
  removed file with a row, a file of another key and a file that is no key are refused and left as
  they were, a retired record, one active row only, two starts with one path (both succeed, one
  key) and two starts with different paths (exactly one succeeds). `binary.rs` also checks that a
  refused key gives exit 1 and nothing listens. Every server test config names a key path; the tests
  that start several servers on one cluster share the key path (`TestPostgres::key_path`).
- `storage.rs` (database) tests the S3 store on the real pinned RustFS (`NGR_TEST_RUSTFS_BIN`, as
  `object_server_rustfs.rs`), with an HTTP client over TLS that trusts the pin PUTting to the
  part URLs: an upload in two
  parts that completes and reads back (and no signature or secret in the child's log); a resume
  that re-sends a part and a second completion that verifies again; a digest mismatch that leaves
  neither object nor upload and the same on a retry; the store's own part checks (none, a gap, a
  small part, a wrong length) with the upload still usable; one empty part; delete of an
  unfinished upload, of a finished object, twice and of a key that never was; the unfinished
  listing; an edited part URL and an anonymous read refused; the bucket made once and separate by
  name; an upload that survives a restart of the object server; and `Server::start` opening the
  store, a restart finding the object, and a `Config` with no `[object_server]` having no store.
  `object_server.rs` checks with the fake child's `s3_status` key that a refused bucket stops the
  child and closes the pool, that the child ending while the store retries ends the start, and
  that a 5xx is retried until the budget is spent. `binary.rs` checks that a refused bucket gives
  exit 1 with nothing listening, and `registration.rs` and `local_users.rs` that their commands
  never create the object server's data directory.
- The S3 store's unit tests (`storage/s3/tests.rs`) need no database and no RustFS: a scripted
  loopback listener stands in for the object server and records each request. They cover the open
  (existing, created, owned by us, refused, retried, spent, unreachable, a bad bucket name), the
  HTTP rules (`content-length: 0`, one connection per request, no redirect, the control timeout,
  the XML and error bounds, garbled answers), that no error or `Debug` holds a URL, key, upload ID
  or server text other than a well-formed error code and request ID (ADR-563), what a failed
  answer keeps of those two (from each operation, dropped when of another form, a code only from
  an error body, the request ID of a read whose error body stalls), the part URL (300 seconds, the part number signed, 1 to 10000, no I/O), the
  listings (paging, the markers, a listing that goes backwards or stalls, a gone upload, the
  skipped foreign uploads and the sorted signed query), every check of `complete` and that it
  sends nothing then, the read-back (a mismatch deletes, a failed delete is answered instead, a
  length mismatch, a cut read-back deletes nothing, the idle timeout, a retry after completion,
  an upload lost to a race, the object server's own refusal of a part), the repeat of a completion
  answered 500 `InternalError` (from the listing, after the pauses, an object that landed before
  its 500 read back, a changed upload or a gone one on the repeat, the third such answer and any
  other answer or step not repeated, ADR-581), the key lock (two
  completions, a delete behind a completion, another key free), `get` and the delete order (the
  exact key, three rounds, nothing to delete, a failed abort).
- The local store's unit tests (`storage/local/tests.rs`) need no database and run on every
  platform, the Unix-only ones gated by `cfg(unix)`. They cover every operation on a key nobody
  issued, an unfinished, a finished and a deleted object; the key syntax table; the size limit
  (exactly the limit, one past it, a limit lowered across a restart, finish unaffected); the
  resumed write (a cut after zero, one, some and all bytes of the second chunk, resent from the
  old offset and finished, read back byte for byte); a lost answer; an orphan from a `begin`
  that was cut; injected failures (a write failing part way, a failed sync poisoning the key
  until a restart with delete still working, a failed directory sync after the rename, a failed
  rename); a caller that drops its future mid-append (the key stays held and the second append is
  refused with the new length); directories built by hand (no areas, one area, both areas, a key
  in both); the open's refusals (relative, missing parent, a file); the directory checks by mode
  bits and by owner (Unix); a link as the lock file or a staging file (Unix); sixteen appends at
  one offset, two finishes, and append, finish and delete in pairs; a read that outlives a
  delete (Unix); two stores on one directory, also while a call is still running; a directory
  removed under a live store; a retried delete that syncs before `NotFound`; a failed unlink; a `.lock` or staging file of another account (Unix; the second needs root and runs only with `NGR_TEST_AS_ROOT`, as root); and the listing with sizes and times.
- The unit tests need no database: the guard's decision table, the configuration (including that
  no error shows the URL, that the key path is required and absolute, that `[storage]` is refused and
  that the bucket defaults to `nekoguruma` and is validated), the key file (create,
  reload, garbage, a directory, too-open modes and directories on Unix, sixteen threads creating at
  one path, no secret in `Debug`), a sealed instruction that splits, verifies and decodes with
  `shared_crypto::instruction` and `shared_proto::JobInstruction`, and that the embedded
  migrations are the files of `db/migrations` and contain no carriage return, that the migrations
  table the read-only check reads is sqlx's, the check's comparison, the command line's grammar
  and the request validation; and the redemption's limiter (ten counted, the eleventh limited with
  the exact seconds, one slot freeing at 60 seconds, 50 threads at one instant), its shape table,
  its proof checks and its log gates. The tests may run as
  root, so a refusal is provoked by mode bits or by a directory at the path, never by mode 000.
- `local_users.rs` (database) covers the local users: the login's order (the guard, 405, the
  Origin, the body limits, the shape and the lengths before any database access), one
  byte-identical 401 for an unknown user, no credential, a disabled operator and a wrong password,
  each waiting for a hash; a hash that is not
  Argon2id (500); the limiter (eleven concurrent wrong logins give ten 401s and one 429, a right
  password refused while it is full, a failed database read keeping its place, a client that
  disconnects during the hash keeping its place); the whoami body and cookie; a login replacing
  presented sessions; sixteen sessions per operator; two logins at once; a disable or a new
  password committed during a login; a disable, a deleted operator or credential and a new
  password (also the same text) ending a session, and a changed `updated_at` alone not ending it;
  a logout during the per-request read; logout with a live session and the database stopped,
  and its Origin, body and method rules; a disabled operator without a credential logged as
  disabled; the idle and the absolute limit across clock jumps; and that the role list in the
  code is the migration's CHECK. Its `command` tests run `ngr-server user` as a process: 24 usage
  errors (exit 2), a terminal on standard input (exit 2; Linux only, through util-linux
  `script`), each refused password (exit 1, nothing written), the configuration, database and
  migration checks, two `add`s of one username at once, the JSON lines, and a failed write to
  standard output after the commit. The unit tests in `operator_session.rs` cover the cookie
  parsing, the session table's limits at each boundary and one step before it (a nanosecond
  on the monotonic clock, a microsecond on the wall clock, which Windows keeps in 100 ns units), the clocks,
  eviction, and the layer's order with a dead pool; those in `local_user.rs` the password rules
  the dummy hash's parameters and that each hasher makes its own once. The tests generate every
  password at run time, so no literal reaches a hash.
- The HTTP/1-only test must also pass in a workspace build, where hyper's HTTP/2 is enabled:
  build with `cargo test --workspace --no-run` and run the `postgres` test binary.

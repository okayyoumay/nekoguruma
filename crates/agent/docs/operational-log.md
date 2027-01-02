# What the agent's `tracing` calls log

The agent's `tracing` events are its operational log (design 12.2). ADR-348 item 6 lists what an
operational log never holds. This file turns that list into rules for every `tracing` call in
`crates/agent` and in the workspace crates whose events reach the agent's subscriber. Today those
crates are `worker-host`, `ngr-library-resolver`, `j2534-0404-registry`, `vci-service-config`,
`vci-service-interface`, `diag-ir` and `shared-proto`; `cargo tree -p agent -e normal` lists them.
A review of a new or changed `tracing` call in any of them checks it against these rules.

## Never logged

- **Values read from the vehicle.**
  - Covers a VIN or other identity, a field's bytes, a software version and an ECU's answer.
  - Log the fact instead: what was read, its kind (`IdentityKind`), a length, and an NRC.
  - A response is logged as `answer_len` and, when it is negative, its `nrc`.
- **A diagnostic exchange's payload.**
  - Covers a request's or a response's bytes, a TransferData block, and a RequestDownload
    response. The communication log holds those (design 8.11).
- **Key and credential material.** Covers a seed or key, a token, OEM authorization material and
  signing material.
- **Text a procedure builds at run time.**
  - A `diag.log` message goes to the communication log only; the operational log records its
    level.
  - A `diag.fail` detail stays in the journal and the job's result; the operational log records
    its code.
  - A run-time value a VM error prints (an index, a byte, a shift amount, a wait) is left out,
    and so is the cause text a VM error carries, since a decode error's text holds values read
    from the vehicle (`vm_error_text`).

## Logged only in `external`

Some text NGR cannot check against the list above. It goes in the entry's `external` field,
escaped with `vci_service_config::External` (or with `?`, `Debug`, in `j2534-0404-registry`, which
does not link `vci-service-config`), and never in the message or another field:

- text NGR does not write itself:
  - a worker's gRPC status message;
  - a vendor library's error text;
  - a file or directory path, which may name a user's home;
  - a parse error that may quote the file it read;
- names that may identify a person or a device:
  - a VCI name, a J2534 registry device name, a D-PDU API module's short name or a `pname`;
  - an operator, a host or user name, an IP address.

An entry has at most one `external` field. When it carries several of these, they are written
into one string with labels, for example `file {path}, entry {name:?}`. `External` escapes:

- a backslash and line breaks;
- every other control character;
- the Unicode line and paragraph separators.

So the field cannot end the entry or imitate another one. An output that may be forwarded off the
device writes the field as its length only (ADR-348 item 6); that is the subscriber's work, not
the call site's.

## Errors

An error's `Display` text can carry any of the above. For example, `HostError::Rpc` prints the
worker's status message, and `HostError::TransferRefused` prints the response's bytes. A call
therefore logs an error through `oplog::LogSafe`, which `HostError`, `JobError` and `GuardError`
implement:

```rust
tracing::warn!(error = %error.log_text(), external = error.log_external(), "what failed");
```

`log_text` keeps NGR's own words, codes, positions and counts. `log_external` returns the
error's foreign text for `external`, or `None`, which records no field.

Some errors may still be logged with `%error`, because their text is NGR's own and carries none
of the above:

- `std::io::Error`: the OS's message and code, never a path;
- `JournalError`;
- `OutboxError`;
- `CommLogIncomplete`.

A new error type that is logged needs a `LogSafe` impl, unless its text is likewise NGR's own
throughout.

## Entries with a rule of their own

- **A refused job instruction** (`agent::instruction::open`, ADR-461 Decision item 10): the
  entry holds the coarse reason, the envelope's length and, for an unknown key, the fingerprint
  the envelope offered (hex of a hash). It never holds a job ID, agent ID, operator, VIN or VCI
  taken from the payload: an instruction that failed verification is not the job's own word, and
  one that verified for another agent is that agent's business.
  `instruction::open` writes one entry per refusal, for a caller that opens one envelope. The
  control channel's gate does not use that entry: it calls the variant without it and bounds what
  a connection writes itself, the first refusal per reason at `warn`, later ones at `debug`, and
  at the end of the connection one `info` line with the count per reason, if any. Both write the
  entry through one function, so its fields are the same. A `signedJob` that is missing or is not
  a string has the same entry (reason `Malformed`) with an envelope length of 0; one that is
  text but not base64 has it with the length of that text. No `commandId` is logged.

- **A job refused for its operator** (`agent::control::gate`, ADR-483): a verified instruction
  whose operator is not the registered owner, on a `personal` or `personalRemote` preset. The
  entry holds the job ID (the instruction verified, so the ID is the server's own word) and the
  failure code `operatorNotAllowed`; it never holds the operator ID, the owner ID or a
  `commandId`. The gate bounds it as it bounds the refused-instruction entry: the first per
  connection at `warn`, later ones at `debug`, and the end-of-connection `info` line of refused
  instructions carries the count as `operator_not_allowed`. The warning and the count are refusals decided, not refusals recorded: when the outbox is full the command stays unacknowledged, and its redelivery is decided and counted again.

- **A job past its start deadline** (`agent::control::gate`, ADR-486): a verified instruction
  whose operator is allowed and whose deadline is at or before the later of the device clock and
  the highest issue time. The entry holds the job ID and the state `expired`; it never holds a
  time (the deadline, the issue time or the clock), the operator ID or a `commandId`. The first
  per connection is a `warn`, later ones are `debug`, and the end-of-connection `info` line of
  refused instructions carries the count as `expired`. When the highest issue time and not the
  device clock decided it, one further `warn` per connection says so (the device clock is behind
  it), with the job ID only. Like the operator entry, it is a refusal decided, not recorded: the count and the warning come before the mark's write and the event's append, so when the mark cannot be written or the outbox is full the command stays unacknowledged and the end-of-connection line still counts it, and its redelivery is decided and counted again (the operator refusal behaves the same).

- **The issue-time mark on the control channel** (`agent::control`, ADR-486): a mark file that
  cannot be written warns once per `hello` cycle with the class `mark-write` and the
  `MarkError`'s own text (the kind of the I/O error; no path and no value), and is `debug` after
  that; the connection then closes with 1011 and the command is not acknowledged. The file's open
  is not logged: a corrupt one ends `ngr-agent connect` with its message and exit 1.

- **The received-jobs ledger on the control channel** (`agent::control`, `agent::received_jobs`,
  ADR-489): the entries hold a job ID and an ownership generation of a verified instruction, and
  nothing else of it: never a `commandId`, an operator ID, an owner ID, a VIN, a time or a byte of
  the envelope.
  - A **duplicate** (the job recorded under the same generation) is one `debug` entry per
    command, "a duplicate job command", with the job ID and the generation. The entry and the
    count are of duplicates decided, as the expiry's are (ADR-486): they come before the mark's
    write and the answer, so a command left unanswered by a mark failure or a stop is counted,
    and its redelivery is decided and counted again. A command for an
    **earlier generation** than the recorded one is a `warn` the first time on a connection and
    `debug` after that. Both are acknowledged; the end-of-connection `info` line of refused
    instructions carries the counts as `duplicate` and `earlier_generation`.
  - A record that cannot be written warns once per `hello` cycle with the class `ledger-write`
    (or `ledger-poisoned` for a record refused because an earlier write failed) and the
    `LedgerError`'s own text (the kind of the I/O error; no path, no job), and is `debug` after
    that; the connection then closes with 1011 and the command is not acknowledged. An
    intake that fails after the record was made warns once per `hello` cycle with the class
    `intake`, closes with 1011 and leaves the record.
  - A ledger that cannot be opened again before a connection warns once per `hello` cycle with
    the class `ledger-reopen`, and `debug` after that; a reopen that finds it corrupt is an
    `error` entry, "the session ends", and `ngr-agent connect` exits 1. A reopen that succeeds
    is one `info` entry. An open that cuts a torn last frame off is one `warn` with the byte
    count cut and nothing of the content. The file's open at the start is otherwise not logged:
    a corrupt one ends `ngr-agent connect` with its message and exit 1.

- **On-site approval** (`agent::intake`, ADR-564): a job that starts to wait is one `info`, "the job
  waits for on-site approval", under the job's span, and a decision taken is one `info` with whether
  it approved, under the job's span. An approval token that does not open or read is one `warn` with
  the reason, and one that does not allow the decision one `warn` with which check refused; neither
  carries a job ID, an operator or a byte of the token. A decision that cannot be written is one
  `warn`, "the decision was not recorded", with the error's own text. A decision whose event was not
  appended or recorded is one `warn` when it is taken, then one `warn` per job and start at the
  retry and `debug` after that. A job that has begun and holds no record of its approval is one
  `warn` before it ends.
  A decision on a job that does not wait is one `info` with the job ID and the cause (not in the
  waiting set, superseded, past its start deadline, being decided by another call, or an earlier
  decision stands). A decision's or report's task that fails is one `error`. A decisions file that
  cannot be opened again is one `warn` per try, and a waiting job's attempt that cannot be taken
  back one `warn`.

- **The offline kit** (`agent::offline_kit`, ADR-593): a refusal is one `warn`, "offline kit
  refused". A kit that does not open carries the coarse reason, the envelope's length, for an
  unknown key the fingerprint it offered, and the cause, and no field of the kit other than its version and length. A kit that
  opens and is refused carries the kit ID, the refusal's code and the cause's class (for a document
  that does not load, a link refusal or a job check, the error's own log text and `external` part), never an operator, an owner ID, an agent ID, a
  time or a digest.
  The store of the held kit (`agent::offline_kit::store`, ADR-594) writes one `warn` for a kit it
  does not keep and a run it does not permit, "offline kit refused" with the code (`stale`, the
  gate's reason, `noKit`, `expired` or `runsUsedUp`) and the kit ID where there is one (for a kit
  that does not open, with the cause and, for an unknown key, the fingerprint it offered), and one
  `warn` for a store it cannot use, "offline kit store failed" with the code and the cause's
  class (for a corrupt file the rule it breaks, and for a JSON error its class, line and column).
  Neither carries an operator, an agent ID, a time, a digest or any text of the file.
  Receiving a delivered kit (`agent::offline_kit::receive`, ADR-612) adds one `warn`, "offline kit
  refused", with the kit ID and the answer's outcome for a refusal that the gate, the judgement or
  the store's `keep` does not log: an envelope that is missing or not base64, another kit than the
  message names, a refused token, an expired kit and documents that cannot be fetched, each but the
  expired kit with the cause and its sources. An agent with no source of documents writes one
  `warn` per offer, "offline kit refused: this agent has no source of its documents", with no
  field. File work that does not finish is one `warn`, "the offline kit's task did not finish". The
  control channel (`agent::control`) writes one `warn` for a waiting offer that a newer one
  replaces, "a waiting offline kit was dropped for a newer one", with the kit ID, and one for a kit's task that
  does not finish, "an offline kit's task did not finish", with the task's error.

- **The jobs a restarted agent holds** (`agent::intake`, ADR-513): the entries are under the job's
  span, so they carry the job ID and the generation, and nothing else of the instruction: never an
  operator ID, an owner ID, a VIN or a byte of the envelope. A job that is not held any more at its
  dequeue (it ended, or the ledger holds a later generation) is one `debug` entry, "the job is not
  held any more", and no event. A recorded instruction that no longer verifies is the gate's
  refusal entry (`agent::instruction`, with the coarse reason) and one `warn`, "the recorded
  instruction no longer verifies" with the reason's name, or "names another job than its record";
  an operator that is not allowed any more is one `warn`. A journal that cannot be read for an I/O
  reason, a mark that cannot be written, a `received` event that cannot be appended and an attempt
  that cannot be recorded are each one `warn` saying the job stays open (the error's own text, no
  path); the job is queued again 60 seconds later (held again at the next start when the agent stops
  first). A job that no deadline judges and whose objects were not served in a round (one `warn` per
  dequeue), or whose locks and worker were not ready within 60 seconds, is one `warn` saying the job
  stays open; it is queued again 60 seconds later without a further entry. A job that made no progress in five attempts is
  one `warn`, "a held job made no progress in its attempts", before it ends. A failure before the
  run is the existing "the job cannot start" `warn` (or, for `check_job`, "the job is refused" with
  the error's `external` text), for a job that has begun too; when a begun job's permanent failure
  is replaced by its journal's standing, one more `warn` says so with the failure's code and detail.
  A background task of the dequeue that fails to join (the mark's or the attempt's write) is a `warn`
  too. The held job's span carries the VCI (`external`) from the verified instruction on.

- **The control channel session** (`agent::control`, ADR-471): the entries hold a failure
  class, an HTTP status, a close code, the heartbeat interval and, at `debug`, the start of each
  attempt and the wait before the next one, with its jitter. They never hold the token, the
  challenge, the nonce or the proof, an HTTP body, a message's text, a `commandId`, or the reason
  text of a Close the server sent. A failure class warns once until the next `hello` and is logged
  at `debug` after that; a refusal (403, a 429 on the session route, Close 4002) warns once until
  the server issues a session token again. An answer that must carry the server's proof and does
  not (ADR-504) is a failure class of its own, `session-unproven` (the exchange's 200) or
  `upgrade-unproven` (the 101), with the status; a session 200 that is cut or over 4096 bytes is
  `session-unproven` too. A nonce the upgrade could not draw is `upgrade-random`, an ordinary
  failure, not unproven. Its `warn` carries a fixed text that names both
  possible causes, another process holding the server's port and a changed instruction key (the
  agent registers again), and never the answer, its headers, the nonce or the proof. The
  uploader's and the fetcher's exchanges write the same class under their own prefix, and their route answers that are not proved the class `unproven`.
  `tungstenite` and `tokio-tungstenite` log through the `log` crate, at `trace` and `debug`, the
  upgrade request with its `Authorization` and `Ngr-Nonce` headers, each message's text and a close's reason. The
  agent installs its subscriber with `set_global_default`, which installs no `log` bridge, so none
  of it reaches the operational log. tracing-subscriber's `init()` or `try_init()` would install
  one (its default `tracing-log` feature is on), so switching to them needs a filter that keeps
  those targets out first.

- **The outbox on the control channel** (`agent::control`, ADR-478): the entries hold a failure
  class (`outbox-full`, `outbox-poisoned`, `outbox-write`, `outbox-event`, `event-ack`) and the
  `OutboxError`'s own text; never an event's text, a job ID or a `commandId`. A failed
  `received` append warns once per class until the next `hello` and is `debug` after that. A
  failed rewrite of the outbox file logs the kind of the I/O error, as `Outbox` does. A poisoned
  outbox is opened again before each connection attempt: a success is `info`; a failure other
  than a corrupt file warns once per `hello` cycle with the class `outbox-reopen` and is `debug`
  after that, and the reopen is tried again before the next attempt; a corrupt file is an `error`
  line and ends the session.

- **The installation file** (`agent::installation`, ADR-494), read by `run`, `identify`,
  `identity`, `register` and `connect` after the log starts:
  - A valid file is one `info` entry, "installation file read", with the mode, the profile, the
    startup method and the root key's fingerprint (hex of a hash) as fields. The path and the
    server's origin are in its `external` field, as `file {path} server {origin}`, and only
    there: the origin is the operator's own text and the path may name a user's directory. The
    root key's PEM is never logged.
  - A file that cannot be used is one `error` entry, "the installation file cannot be used",
    with the error's own text as the `error` field (a fixed sentence that names a key and the
    rule it broke, a line number for a syntax error, or an I/O error kind; never a value from the
    file, since `toml`'s own error text, which quotes the line, is not used) and, in `external`,
    `file {path}` and, for a refusal by the writability check, the findings, which name paths.
    The same fixed sentence is printed on standard error by the command.

- **The fetcher** (`agent::fetch`, ADR-497): a fetch that gives up is written once at `warn` with the object's kind (`document`, `artifact` or `plan`), the class (`retry`, `unproven`, `refused`, `local`, `mismatch`, `mismatch-twice`, `not-named`) and the HTTP status where there is one; each retry is written at `debug` with the same words and the attempt's number (a refused TLS handshake with the object server is a retry with the fixed word `object-tls-certificate`, `object-tls-signature` or `object-tls-handshake`); a cached object that failed its check and was deleted is written once per kind at `warn`. Never a URL, a token, a digest, a path, a job ID or a body. The fetcher's token exchange writes the control channel's exchange entries under its own names (`fetch exchange attempt failed`, `fetch exchange refused`). The route and the client write nothing; the cache writes one `warn` when a sweep of its temporary directory cannot remove something. The exchange's lines are the uploader's own code with a different prefix (`crate::data_token`). A route answer that the server did not prove (ADR-504) is one `warn` of the class `unproven` until a route's answer is proved (not until a token is issued: each unproven answer drops the token), `debug` after that, with the status and the fixed text naming both possible causes; never the nonce, the proof or the answer.
- **The uploader** (`agent::uploader`, ADR-495 item 11): a refusal, an abandon, a set-aside entry and a removal that fails are warned once per entry and class; the entry holds the entry's number, its kind (`result` or `commLog`), the class and the HTTP status where there is one (an abandon by the source check has none; begin's proved 409 abandons with the class `begin-conflict` and the status 409), never a URL, a token, a digest, a path or a job ID. Retries are written at `debug` only, a refused TLS handshake with the object server (ADR-505) among them, by the fixed word `object-tls-certificate`, `object-tls-signature` or `object-tls-handshake`, which names nothing the peer sent and never the pin or the URL. An answer to the four routes that was to be a result and that the server did not prove (ADR-504) is one `warn` of the class `unproven`, with the HTTP status and the fixed text naming both possible causes (another process may hold the server's port, or the instruction key changed), until a route's answer is proved, and `debug` after that; never the nonce, the proof, the answer or a URL. The uploader's token exchange writes the control channel's exchange entries under its own names. A ledger that cannot be reopened is written once at `warn`, and one that does not read back once at `error`; nothing is written after a stop. `ngr-agent connect` adds its own lines (`agent::connect`): `info` "uploader stopped" when a stop ended the task (not written when the task had already ended on its own), `warn` "the uploader did not stop in time; the agent exits without it" when it did not end within 10 seconds, and, when the task ended on its own, one `error` "the uploader ended; nothing is uploaded until the agent restarts, and the control channel session goes on" with the reason (`LedgerUnusable`, or none for a panic); the session's lines are unchanged and `connect`'s exit status stays the session's.

## A crate not yet checked

A crate that starts to reach the agent's subscriber before its calls have been checked against
these rules is excluded by the subscriber's safety filter (ADR-348 item 9). The filter runs after
the level filter, and neither the configuration nor a level raise changes it. Its targets come out
of the filter once the crate is checked. The list is `UNCHECKED_TARGETS` in `src/logging.rs`;
it is empty, since every crate the agent links is checked.

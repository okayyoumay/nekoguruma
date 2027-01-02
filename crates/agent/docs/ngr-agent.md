# `ngr-agent`

`ngr-agent` is the binary of the `agent` crate (design 3.3). It has five commands. `run` runs the procedure of a variant's document on a VCI, and `identify` runs
an identification plan's functional presence requests, VIN reads and ECU reads; both are for local
end-to-end runs and tests (below). `identity` creates the agent's key and prints its public key
("`ngr-agent identity`" below), and `register` registers that key with the server and stores the
registration record ("`ngr-agent register`" below), and `connect` runs the control channel session
with that server until it is stopped ("`ngr-agent connect`" below). Its session's intake is the
job intake ("The job intake" below): a command that passes the instruction gate is queued, fetched,
checked and run, and its states are reported to the server. A procedure job is always a document: a bare program has no
declarations to decode with and no declared link, so `run` takes none.

## `ngr-agent run`

```sh
ngr-agent run --vci <name> --mode <device|user> --document <file> [--artifact <file> --artifact-sha256 <hex>] [--api <j2534|dpdu>] [--workers <dir>] [--comm-log <dir>]
```

| Option | Meaning |
|---|---|
| `--vci` | The library name, resolved the same way by the agent (step 3) and the worker service (design 7.1.1). For J2534 v04.04: the registry key name on Windows, the `Name` of a registration definition on Linux. For the D-PDU API: the `SHORT_NAME` of an implementation in the root description file |
| `--api` | The API the VCI's library implements: `j2534` (J2534 v04.04, `j2534-0404-service`; the default) or `dpdu` (the D-PDU API, `iso22900-service`). The names are those of a VCI profile's `[standard] kind` (`ngr-vci-profile`, design 9.3) |
| `--mode` | The device's operating mode (design 6.2), `device` or `user`. Required, and it must equal the mode of the installation file ("Installation file" below, ADR-494): the mode is fixed per device at installation, so the command line names it only to be checked, and a difference is exit status 1 before any lock, state directory or worker. It is passed to the worker (ADR-281 Decision item 2); design 7.2 gives it its meaning for a failed library check: device mode refuses the library, user mode reports the findings and loads it. Both worker services apply it to the checks they run before loading |
| `--document` | A variant's document (design 8.2.6, `.dir`): its procedure is the program, and the job decodes response fields through its variant's declarations (`agent::JobDocument`). The document is checked as `diag_ir::declaration::load_ecu_document` checks it (ADR-296), and one without a procedure, or whose procedure is not exactly one program, is refused (ADR-318). Required, given once. The options `--program`, `--tx-id` and `--rx-id` of earlier versions are gone: they are refused as unknown options (exit status 2) |
| `--artifact`, `--artifact-sha256` | The flash artifact a procedure reads its blocks from (`Op::FlashBlock`, design 8.2.5, 11.3, ADR-336 items 1 and 12), and the SHA-256 the job names for it, 64 hexadecimal digits in either case. Both or neither, each at most once. The file is read once, before any worker starts, and its bytes stay in memory for the job (`agent::Artifact`), so a file changed on disk after the check cannot change a block. See step 1 for the check |
| `--workers` | Directory of worker builds, laid out as `<dir>/<ABI name>/j2534-0404-service[.exe]` and `<dir>/<ABI name>/iso22900-service[.exe]` (design 7.3). Default: `workers` next to the `ngr-agent` executable |
| `--locks` | Debug builds only (a release build refuses it with a usage error, exit status 2, ADR-532): the lock directory for the job's guards ("Job guards" below), as an absolute path, instead of the one "Lock directory" below names. It exists for tests, which give each run a directory of its own |
| `--comm-log` | The directory of the run's communication log (design 8.11, ADR-347), created if missing (on Unix writable and readable by its owner only; an existing directory keeps its permissions, which are not checked); at most once. The run gets a job ID of its own (`run-{unix ms}-{process ID}-{count}`, generation 0), so two runs never share a log, and the log's path is printed on stderr after the run, when the log was opened. A log that ends incomplete is reported on stderr and does not change the exit status. Without it the run writes no log, unless its procedure logs with `diag.log`: then it gets a log of its own in `commlog/` beside `ngr-agent`, as `--workers` defaults to `workers/`, with its path and an incomplete end reported the same way ("Communication log" below) |

The job opens the link its variant declares (`agent::Job::declared_link`, ADR-324):

- The variant must declare exactly one protocol. It must carry `UDS`, under the short name
  `ISO15765` or `ISO_14229_3_on_ISO_15765_2`, without extended addressing.
- The baud rate and the identifiers are the protocol's, within 11 bits.
- `CP_P2Max`, `CP_P2Star` and `CP_RC78CompletionTimeout`, in microseconds, give the timings,
  rounded up to whole milliseconds. Without them the timings are the link's defaults
  (`LinkConfig::iso15765`): P2 1 s, P2* 5 s and a 25 s bound on a response-pending chain.
- The protocol's other ComParams are set on the link as declared, after the link's own, with
  the class the worker takes from the ComParam. Names compare ignoring case.
- Refused, naming the ComParam: a ComParam the link sets itself, one that lets a primitive
  outlast the host's deadline, a name not starting `CP_`, a ComParam declared twice or with a
  unit, a timing of 0 or above 4294967000 us (a value under 1 ms is rounded up to 1 ms), and a value outside an unsigned 32-bit integer
  (ADR-324 item 3). The rules are `diag_ir::link`'s, which the CSV conversion applies too, so
  the lists are in `crates/diag-frontend/docs/csv-tables.md` 4.3 (ADR-406).
- A document whose link cannot be used fails before any worker starts. A ComParam the worker
  does not know, or resolves to one the link already set, fails when the link is set up,
  naming the ComParam.

Keeping a session alive (design 8.2.5, ADR-418, ADR-420). `LinkConfig::keep_alive` is the period
of the worker's cyclic tester present on the job's own link: `Some(2 s)` from
`LinkConfig::iso15765` and from a declared link, `None` for off (a functional link has none). A
period below 200 ms is refused, zero included. With it on, the link open sets, after the
declared ComParams and before the indications, `CP_TesterPresentMessage` `3E 00`,
`CP_TesterPresentReqRsp` 1, `CP_TesterPresentExpPosResp` `7E 00`, `CP_TesterPresentExpNegResp`
`7F 3E`, `CP_TesterPresentAddrMode` 0, `CP_TesterPresentSendType` 0 (every period),
`CP_TesterPresentTime` (microseconds) and `CP_TesterPresentHandling` 1, under the class
`PDU_PC_TESTER_PRESENT`, the message and the two responses as byte fields; a library that
refuses one opens the link without the keep-alive, and `link_opened` says so. A document cannot
declare them. The link's `CP_RC78Handling` and `CP_RCByteOffset` stay as the link sets them, so a
`7F 3E 78` keeps the worker's window open (ADR-419). The worker's tester present runs only in the
link state COMM_STARTED, so a request that is a DiagnosticSessionControl into a non-default
session, sent while the link is still ONLINE, goes as a `CoptStartcomm` (`detail.cop_type`
`startcomm` in its exchange entry), judged as a send-receive is; a start that got no positive
answer makes the host ask the link's status (`GetStatus`). From then on the agent switches
`CP_TesterPresentHandling` by `CoptUpdateparam` as the host's session record (`keep_alive.rs`,
written after every exchange) enters and leaves a non-default session, never by `CoptStopcomm`,
and writes a `keep_alive` entry for each switch; a failed switch-on fails the next call (a
request before it is sent, a `Wait` poll, a runtime read) with `HostError::KeepAliveFailed`.

The link's event stream is read only inside a send-receive's wait and at job end, so the host
also reads it, without waiting, at the start of each request, `Wait` poll and runtime read (the
drain), and passes every notification of every reader through one observer (`KeepAlive::observe`,
ADR-420 item 8). A tester-present error event is noted in a `keep_alive` entry (`action` `error`);
it also makes the session lost when the session record holds a non-default session, and the
next call then fails with `HostError::SessionLost`: a request is refused unsent (cause
`session_lost`, `caused_by` the error's entry, `undetermined`), a `Wait` ends at its next poll,
and the run ends in the host error without a repeat or a new link. An error read with the record
in the default session, or after a lost VCI that ends the link, is logged only; a lost VCI the drain read is reported first (the request is refused after the loss and the link is opened again). A lost-events notice read outside an exchange with a session kept is the session lost too, with a `keep_alive` entry of `action` `events_lost` (the error may have been among the events lost). A stream that failed is reported by refusing the next request, unsent, with `HostError::StreamFailedBeforeSend` wrapping its status (a lost path is then reopened and the request sent; cause `stream_failed` in the log). What the drain reads that
belongs to no exchange keeps its place in the log, and a lost VCI it reads makes the next request
refused after the loss.

The link's resource is named by the ISO 22900-2 (2022)
short names of UDS on dual-wire CAN (Annex B.1, B.2), which both worker kinds resolve
(`agent::link::resource_data`, ADR-319).

Steps (`agent::check_job`, `agent::guards::JobGuards`, `agent::launch::launch_worker`, then `agent::run_program`):

1. Read the document and its procedure, and check the job (`agent::check_job`):
   a program that decodes a field the document
   does not declare (ADR-318), a flash recovery plan whose flash session the document does not declare (ADR-245), a generic send-receive (`Op::SendReceive`, ADR-321) whose
   service the document does not declare with a request and a positive response, or whose
   variant's negative-response shape the workers do not support (ADR-322), a program whose schema version or
   size this VM does not accept, one whose restart declaration `Program::validate` refuses
   (ADR-245) or that is marked an actuator test and has a flash plan (ADR-565), one with a request this build may never send (a release build sends only
   the read-only requests of the variant's application layer; ADR-235 item 8, ADR-247,
   ADR-342), one with a `ReadDtc`, which no build serves (ADR-342), or one that lists more
   than one target (`JobError::SeveralTargets`; the agent opens one link per job, ADR-409), fails here,
   before any worker starts. The same check refuses a job whose artifact does not hash to the name it gives (also when no instruction reads it), a program with a `FlashBlock` and no artifact, and any segment of a flash session the program names (by a `FlashBlock` or a flash recovery plan; artifact offset plus length, overflow-checked) that reaches past the end of the file (`JobError::ArtifactMismatch`, `NoArtifact`, `SegmentOutsideArtifact`). A bad operand, such as a missing constant, fails only when the VM
   reaches it, after the worker has started.
2. Take the job's guards from the lock directory ("Job guards" below), named by `--vci` ("Job guards" below):
   the per-VCI lock, plus the reprogramming slot when the program writes (`Job::writes`; a
   send-receive counts by its declared service, ADR-322).
   The run waits here while another job on the device holds them.
3. Resolve the VCI name the way each worker build resolves it on its side (design 7.1.1). For
   J2534, through `ngr_library_resolver::j2534_0404`: the build's registry view on Windows, the
   registration definition on Linux; in a debug build the `NGR_J2534_DEFINITION_DIR` definition
   directory replaces both. For the D-PDU API, through `ngr_library_resolver::iso22900`: the
   root description file that the build's registry view names on Windows, the fixed root file on
   Linux; in a debug build the `NGR_PDU_API_ROOT_FILE` file replaces both (ADR-282). No
   `config.toml` key names the library (ADR-281 Decision item 1). The first build whose library header (`worker_host::abi::detect_file`) matches the
   build's own ABI is chosen, so the header that selects the build belongs to the file that
   build loads (ADR-240).
   The same builds are tried in the same order for both APIs:
   - Windows x64 agent: the x64 build (64-bit registry view) first, then the x86 build (32-bit
     view, `KEY_WOW64_32KEY`). A VCI registered in both views runs on the x64 build.
   - Windows x86 agent: the x86 build only, so a 64-bit library is not found.
   - Linux: one lookup; the build follows the header's ABI.
4. Pick the API's service build for that ABI with `WorkerLayout::find`. A missing build fails
   as `UNSUPPORTED_ABI`.
5. Launch the service with the library name and the `--mode` value, and a J2534 service also
   with its `long_size`: the resolved registration definition's `LongSize` (design 7.1.1), else
   the ABI's default (7.1.2; ADR-284). An 8-byte `LongSize` for an ABI whose `unsigned long` is
   32 bits wide fails the run before the service starts. Then provision its auth key and connect
   the gRPC client (design 7.4). The job's link set-up (step 6) names its resource by protocol,
   bus type and DLC pins, which both worker kinds resolve (ADR-319), and sets the link's
   ComParams by their ISO 22900-2 (2022) short names (Annex B.3). A run with `--api dpdu` is
   tested end to end on `iso22900-mock` with a simulated ECU attached (ADR-299,
   `crates/iso22900-service/tests/ngr_agent_dpdu_end_to_end.rs`).
6. Run the program under the request policy and the default job limits (ADR-235; a request that fails at the ECU or the bus and is safe to repeat is sent again up to `JobLimits::max_primitive_repeats` times, "Repeating a failed primitive" below, and a lost path to the VCI continues on a new link under the conditions of "Continuing after a lost path"). The run takes its worker through `launch::RelaunchingWorker`, which owns the worker's process and starts a new worker by the launch recipe of step 5 if the process exits during the run (ADR-394, "A worker that exited" below). Then stop
   the worker in the source's process slot, which holds the current one, and release the guards. The stop request may take up to 2 s to be answered; a
   worker that has not exited 5 s after that is killed and reported on stderr. When the job's link was not confirmed closed and the worker
   cannot be stopped either, the run fails with "the worker may still hold the VCI", and the
   locks stay held until the process exits (ADR-258). The policy is read-only, except that a debug build may send any request once
   the worker's VCI has identified itself as `sim-vci` (ADR-247) or `iso22900-mock` (ADR-331); a program that needs more
   than the VCI allows is refused after the link opens, before its first instruction runs.
   On that permission the `FlashTransfer` instruction also works (ADR-250); `SecurityAccess`
   stays refused, since an agent without a server has no key source (design 8.10, ADR-259).

## Data transfer

`FlashTransfer` sends one TransferData request (service 0x36) per instruction and requires a
positive response that echoes the block sequence counter; a negative response or a wrong echo
fails the job (ADR-250). The instruction's `block` operand is constant per instruction, so the
host ignores it and keeps its own count of the blocks of the transfer: the counter is 1 for the
first block after a RequestDownload (0x34, a `ServiceRequest` answered positively) sent through
the host, rises by one per confirmed block and continues at 0 after 0xFF (ISO 14229-1:2026
clause 14.4). Only a positive 0x34 begins a transfer. RequestUpload (0x35), RequestTransferExit
(0x37), RequestFileTransfer (0x38), DiagnosticSessionControl (0x10) and ECUReset (0x11) end it
whatever the response, and so does any failed block: a negative TransferData response, a wrong
echo or no response (a new RequestDownload is needed; a same-counter retry could leave a gap).
The positive RequestDownload response also sets the transfer's limit: its
maxNumberOfBlockLength (clause 14.2.3, the length its lengthFormatIdentifier's high nibble
names), which counts the whole TransferData request, SID and counter included. A block whose
`2 + data.len()` exceeds it fails as `HostError::BlockTooLong` before it is sent, and the
tracked transfer stays as it was (ADR-336 item 12). A positive response with no readable limit
(a length of 0, a reserved low nibble that is not 0, or not exactly the length it names) still
begins the transfer, which the ECU has accepted, but its first block fails as
`HostError::NoBlockLength` before it is sent; a limit wider than 64 bits is never reached.
A `FlashTransfer` with no tracked transfer is an error and sends nothing, and a
`ServiceRequest` for 0x36 is refused, both before the link opens (`check_program`) and by
the host. `Program::validate` refuses a plan with 0x10, 0x11, 0x35 or 0x38 between its
RequestDownload and RequestTransferExit, or with a jump from the transfer back to the
RequestDownload or before it, so a valid program does not end its transfer before the
RequestTransferExit (ADR-250). `WorkerHost::transfer_block_index` gives the number of
confirmed blocks (`Some(0)`: started, none yet), which the write-job journal records
(ADR-244); it is a `u64`, so the journaling runner converts it for `commit_block` and never
commits 0 (ADR-252).

## Output and exit status

| Exit status | Meaning | Output |
|---|---|---|
| 0 | The program ran to its end | The final `diag_ir::VmState` as one line of JSON on stdout. A negative response is a value on the stack, not a failure, and neither is the silence of a request whose positive response is suppressed (an empty value, ADR-408; for a request longer than one classic CAN frame only with a confirmed send, and never with an error event bound to the primitive) |
| 1 | The installation file is absent, refused, not valid or not readable by the agent's account, or `--mode` is not its mode ("Installation file" below; nothing else has happened yet); reading the document, launching the worker or the job failed (including a procedure that ended itself as failed, `JobError::ProcedureFailed`), the worker may still hold the VCI after a failed link close, or the final state holds a non-finite float (infinity or NaN), which JSON cannot represent | The reason on stderr |
| 2 | Invalid command line | The error and the usage on stderr |
| 3 | The installation file cannot be read for a reason other than a refusal of access ("Installation file" below); nothing else has happened yet, and a retry may help | The reason on stderr |

The worker's own log goes to stderr.

## `ngr-agent identify`

```sh
ngr-agent identify --vci <name> --mode <device|user> --plan <file> [--document <file>]... [--api <j2534|dpdu>] [--workers <dir>] [--comm-log <dir>]
```

Runs the functional presence requests of an identification plan, then reads the VIN its VIN
rules name, then reads the ECU definitions it names in the order ADR-327 item 4 gives, with the
fields the candidates' matching rules read, narrowing the candidates on what the reads, the VIN
rules and those fields show (`run_identification`, ADR-396, ADR-399, ADR-401, ADR-402, ADR-403;
design 8.8.2), and prints the report, which lists the remaining candidates, the rule fields and
the component values the rules gave. `--vci`, `--api`, `--mode`, `--workers`, the debug-only `--locks` and
`--comm-log` mean what they mean for `run`, and both commands run their job in one shell, a
library function the intake shares (`agent::vci_shell::run_on_vci`, ADR-397, ADR-511 item 9):
the guards, the worker's launch, its source with the slot, and the worker's stop with the
guards' release. The binary adds the communication log's setup and the report of its path.
The differences:

| Option | Meaning |
|---|---|
| `--plan` | The identification plan (`diag_ir::plan::IdentificationPlan`, ADR-395). Required, given once. The command passes no job instruction, so an unsigned plan is accepted as a development path; given a verified instruction, `load_plan` refuses a plan its plan hash does not name (below); the server-connected intake is to pass one, and no production caller does yet |
| `--document` | A document the plan names, by its hash. Any number, including none. The same file twice is one document. A document the plan does not name is ignored, with a warning on stderr. A document the plan names and that is not supplied refuses the plan |
| `--artifact`, `--artifact-sha256` | Not accepted: the job reads no artifact (unknown options, exit status 2) |

The installation file is read first, as for `run`. The plan and the documents are read and checked (`load_plan`, `check_plan`) before the log
directory is made, a lock is taken or a worker starts. The job takes the per-VCI lock
(`JobGuards::take_vci_only`), since it sends only the presence request and read-only requests
(the VIN and the ECU definitions' identification requests), and the lock of the vehicle whose VIN it established (below, ADR-399); it keeps a
communication log only when `--comm-log` is given. The log's header names the job as an
identification job and carries the plan's SHA-256 (`job.plan_sha256`); `vci_connected` names the
API and the width as a procedure's does.

| Exit status | Meaning | Output |
|---|---|---|
| 0 | The job ended: the report, including a run whose presence section is interrupted (`presence_interrupted`), whose VIN phase is interrupted (`vin_interrupted`), whose ECU phase is interrupted (`ecu_reads_interrupted`) or whose tables the VCI refused | The `IdentificationReport` as one line of JSON on stdout (it holds the VIN when one was established, the ECU reads and entry states, ADR-401, and the rule fields and component values, ADR-403) |
| 1 | The installation file is absent, refused, not valid or not readable by the agent's account, or `--mode` is not its mode ("Installation file" below), before the plan is read; the plan or a document cannot be read (`cannot read <path>`) or the plan is refused (`plan refused: ...`), both before the VCI; the job failed (`job failed: ...`, nothing on stdout; among them guards still marked after the VIN phase's last close when an ECU read remains, `LinkUnconfirmed`); or the worker may still hold the VCI after a failed link close | The reason on stderr |
| 2 | Invalid command line | The error and the usage on stderr |
| 3 | The installation file cannot be read for a reason other than a refusal of access ("Installation file" below); nothing else has happened yet, and a retry may help | The reason on stderr |

## Installation file

What the installation decides for this device (design 6.2, 6.5, 6.7; ADR-494) is one TOML file, `agent.toml`, which every command reads (`agent::installation`): `run` and `identify` use its mode only, and `identity`, `register` and `connect` also use the server and the root key as described under each.

**Location.** Beside the worker's `config.toml` in the fixed system directory: `/etc/nekoguruma/agent.toml` on Linux, `%ProgramData%\nekoguruma\agent.toml` on Windows. `vci_service_config::agent_installation_file()` gives it: the build-time `NGR_AGENT_INSTALLATION_FILE` (default `nekoguruma/agent.toml`, relative to the fixed system directory or absolute), and, in debug builds only, a non-empty runtime variable of the same name (ADR-228, ADR-073). A release build reads no variable, so a test machine without the file at the fixed location exits 1 from every command.

**Check.** Before it reads a byte the agent runs the design 7.2 writability check (`Policy::system`) on the file and its ancestors, in both modes: unlike the worker's configuration file there is no lenient user mode, so a user-mode account cannot change what its own agent installed. A file or directory that a regular user can change, an owner that is not a system principal, a path that is not a regular file and an entry that cannot be inspected are refusals. A symbolic link is judged by the check's own rule: a link owned by a trusted owner to a file that passes is accepted. Only a debug build that has the location override also trusts the user it runs as to own the file. The directory `/etc/nekoguruma` therefore must be owned by root; a server that runs as another account keeps its own files elsewhere (`crates/server/docs/ngr-server.md`).

**Reading.** The file is read as bytes, at most 64 KiB, checked as UTF-8 (a leading byte order mark is accepted, CRLF line endings too) and parsed to a TOML table that the agent validates by hand. No message repeats a value from the file, a syntax error names its line only, and an unknown key is named only when it is a short word of lower-case letters, digits, `_` and `-`.

| Key | Rule |
|---|---|
| `mode` | Required: `device` or `user` |
| `server_url` | Required: the pinned origin `http://127.0.0.1[:port]` (the `--server` form, any spelling the origin parser unifies, kept in its canonical text) |
| `distribution_root_pem` | Required: one P-256 public key in SPKI PEM form (design 11.1). Parsed only, its fingerprint is logged, and the agent holds the parsed key; nothing verifies against it before M6 |
| `profile` | Optional: `local` (the default); `standard` is refused until it exists. Recorded and logged only, since `local` is the one profile that exists |
| `startup` | Optional: `explicit` or `auto`; `auto` for a device and `explicit` for a user by default; `explicit` with `device` is refused. The agent only logs it: the start-up artifacts act on it (design 6.5) |
| `lock_dir` | Optional: an absolute path with no `..` component. When set, `run`, `identify` and `connect` take their VCI locks and the reprogramming slot in it; it must already be a directory, which the installation creates and the agent never does (the Linux steps under "Installation (Linux)" and the Windows script under "Installation (Windows)" do), owned by the system under directories no regular user can change ("Lock directory" under "Job guards", ADR-532, ADR-535) |
| `lock_owners` | Optional: an array of strings, each a decimal uid on Unix or a SID (`S-1-...`) on Windows. The accounts, besides the system's and the agent's own, that may own a lock file in the lock directory: list every account an agent of the device runs as. A value of another form is refused when the file is read ("Lock file owners" under "Job guards", ADR-540) |
| `local_port` | Optional: an integer from 1 to 65535, 8099 by default, and not the port of `server_url`. The port of the loopback listener (design 5.2), which `register` sends to the server. The listener takes the registered port, so a change takes effect only after `register --replace` (ADR-578). While a job waits for on-site approval the agent listens there ("The on-site approval listener", ADR-579) |

An unknown key is refused. The first problem found decides, in a fixed order: the syntax, an unknown key, then `mode`, `server_url`, `distribution_root_pem`, `profile`, `startup`, `lock_dir`, `lock_owners` and `local_port`.

**The order in `main`.** The command line is parsed (exit 2), the operational log starts, `register`'s terminal check on standard input runs (exit 2), and then the file is read, once, before the key, a lock, a worker, the communication log directory or a connection. `--mode` stays required and must equal the file's `mode` (exit 1 on a difference, with both modes named: they are fixed words). `run` and `identify` use the installed mode (no server check), which they pass to the worker; they and `connect` use the installed `lock_dir`. The other commands use the installed mode and origin: `register` takes the server from the file (`--server` is optional and must be the same origin), and `connect` compares the record's origin with the installed one (below).

| Exit status | Meaning |
|---|---|
| 1 | The file is absent (also when it is removed between the check and the open), refused by the check, not readable by the agent's account (a refusal of access after the check passed: a restart does not give the account access), larger than 64 KiB, not UTF-8, not valid TOML, has an unknown key, lacks a required key or has a value that breaks its rule; or `--mode` is not the installed mode |
| 3 | Any other read error (a device error, a file swapped for a non-regular one after the check; a non-regular file at the check is a refusal, exit 1): nothing was changed and a retry may help |

**Log.** A valid file is logged at `info` with the mode, the profile, the startup method and the root key's fingerprint; its path and the origin appear only in the entry's `external` field. A refusal is logged at `error` with the findings, which name paths, in `external`; the message on standard error is fixed wording (`operational-log.md`).

## `ngr-agent identity`

```sh
ngr-agent identity --mode <device|user> [--service --output <file>]
```

Loads the agent key (design 6.4, ADR-459) from the key store of the build and mode, creating it once when the store holds none, and prints one line of JSON on stdout: `public_key_pem` (the SPKI document as PEM), `fingerprint` (the SHA-256 of the SPKI DER as 64 lowercase hexadecimal digits) and `created` (true only for the process that created the key). `--mode` is required: the key's name, the store and the state directory depend on the mode, and it must be the mode of the installation file ("Installation file" above), which the command reads first. The only other options are `--service` and `--output`, which come together: on Windows in device mode they run the command once as the service, with the line in the file in place of stdout ("Windows service" below). The command needs no worker and no VCI, and `run` and `identify` never touch the store (they read the installation file, as every command does).

| Exit status | Meaning | Output |
|---|---|---|
| 0 | The key was found or created | The JSON line (under `--service`, in the `--output` file) |
| 1 | Under `--service`, the `--output` file cannot be created (something is at the path) or written (the key is then in place); the installation file is absent, refused, not readable by the agent's account, not valid or for the other mode ("Installation file" above); this build or mode has no key store (a build for a platform other than Linux and Windows; on Linux in device mode `CREDENTIALS_DIRECTORY` is unset, empty or relative, so start the command from its unit or with `systemd-run`, "Installation (Linux)" below), the store holds no key and cannot create one (an administrator provisions it, `ngr-agent provision-key` below), randomness is unavailable, or the debug variables are wrong | The reason on stderr |
| 2 | Invalid command line | The error and the usage on stderr |
| 3 | The installation file cannot be read for a reason other than a refusal of access; the store, the creation lock or the state directory is unavailable or cannot be used; nothing changed. A store that is unavailable or a creation lock held by another process may pass on a retry; a state directory or lock file that cannot be used needs its cause fixed first | The reason on stderr |
| 4 | A key is present and cannot be used (the store cannot decrypt it, or it is not a P-256 private key); the store is untouched, and registering again needs an explicit reset | The reason on stderr |

### Agent key

`agent::identity::load_or_create` reads the key from the store by its name, `nekoguruma-agent-key.<mode>.v1`, whose value is the PKCS#8 DER of the key. Only when the store positively answers that it holds nothing does it create one (ADR-460):

1. Take the exclusive lock on `<state directory>/identity/<name>.lock`, polling every 20 ms for up to 10 seconds. A process that races another waits, then adopts the winner's key; a holder stuck longer makes the waiter report the store unavailable (exit 3).
2. Read again, and adopt a key that appeared.
3. Generate a key, create it in the store (which never replaces), read it back and use what the store returns. A create that reports a failure after the key is in place is read back the same way and the key adopted, with `created` false.

A store that cannot create (`SecretStore::can_create()` is false, as for the systemd credential below) skips steps 1 to 3: its first absent read is "not provisioned" (exit 1) at once, with no lock file, no state directory and no key generation. A present key is loaded as before, and a store that claims it can create but answers that it cannot still ends as "not provisioned" (ADR-498).

So two processes that race create one key, a key that is present needs no lock and no writable state directory, a store that cannot be read is never taken for an empty one, and an undecryptable or malformed key is reported and never overwritten. The lock file is never deleted. The loaded key stays in memory (the `Signer` of `AgentKey`), so a store that locks later does not stop a reconnection. Later code that needs the key calls `load_or_create` (or `agent::identity::agent_key`) and never the store's `put_new`; a key reset must take the same lock.

A release build on Linux selects the Secret Service store in user mode (below) and the systemd credential store in device mode (below); it reads no `NGR_` variable, and the device store reads only `CREDENTIALS_DIRECTORY`, which must be an absolute path (unset, empty or relative is no store, exit 1). A release build on Windows selects the DPAPI store in both modes and reads no `NGR_` variable (below). A debug build selects a store only on request: the plain-file store for tests when both `NGR_AGENT_KEY_STORE=file` and an absolute `NGR_AGENT_STATE_DIR` are set, the Secret Service store when `NGR_AGENT_KEY_STORE=secret-service` and the mode is user, so a test never writes into a developer's keyring by accident, the credential store when `NGR_AGENT_KEY_STORE=systemd-credential` and the mode is device, and the DPAPI store when `NGR_AGENT_KEY_STORE=dpapi` on Windows (either mode; on another platform the value is no store); neither variable is read in a release build, and the plain-file store is not compiled there.

**The Secret Service store** (Linux user mode, `agent::identity::secret_service`, ADR-496). The key is one item whose attribute `nekoguruma-secret-name` holds the secret's name, its value the key's PKCS#8 DER. Each read or create opens a new session-bus connection, uses a `plain` session and bounds the connection's setup and each call to 5 seconds. A read searches the whole service: no item, with the `default` alias naming an unlocked collection, is absent; one item is read; two or more items, locked or not, are undecryptable (exit 4, one warning with the count; registering again does not help until one item is deleted by hand). A create goes only to the default collection, never replaces, and finds any existing item as already there. Everything else is unavailable and retried: no session bus, no Secret Service, no answer in time, no default collection, a locked collection or item, an item gone between the search and the read, and a create that fails or answers with a prompt. The agent never unlocks the keyring, creates a collection or runs a prompt, so a keyring that is locked keeps it unavailable until something outside it unlocks the keyring.

**The DPAPI store** (Windows, both modes, `agent::identity::blob_store` and `agent::identity::dpapi`, ADR-507). The key is the file `<state root>\identity\<name>.dpapi` (the state root is `%LOCALAPPDATA%\nekoguruma` of the account the agent runs as, in both modes, or the debug `NGR_AGENT_STATE_DIR`): the 8 bytes `NGRDPAPI`, the format byte 1 and a DPAPI blob made with `CRYPTPROTECT_UI_FORBIDDEN` for the account (never the machine) and an entropy of a fixed domain separator and the secret's name, so a blob copied to another name does not open. At most 16 KiB are read, from a handle that does not follow a link. Absent: no file, the state root's parent directory exists and `GetProfileType` says the profile is local or roaming. Unavailable (exit 3, retried): no file with the parent directory missing or the profile temporary, mandatory or unreadable; a link, a directory or any other I/O error at the name; a DPAPI refusal with a code other than `ERROR_INVALID_DATA` and `NTE_BAD_KEY_STATE`. Undecryptable (exit 4, left as it is): a file over 16 KiB, shorter than its header, with another magic or format byte (a plain key, an empty file), or a blob DPAPI refuses with one of those two codes (a changed byte, another name, another account's blob). A key that is present is read without the profile check; creating one needs a persistent profile. A create writes `<name>.dpapi.tmp`, syncs it and hard-links it to the name without replacing, so the key appears whole or not at all; a stale temporary reads as absent and the next create removes it. The state directory's file system must support hard links. The file inherits the profile's ACL and the store sets none; a profile reset loses the key (exit 4 or a new key, then register again). A command run as another account (an administrator's shell running `identity --mode device`) makes a key in that account's profile, which the service does not read. The real-DPAPI tests run in `core-windows`; `windows_service_account` (`NGR_TEST_WINDOWS_SERVICE_ACCOUNT=1`) runs the debug `identity --mode device` through a service under `NT SERVICE\<name>` twice and reads its blob as the test's own account.

**The systemd credential store** (Linux device mode, `agent::identity::systemd_credential`, ADR-498). It reads one file, `$CREDENTIALS_DIRECTORY/nekoguruma-agent-key.device.v1`, which the unit's `LoadCredentialEncrypted=` decrypted before the agent started, and never writes. The file is opened without following a symlink and without blocking (so a FIFO does not hang it) and must be a regular file; at most 16 KiB are read. A missing file in an existing directory is absent ("not provisioned", exit 1, nothing created). Unavailable, and so exit 3: a missing credential directory or one that is not a directory, a file the account cannot open, a symlink, a directory, a FIFO or a device at the name, any other I/O error. A file longer than 16 KiB, an empty one and one that is not a P-256 PKCS#8 key are unusable (exit 4) and left as they are. No message holds a path or bytes. When the unit's credential is missing or does not decrypt, systemd fails the unit before the agent runs, and `Restart=on-failure` keeps retrying it, so an unprovisioned device shows as a failing unit, not as the agent's exit 1.

### State directory

`agent::state` resolves where the agent keeps its state, per mode (design 6.2, ADR-460):

| Mode | OS | Root | Created by |
|---|---|---|---|
| user | Unix | `$XDG_STATE_HOME/nekoguruma` (absolute), else `~/.local/state/nekoguruma` | the agent, 0700 |
| user | Windows | `%LOCALAPPDATA%\nekoguruma` | the agent |
| device | Unix | `/var/lib/nekoguruma` | the installation: the shipped systemd unit (`StateDirectory=`, 0700, the `ngr-agent` account; "Installation (Linux)" below); the agent creates only sub-directories, and a missing root is an error |
| device | Windows | the service account's own `%LOCALAPPDATA%\nekoguruma` | the agent |

#### Installation (Linux)

Two files in `packaging/` install the device-mode agent on Linux: `systemd/ngr-agent.service` (runs `/usr/bin/ngr-agent connect --mode device` as `ngr-agent`, with `StateDirectory=nekoguruma` and `StateDirectoryMode=0700`, so systemd creates the device root above) and `sysusers.d/ngr-agent.conf` (creates that system account without a login shell). The unit has no `DynamicUser=`: the state directory and the agent key must belong to one account across restarts. The unit restarts the agent after exit 3 and after a crash, and not after exit 1, 2 or 4 (see "`ngr-agent connect`" for the statuses), since a restart cannot repair those. `crates/agent/tests/packaging.rs` checks that the unit, the sysusers file and `agent::state::DEVICE_ROOT` agree. The installation file ("Installation file" above) is part of the installation: `/etc/nekoguruma/agent.toml`, owned by root and not writable by anyone else, in a directory owned by root, with `mode = "device"`, the server's origin and the distribution root key. The unit's `connect --mode device` exits 1 without it, and the unit does not restart after exit 1. The agent and its worker builds go under `/usr/lib/nekoguruma`, owned by root and writable by no one else (design 7.3, ADR-552): the agent as `/usr/lib/nekoguruma/ngr-agent`, with `/usr/bin/ngr-agent` a symbolic link to it, and the workers as `/usr/lib/nekoguruma/workers/<ABI>/j2534-0404-service` and `iso22900-service` for each ABI the host bundles (`linux-x86_64` and `linux-x86` on x86_64, `linux-arm64` and `linux-armhf` on aarch64). The agent looks for its workers in the `workers` directory beside its executable (`--workers` under "`ngr-agent run`"), and Linux gives the executable's path with symbolic links resolved, so the agent started as `/usr/bin/ngr-agent`, as the units start it, finds `/usr/lib/nekoguruma/workers`; `crates/agent/tests/cli.rs` runs the agent through such a link in another directory and checks that it runs the worker beside its binary, not one beside the link. A host without the 32-bit runtime still takes the 32-bit builds: the capabilities report ("Capabilities report" below) then names the runtime, `runtimeMissing`, as what is missing, not the worker. To install, with the agent binary `ngr-agent`, the worker builds in `workers/<ABI>/` and an `agent.toml` written for this device in the current directory (the order is files, provision the key, issue the code, register, enable):

```sh
install -d -m 0755 -o root -g root /usr/lib/nekoguruma /usr/lib/nekoguruma/workers
install -m 0755 -o root -g root ngr-agent /usr/lib/nekoguruma/ngr-agent
ln -sfn /usr/lib/nekoguruma/ngr-agent /usr/bin/ngr-agent
for abi in linux-x86_64 linux-x86; do   # linux-arm64 linux-armhf on aarch64
  install -d -m 0755 -o root -g root /usr/lib/nekoguruma/workers/$abi
  install -m 0755 -o root -g root workers/$abi/j2534-0404-service workers/$abi/iso22900-service \
    /usr/lib/nekoguruma/workers/$abi/
done
install -d -m 0755 -o root -g root /etc/nekoguruma
install -m 0644 -o root -g root agent.toml /etc/nekoguruma/agent.toml
install -m 0644 packaging/sysusers.d/ngr-agent.conf /usr/lib/sysusers.d/ngr-agent.conf
install -m 0644 packaging/systemd/ngr-agent.service /etc/systemd/system/ngr-agent.service
systemd-sysusers
systemctl daemon-reload
ngr-agent provision-key --mode device      # prints the fingerprint to issue a registration code for
# issue the registration code for that fingerprint on the server, then register under the unit's environment:
systemd-run --wait --pipe -p User=ngr-agent -p Group=ngr-agent \
  -p StateDirectory=nekoguruma -p StateDirectoryMode=0700 \
  -p LoadCredentialEncrypted=nekoguruma-agent-key.device.v1:/etc/credstore.encrypted/nekoguruma-agent-key.device.v1 \
  /usr/bin/ngr-agent register --mode device --server-key <hex> < code.txt
systemctl enable --now ngr-agent.service
```

The device key is a systemd credential (ADR-498): the unit's `LoadCredentialEncrypted=nekoguruma-agent-key.device.v1:/etc/credstore.encrypted/nekoguruma-agent-key.device.v1` has systemd decrypt it for the service, and `ngr-agent provision-key` makes it once, as root, before anything else needs it (it needs systemd 250 or later). The agent's account cannot read `/etc/credstore.encrypted`, and the key store reads only `$CREDENTIALS_DIRECTORY`, so `identity` and `register` in device mode run under `systemd-run` with the unit's account (`User=ngr-agent`, `Group=ngr-agent`), state directory (`StateDirectory=nekoguruma`, 0700) and credential, as above; `--pipe` passes standard input, which `register` reads the code from. `systemd-run` with a `StateDirectory=` creates `/var/lib/nekoguruma` for the account as the unit would. Started from a shell without those, `identity` exits 1 ("no key store": `CREDENTIALS_DIRECTORY` is not set), and with the credential not provisioned it exits 1 ("not provisioned"). The unit itself fails at start, before the agent runs, while the credential is missing or does not decrypt, and its restart policy keeps trying; after the key is provisioned a running unit is restarted to see it. After registering, `systemctl enable --now ngr-agent.service` starts the connection; `connect` before registering exits 1 (not registered) without a restart. The unit's `RestartPreventExitStatus` is not changed for the credential: the status for a credential that cannot be loaded stays restartable. `crates/agent/tests/packaging.rs` checks the unit's `LoadCredentialEncrypted=` line, and that it carries no other credential directive, against `agent::identity::DEVICE_CREDENTIAL_NAME` and `DEVICE_CREDENTIAL_PATH`.

For user mode, `packaging/systemd/user/ngr-agent.service` is a systemd user unit that runs `/usr/bin/ngr-agent connect --mode user` at login (design 6.5). It is installed only when the installation file's `startup` is `auto`; with `explicit` the user starts the agent and nothing is installed. It runs as the user who logged in, with no `StateDirectory=` and no credential: the agent creates the user state root above itself and keeps the key in that user's Secret Service ("Agent key" above), which it keeps retrying while the keyring is locked or not running yet. Its restart policy is the device unit's, since `connect`'s exit statuses do not depend on the mode. The unit lives as long as the user's service manager: without lingering, the manager stops it at the user's last logout, which is a stop like any signal; with lingering enabled for the user (`loginctl enable-linger`), the manager is started at boot and kept after logout, so the agent starts before anyone logs in and stays connected after the user leaves, until `systemctl --user stop` or a signal stops it. An installation that wants the agent tied to a login leaves lingering off for the users it serves. `crates/agent/tests/packaging.rs` checks its command line, that it sets no account, state directory or credential, that it is wanted by `default.target`, and that its restart directives equal the device unit's. With an `agent.toml` for user mode (`mode = "user"`, `startup = "auto"`) installed as above, an administrator installs and enables it for every user, and each user registers once from their own session:

```sh
install -m 0644 packaging/systemd/user/ngr-agent.service /usr/lib/systemd/user/ngr-agent.service
systemctl --global enable ngr-agent.service
# as each user, after issuing their registration code:
ngr-agent register --mode user --server-key <hex> < code.txt
systemctl --user restart ngr-agent.service
```

An agent started before its user registered exits 1 (not registered) and is not restarted, hence the restart after `register`.

**The lock directory.** The agent never creates the installation file's `lock_dir` ("Job guards" below, ADR-532), so on Linux the administrator creates it as part of the installation, before the agent first runs, and only when `agent.toml` names one; without the key each account uses `locks` in its own state directory and nothing is created. The directory is owned by root (ADR-535), and so is every directory above it, none of them writable by a regular user: a path of its own such as `/var/lib/nekoguruma-locks`, not one under the device state root, which belongs to the `ngr-agent` account. Its mode gives the agents' accounts what the job guards need (create, list and read files; the sticky bit, since the directory is writable by others than its owner, `agent::guards`; ADR-257):

```sh
# device mode: the one ngr-agent account, through its group
install -d -m 1770 -o root -g ngr-agent /var/lib/nekoguruma-locks
# user mode with several users' agents: every user
install -d -m 1777 -o root -g root /var/lib/nekoguruma-locks
```

When the agents of several accounts share it (user mode on a shared device), `lock_owners` in `agent.toml` lists the uid of every one of them (ADR-540), since an agent trusts a lock file of another account only then; a device-mode agent runs as one account and needs none. A user added later is added to `lock_owners` too, else the other agents refuse that user's lock files and the takes that meet them fail.

Each kind of state has a sub-directory of its own: `identity` holds the key's lock file and the debug store, `registration` the registration record, its lock, the issue-time mark file `<agent-id>.issue-mark.v1.json` (below) and the received-jobs ledger `<agent-id>.received-jobs.v1` ("Received-jobs ledger" below) with its lock `received-jobs.lock`, the resume-attempts file `<agent-id>.resume-attempts.v1` ("Resuming held jobs" below) with its lock `resume-attempts.lock`, the on-site decisions file `<agent-id>.on-site-decisions.v1` ("The job intake" below) with its lock `on-site-decisions.lock`, the held offline kit `<agent-id>.offline-kit.v1.json` ("Offline kit store" below) with its lock `offline-kit.lock`, `control` the control channel session's connection lock, `outbox` the outbox (below), `uploads` the upload ledger (below), `objects` the object cache ("Fetching a job's objects" below) and `journal` the write-job journal (`agent::journal::journal_dir`, and `JournalSetup::in_mode_dir` for a job's setup). The journal is linked into place with a hard link, so the first time a process resolves `journal` it also probes that its file system supports hard links (FAT and exFAT do not): the probe creates a file named after the process and a count, links it and removes both, so probes running at once never remove each other's files and a name already taken is skipped, and a directory that fails is refused with the reason (no path in the message). A sub-directory is created readable by its account only, and on Unix one that is writable by its group or others is refused. The operational log's directory (below) keeps its own rules.

## `ngr-agent provision-key`

```sh
ngr-agent provision-key --mode device [--with-key <auto|host|tpm2|host+tpm2>]
```

Linux device mode only, as root: creates the agent key once for the systemd credential store (design 6.4, ADR-498). `--mode` is required (`user` is refused, exit 1, since the user mode has its own store); `--with-key` says what `systemd-creds` seals the key to and takes one of the four values (default `auto`; anything else is a usage error). The key is sealed without PCR binding (`--tpm2-pcrs=`), so a firmware update does not make it unreadable. The steps, each stopping the command before the next:

1. A release build requires `geteuid() == 0`. A debug build with the variable `NGR_AGENT_CREDSTORE_DIR` (an absolute directory) uses that directory as the target and does not check for root or owner; a release build reads no variable. Then the installation file must be there and be for the device mode (exit 1 otherwise; a file that cannot be read for a reason other than a refusal of access is exit 3), as for every command.
2. The target directory is `/etc/credstore.encrypted`. When missing it is created 0700 (its last component only; the parent must exist). A directory that is not owned by root (release), that its group or others may write, or that is a symlink or not a directory is refused (exit 1).
3. Anything at `nekoguruma-agent-key.device.v1` in it, found with `lstat` (a dangling symlink and an empty file count), is exit 5, before a key is generated and before the tool is started. The command never replaces a key; resetting one is the administrator removing the file and provisioning again (the agent must then register again).
4. `systemd-creds` must be on `PATH` (absolute entries only); without it, exit 1 with "needs systemd 250 or later", before a key is generated. A release build accepts only a tool whose file and every directory above it (links resolved) are owned by root and not writable by their group or others; a debug build with the moved target directory keeps the plain lookup. The tool runs with a cleared environment: `PATH`, `LANG` and the `LC_*` variables, nothing else.
5. A P-256 key is generated as `load_or_create` does (PKCS#8 DER, `Zeroizing`); no randomness is exit 1.
6. `systemd-creds encrypt --name=nekoguruma-agent-key.device.v1 --with-key=<k> --tpm2-pcrs= - -` is started with the key on its standard input and the ciphertext read from its standard output (at most 64 KiB). The plaintext is in no argument, no environment variable and no file. The tool's standard error is the command's own. The tool runs in its own process group, and the whole run, the read of its output included, is bounded by 60 seconds: past it the group is killed. The group is killed again when the tool exits, so a descendant that kept the output open does not hold the command; one that left the group is caught by the bound. The size cap is checked before the status. The tool runs as a background job of its own, so on a terminal with `stty tostop` set it may stop at its first write to stderr, and the command then times out with exit 3. The tool is killed if the provisioner dies (an interrupt or termination); a descendant it started in its group is not, and may outlive it. An oversize or empty answer, a timeout and an I/O failure are exit 3, and a non-zero status is exit 1. Nothing is written.
7. `systemd-creds decrypt --name=nekoguruma-agent-key.device.v1 - -` is run on the ciphertext, and its output must be a key with the generated public key. A failure or a mismatch is exit 3, with nothing linked.
8. Under an exclusive lock on the directory the ciphertext is linked into place with `journal::create_linked` (a temporary file `<name>.tmp`, a stale one removed first, mode 0600, synced, hard-linked, never replacing): two runs at once end as one exit 0 and one exit 5. A stale `<name>.tmp` is also removed, under the same lock, when the credential already exists (exit 5). When the write fails after the link was made (a sync or a reopen), the message says that the credential is in place but was not synced, to check it and restart the unit; otherwise it says nothing is in place.

It prints `public_key_pem`, `fingerprint` and `created` (always true) as one JSON line on stdout, as `identity` does, and says on stderr that a running unit must be restarted. The fingerprint is what the registration code is issued for. It logs to stderr only and sets up no log file.

| Exit status | Meaning |
|---|---|
| 0 | The credential was created |
| 1 | It cannot be done as asked: not root (release), `--mode user`, no installation file or one for another mode (an installation file that cannot be read for a reason other than a refusal of access is exit 3), not Linux, a refused target directory, no `systemd-creds` on `PATH`, the tool refused (a non-zero status; for `tpm2` on a host without a TPM its own message is on stderr), no randomness |
| 2 | Invalid command line, including a `--with-key` outside the list |
| 3 | An I/O failure: an installation file that cannot be read for a reason other than a refusal of access, a tool that ran past 60 seconds, an empty or oversize answer, a credential that does not open to the generated key, or a write that failed. The message says whether the credential is in place: it is not, except when it says "in place but was not synced" (check it and restart the unit) |
| 5 | Something is already at the credential's name |

## `ngr-agent register`

```sh
ngr-agent register --mode <device|user> [--server <origin>] --server-key <hex> \
    [--code-file <file>] [--replace] [--service --output <file>] < code.txt
```

Registers the agent key with the server (design 6.4, 6.7; ADR-463, ADR-470) and stores the result
as the registration record. `registration.rs` holds the flow, the record and the answer's checks;
`server_http.rs` the HTTP/1 client. The operator gets the code, and the server key ID for
`--server-key`, from `ngr-server registration-code`, after giving it the fingerprint that
`ngr-agent identity` prints.

- **The order** (ADR-470 item 1), where the first step that fails decides:
  1. the command line, and a terminal on standard input (exit 2);
  2. the installation file ("Installation file" above): the mode must be `--mode`'s, and the
     server is the file's, which `--server`, when given, must equal (exit 1 otherwise); under
     `--service`, then the `--output` file ("Windows service" below);
  3. the agent key (`agent::identity::agent_key`), where a key this run had to create stops the
     command with exit 1 and its fingerprint, since no code can be issued for it yet;
  4. the code;
  5. the lock `registration/registration.lock`, tried once, which a running control channel
     session also holds ("Control channel session" below), so `register` and `register --replace`
     both exit 3 while the agent is connected (ADR-471);
  6. the existing record;
  7. the temporary file;
  8. one `POST /api/v1/agents/register`;
  9. the answer's checks;
  10. the write.

  Everything that can fail without the server comes before the request, so a code is spent only
  when the agent can store what it gets back.
- **The server** is the installation file's `server_url`. `--server` is optional; when given it
  must canonicalise (`Audience::canonicalise`) to exactly `http://127.0.0.1:<port>`, or
  `http://127.0.0.1` for port 80 (`localhost`, another address, a host name, a path and `https`
  are refused with exit 2), and it must be the same origin as the installed one, in any spelling
  the origin parser unifies, else exit 1 before the key, a lock or a connection. A redirect is
  never followed. `--server-key` is 64
  hexadecimal digits in either case.
- **The code** comes from standard input or the file given with `--code-file`, never an argument:
  - at most 256 bytes;
  - parsed with `RegistrationCode::parse`;
  - a terminal on standard input is exit 2, with a hint to pipe or redirect it.
  - the `--code-file` path is taken as given, as `ngr-server` takes `--config`: a path need not
    be UTF-8, while every other value must be.

  The code, argument values and anything the server sent other than the status and
  `Retry-After` are never printed or logged.
- **The request** is one HTTP/1 request over a TCP stream to `127.0.0.1:<port>`: no pool, no name
  resolution, no retry and no Origin. It has these limits:
  - 5 seconds to connect, and 30 seconds in all from the start of the connect;
  - a head of at most 16 KiB and 64 fields;
  - a body of at most 4096 bytes.

  Its body is a JSON object with `code`, `publicKey`, `mode`, `proof` and `approvalPort`. The last
  is the installation file's `local_port`, which the proof does not cover (ADR-578).
- **A 201** is read strictly (`AgentRegistration`, no other field) and checked in order:
  1. the instruction key is a canonical P-256 SPKI PEM;
  2. its fingerprint is `--server-key`;
  3. the key ID matches it;
  4. the agent ID is a canonical lowercase UUID, the owner and the preset are valid;
  5. the signature verifies over the code's hash, the agent key's fingerprint, the agent ID, the
     owner, the preset and remote use.

  Nothing is stored when any check fails.
- **The record** is `<state>/registration/registration.v1.json`, one snake_case JSON object:
  - `agent_id`, `owner_id`, `preset`, `allow_remote`;
  - `server_origin`, `instruction_key_pem`, `instruction_key_id`;
  - `agent_key_fingerprint`;
  - `approval_port`, the port sent in `approvalPort`. A record written before the agent sent one
    has no such field, and stands for 8099 (ADR-578).

  It is written to a temporary file created before the request, synced, renamed over the final
  name, and the directory synced; on Unix mode 0600, on Windows the profile's inherited
  permissions. `agent::registration`'s reader refuses an unknown field. A record that exists is
  exit 5 unless `--replace` is given, and even then it is replaced only by that final rename, once
  the answer has passed every check.
- **Standard output** on success is one JSON line: `agent_id`, `owner_id`, `preset`,
  `allow_remote`, `server_origin`, `instruction_key_id`, `agent_key_fingerprint` and `replaced`.
  Under `--service` the line goes to the `--output` file instead; `--service` needs
  `--code-file`, since a service has no standard input ("Windows service" below).
- **A release build** has no installation file at its fixed location on a test machine and no
  key store yet, so the command exits 1 there without a connection and without creating any
  registration or identity state (the operational log's directory is created at start, as for
  every command).

| Exit status | Meaning |
|---|---|
| 0 | Registered and stored (under `--service`, also when the `--output` file cannot then be written: no file, and the reason in the operational log) |
| 1 | Cannot register as asked: under `--service`, the `--output` file cannot be created; the installation file is absent, refused, not readable by the agent's account, not valid or for the other mode, or `--server` is not the installed server; no key store, a code that is not one, a key just created, a refusal (403, 429 and any other 4xx, a redirect, an unexpected status; a 421 adds that `--server` is not the server's own origin), or a 201 that is not a registration answer |
| 2 | Invalid command line, including a terminal on standard input, `--service` without `--code-file`, `--output` without `--service`, and a relative path under `--service` |
| 3 | Unavailable or the outcome is unknown, with the local record unchanged. The text says which: nothing was sent (the installation file cannot be read for a reason other than a refusal of access, no connection, the lock held by another registration or a running control channel session, the state directory unusable); the outcome is unknown (408, 5xx, no complete answer), in which case issue a new code if the same one is refused; or registered at the server but not stored, in which case a new code is needed |
| 4 | The agent key is present and cannot be used |
| 5 | A record exists and `--replace` was not given |
| 6 | The answer is not authentic: the returned instruction key is not `--server-key`'s, or the signature does not verify |

An honest server refuses a wrong `--server-key` with its uniform 403 (exit 1), since the
registration proof covers the server key ID; exit 6 means another program answered on the port.

## `ngr-agent connect`

```sh
ngr-agent connect --mode <device|user> [--service]
```

Keeps the agent's control channel session ("Control channel session" below) with the server its
registration record names, which must be the installation file's, and runs the uploader ("Data
channel client" below) over the agent's upload ledger beside it, until a stop signal (design 5.3, 6.4; ADR-466, ADR-471). `connect.rs`
holds the flow. It takes no option but `--mode` and `--service` ("Windows service" below), prints nothing on standard output, and prints and
logs nothing the server sent and no token; its messages are fixed wording, plus the reason of a
key store or state directory error (as `identity` and `register` print it) and the kind of a
record read error, and the connection's entries follow "Entries with a rule of their own" in `operational-log.md`. An origin is not
printed, as `register` prints no argument value.

- **The order**, where the first step that fails decides:
  1. the command line;
  2. the installation file ("Installation file" above): the mode must be `--mode`'s;
  3. `agent::control::open(mode, installed origin)`: the connection lock, then the registration
     lock, then the registration record. No record ends the command with "not registered" before
     the key store is touched; a record that reads but is not valid (or whose origin is not
     `http://127.0.0.1[:port]`, so `https` too) says to register again; a record whose origin is
     not the installation file's, byte for byte (the installation moved to another server), is
     exit 1 with the advice to register again, with both locks released and before the outbox,
     the mark, the ledger or the key store are touched; a record that cannot be read for an I/O
     reason
     (permission, a device error) is exit 3 with the error kind, since registering again would not
     help. Then, when the installation file's `local_port` is not the registered one (the record's
     `approval_port`, or 8099 without one), one warning says that the change is not in
     effect until `register --replace`, and the command goes on: the registered port stays the
     listener's and the one the server gives the browser (ADR-578). The session's intake then listens
     there while a job waits for on-site approval ("The on-site approval listener", ADR-579);
  4. the outbox of the record's agent ID (`Outbox::open`, below), created when missing. A file that
     does not read back is corrupt and ends the command with exit 1 and the advice to register
     again (`register --replace` gives a new agent ID and a new outbox); an outbox open in another
     process, or a directory that cannot be used, is exit 3;
  5. the issue-time mark of the record's agent ID (`IssueMark::open`, "Start deadline" below),
     read when present and never created or repaired by the open. A file that does not read back
     (not a regular file, over 1 KiB, not the expected object, another agent ID or version) ends
     the command with exit 1 and the advice to register again, before the key store is touched;
     a file that cannot be read, a mark open in another process or a directory that cannot be
     used is exit 3;
  6. the outcome record of the record's agent ID (`OutcomeRecord::open`, "The job intake" below),
     before the ledger: read when present and never created by the open, a torn last frame cut
     off. A file that does not read back ends the command with exit 1 and the advice to register
     again, before the key store is touched; a file that cannot be read, a record open in another
     process or a directory that cannot be used is exit 3;
  7. the received-jobs ledger of the record's agent ID (`ReceivedJobs::open_held`, "Received-jobs
     ledger" below), read when present and never created by the open, with the held jobs: the
     jobs the outcome record shows no end for. A torn last frame is cut off
     and warned about; a file that does not read back otherwise (wrong magic or version, another
     agent ID, a bad checksum, damage followed by a whole record, numbers that are not
     consecutive, a record that does not decode, a job ID that is not a canonical UUID, an
     envelope that is empty or too long, or not a regular file) ends the command with exit 1 and
     the advice to register again, before the key store is touched; a file that cannot be read,
     a ledger open in another process or a directory that cannot be used is exit 3;
  8. the resume-attempts file of the record's agent ID (`ResumeAttempts::open`, "Resuming held
     jobs" below), read when present and never created by the open, with the same exits as the
     ledger;
  9. the on-site decisions file of the record's agent ID (`OnSiteDecisions::open`, "The job
     intake" below), with the same open and exits;
  10. the upload ledger of the record's agent ID (`UploadLedger::open`, "Upload ledger" below),
     created when missing, a torn last frame cut off. A file that does not read back ends the
     command with exit 1 and the advice to register again, before the key store is touched; a
     ledger open in another process (a `debug enqueue` that has not ended, or a second agent), a
     file that cannot be read or a directory that cannot be used is exit 3. A ledger found corrupt
     later, by a reopen, ends only the uploader ("The uploader" below);
  10. the object cache (`ObjectStore::open`, "Fetching a job's objects" below), created when
     missing. A cache open in another process (a `debug fetch` that has not ended, or a second
     agent), or a directory that cannot be used, is exit 3;
  11. the offline kit store (`KitStore::open`, "Offline kit store" below), over the record's
     instruction key and the issue-time mark. A store open in another process, or a directory that
     cannot be used, is exit 3; an agent ID that cannot name the file, or another agent's mark, is
     exit 1 with the advice to register again; the kit file is not read here;
  12. the VCI lookup (`RegisteredVcis`, "Job guards" below): the lock directory, resolved by
     `vci_shell::resolve_lock_dir` (ADR-532), and the `workers` directory next to the executable.
     An installation file's `lock_dir` that is not an existing directory, or that fails the owner
     check (ADR-535), is exit 1, with a fixed message; one that cannot be examined, a default directory that cannot
     be made, or, with `lock_owners` listed, a lock-file owner set that cannot be built (the process's account unreadable, ADR-540), is exit 3. It comes after the steps above, so their statuses stand, and before the
     key store, any lock a job takes, any worker and any connection;
  13. the agent key through `agent::identity::agent_key` (create once). A key this run had to
     create cannot be the registered one, so it is "register again" (the key stays, and a code can
     be issued for its fingerprint); a key whose fingerprint differs from the record's
     (`KeyMismatch`, from `Opened::check`, which runs before the uploader or the session is spawned) is the same;
  14. `uploader::start`, then the job intake (`intake::start`, over the `Fetcher` of the record and
     the key), then `Opened::start` (with the intake and a `LogUploader` built from the same received-jobs ledger and `SharedLedger` as the uploader's, "Log requests" below), then the wait for a stop signal.
- **The key's retry** covers two classes, each logged as one `warn` per try with a fixed class
  name (`key store` or `creation lock`) and the next delay: a key store that is unavailable, and
  the creation lock held by another process past its 10-second wait. The delays are the session's
  (1 second, doubling to 60, tokio's clock); the retry lasts until the key comes or a stop signal
  arrives, which ends the command with exit 0 and both locks released. Any other error ends the
  command at once with its reason, as `identity` and `register` report it: a refused identity
  directory (for example one that others can write) or a creation lock that cannot be opened is
  exit 3, an unusable key is exit 4, no store is exit 1.
- **The uploader** is the second task of `connect` (design 5.2, ADR-493 item 10, ADR-495): it
  has its own token exchange and its own connections, exchanges only while the ledger holds work,
  and neither channel waits on the other. It sees the entries the ledger held when `connect`
  opened it and the ones enqueued in this process; the ledger has one writer, so another process
  (`debug enqueue`) cannot add to a running `connect`'s ledger and there is no cross-process wake.
  An uploader that ends on its own (`Ended::LedgerUnusable`: a poisoned ledger that, opened again,
  did not read back; a panic ends it with no reason) is logged once at `error`, and the control session goes on (ADR-499):
  neither channel ends the other, nothing is uploaded until the agent restarts, and `connect`'s
  exit status stays the session's. A stop stops both: the uploader drops the request in flight
  and awaits a ledger write that is running, and `connect` waits for it at most `STOP_BOUND`
  (30 seconds: the intake's `RUN_STOP_BOUND` and 10 for the end's record syncs) before it exits, with a warning when it did not end; a session that
  ends on its own error is followed by the same stop and wait for the uploader, so that the
  process's short shutdown does not cut a ledger rewrite. An uploader that had already ended is
  not waited for or logged again. `Opened::check` (the key is the record's; the origin, audience
  and instruction key parse) runs before either task is spawned.
- **A stop** is SIGINT or SIGTERM on Unix, and Ctrl-C, Ctrl-Break, the console closing or the
  end of the user's session on Windows. The
  command then calls `Handle::stop` on the session, the intake and the uploader; the session sends
  Close 1001 on a live connection and its task, which releases both locks, is awaited, then the
  intake and the uploader, each for `STOP_BOUND`, and the command exits 0. The intake leaves a job
  it was serving open ("The job intake" below). Under `--service` the stop is a service stop or
  the pre-shutdown notification instead, and no signal handler is installed ("Windows service"
  below). The end of the session (a logoff or a shutdown) reaches the command through a hidden
  top-level window that `stop_signal` makes on a thread of its own (`session_end.rs`, design 6.5,
  ADR-548), since Windows sends no console event for it to a process that has loaded
  `user32.dll`: the window answers `WM_QUERYENDSESSION` with consent and starts nothing, and
  `WM_ENDSESSION` with wParam TRUE starts the stop and is held until the stop future is dropped,
  which the command does when the stop is done, or for at most 4 seconds; one with wParam FALSE
  changes nothing. A close the Restart Manager asks for (`ENDSESSION_CLOSEAPP`) is a
  `WM_ENDSESSION` with wParam TRUE too, and stops the command the same way. The handlers and the window are made before the record is read, so a signal
  during start is a stop too; if they cannot be made the command exits 1. A stop during a key load does not
  wait for the load: the runtime is shut down with a short timeout (2 seconds), so the process
  ends promptly, though a load already running on a blocking thread may still finish in the
  background (or be cut off by the exit) before the process ends. A session task that ends
  without a stop (a panic) is exit 1 with "the control channel session ended unexpectedly"; both
  locks are free by then. A job intake that ends without a stop (a panic, which a restart can repair) is
  exit 3 with "the job intake ended unexpectedly", after the session is stopped, and is not waited
  for again.
- **The locks** make a second `connect` exit 3 ("a control channel session is already running")
  and `register` exit 3 while a session lives.
- **A release build** on a machine without an installation file at the fixed location exits 1
  at the second step, and a release build on a platform with no key store exits 1 without connecting
  at the latest after the record check (an unregistered agent says "not registered").

| Exit status | Meaning |
|---|---|
| 0 | Stopped by a signal |
| 1 | The installation file is absent, refused, not readable by the agent's account, not valid or for the other mode; not registered; register again (a record for another server than the installation file's, a key just created, a key that is not the record's, a record that reads but is not valid, an outbox file, an issue-time mark file, a received-jobs ledger, a resume-attempts file, an on-site decisions file, an upload ledger or an outcome record that is corrupt at start, or an outbox or received-jobs ledger that is corrupt when a poisoned one is opened again); the installation file's `lock_dir` is not an existing directory, or is not owned by the system or lies under a directory a regular user can change; no key store (a release build, a build or mode without one, wrong debug variables); the stop handlers or the Windows session-end window cannot be made; the session ended without a stop |
| 2 | Invalid command line |
| 3 | The installation file cannot be read for a reason other than a refusal of access, the key store is unavailable (Linux device mode: a credential that is a symlink, a FIFO or unreadable, or a missing credential directory; the unit then restarts every 10 seconds), another session or a registration is running, a lock cannot be taken, the state directory or the identity directory is unusable, the creation lock cannot be opened, the registration record cannot be read for an I/O reason, the outbox is open elsewhere or cannot be opened, the issue-time mark is open elsewhere or cannot be read, the received-jobs ledger is open elsewhere or cannot be read, the upload ledger is open elsewhere or cannot be opened, the outcome record, the resume-attempts file or the on-site decisions file is open elsewhere or cannot be read, the object cache is open elsewhere or cannot be opened, the installation file's `lock_dir` cannot be examined, or the default lock directory cannot be made |
| 4 | The agent key is present and cannot be used (it is not replaced) |

Under `--service` the status reaches the service control manager instead ("Windows service"
below), and `--service` adds two: exit 2 for `--service` with `--mode user` or on a platform other
than Windows, and exit 1 for `--service` in a process the service manager did not start.

### Windows service

`ngr-agent connect --mode device --service` is the command line of the device-mode Windows
service (design 6.5, ADR-543); `service.rs` holds the service's side. `identity --service` and
`register --service` are the installer's one-shot runs of the same service ("One-shot runs"
below). When the first argument is one of these three commands and a later one is `--service`,
`main` hands the process to the service dispatcher before it parses the command line, opens the
log or reads the installation file, so the service is reported running before anything that can
fail runs. The parser takes `--service` out wherever it stands, by the same rule, so the two
never disagree. `connect` then:

1. registers its control handler and reports Running, accepting Stop and Preshutdown only (no
   start-pending report: the key's retry at start must stay stoppable);
2. runs the command as the console runs it, with the service's stop in place of the signal
   handlers. A Stop or Preshutdown while it runs reports StopPending (checkpoint 1, wait hint
   120 seconds, above the stop's bound of 77: 15 for the Close, `STOP_BOUND` for the intake and
   for the uploader, 2 for the runtime) before the handler returns, then stops the command as a
   signal does. Only the first such control acts; later ones, and a stop that arrives before the
   command looks for it, are seen as the one stop;
3. writes a non-zero exit status to the Application event log, under the service's name as the
   source and with the status as the event ID: an error for 1, 2 and 4, a warning for 3, with
   fixed wording only. The reason goes to the operational log at `error`, except for a usage
   error (exit 2), which is found before the log starts and is only on standard error;
4. reports Stopped, last: with service-specific exit code 3 when the command ended with exit 3
   and no stop was asked for, which the service's recovery actions restart (they need the
   non-crash flag), and as a clean stop (exit code 0) for every other end, so that exits 1, 2 and
   4 restart nothing, as on Linux.

A process the service manager did not start exits 2 for an invalid command line and 1 otherwise,
with a message that the command is for the service manager; it never falls back to the console
behaviour. A panic is not caught: the process ends, which the manager treats as a crash. The
service's installation ("Installation (Windows)" below) sets its binary path with `--service`,
recovery actions with the non-crash flag, and a pre-shutdown timeout above the 120-second hint. `crates/agent/tests/windows_service_connect.rs`,
gated like `windows_service_account.rs`, creates such a service on the Windows runner and checks
the clean stop with event 2 for an invalid command line and with event 1 for an unregistered
agent, the service-specific code 3 for a held connection lock, and a running session's clean stop
within 30 seconds with its connection lock released.

#### One-shot runs

`identity` and `register` must run as the service's virtual account `NT SERVICE\<name>` to make
and use its DPAPI key ("Agent key" above), and a shell cannot become that account: the account
is derived from the service's name, so a second service would have another account and another
key (design 6.7, ADR-544). The installer therefore points the `ngr-agent` service's own command
line at `identity --mode device --service --output <file>`, then at `register --mode device
--server-key <hex> --code-file <file> --service --output <file>`, starts it once for each and
waits for it to stop, and then restores `connect --mode device --service`. Such a run:

1. reports Running accepting no control: it ends by itself within its own bounds (the key store's,
   and the registration's 30 seconds), and a registration stopped half-way could be stored at the
   server and not here. A Stop or Preshutdown is answered as not implemented;
2. reads the installation file as the console does, and then creates the `--output` file
   (`service::output`) before the key, a lock or a connection: only when nothing is at the path,
   a link included and not followed (exit 1 otherwise), so a file left by an earlier run is never
   taken for this run's result;
3. writes the line it prints in a console to that file and syncs it when it succeeds, and removes
   the file when it fails (a removal that fails is logged). Only a run that ends with 0 vouches
   for the file: a run that is killed, or that panics (the manager then sees a crash, a Win32
   exit code), can leave it empty, and the installer deletes whatever is at the path before it
   runs the command again. A `register` whose registration is stored but whose file cannot be
   written still ends with 0, with no file and the reason in the operational log (as a closed
   standard output does not undo a registration), and an `identity` whose file cannot be written
   ends with 1 with the key in place, which a second run reads;
4. writes a non-zero exit status to the event log and its reason to the operational log, as
   `connect` does, with the command's name in the event text; a usage error (exit 2) is found
   before the log starts, so only its event shows it;
5. reports Stopped with every non-zero exit status as that service-specific exit code, and 0 as a
   clean stop, so the installer reads the status back from the service. The installer keeps the
   recovery actions off while it runs one: they restart the service on a non-zero code, which
   would run the one-shot command again.

`register --service` needs `--code-file`, `--output` comes only with `--service`, and under
`--service` both paths must be absolute, since a service starts in the system directory (exit 2
otherwise). A process the service manager did not start exits as `connect --service` does.
`crates/agent/tests/windows_service_register.rs`, gated like `windows_service_account.rs`, runs
the installer's flow on the Windows runner: `identity --service` with its key in the service
account's DPAPI store, `register --service` without its code file (service-specific code 1,
event 1, no file), and `register --service` against a stub server, whose file names the key
`identity` wrote.

#### Installation (Windows)

`packaging/windows/ngr-agent.ps1` installs the agent on Windows (design 6.7, ADR-545). It runs
elevated, in Windows PowerShell 5.1 or PowerShell 7, and reads the installation file's `mode`
and `startup` with the narrow reader it uses for `lock_dir` (below), with `startup`'s default for
the mode and `explicit` with `device` refused. For a device-mode file it has three steps; a
user-mode file is installed as "User mode" below describes:

```powershell
# 1. Copy the agent, its worker builds and agent.toml, create the service and make its key;
#    prints the identity line.
.\ngr-agent.ps1 -Install -AgentBinary .\ngr-agent.exe -Workers .\workers -InstallationFile .\agent.toml
# 2. Issue the registration code for the printed fingerprint on the server, write it to a file,
#    then register; prints the registration line, turns automatic start on and starts it.
.\ngr-agent.ps1 -Register -ServerKey <hex> -CodeFile .\code.txt
# 3. Later, to remove it (-Purge also removes agent.toml, the lock directory and the key,
#    registration and log).
.\ngr-agent.ps1 -Uninstall [-Purge]
```

`-Install` copies the agent to `%ProgramFiles%\nekoguruma\ngr-agent.exe` and the installation
file to `%ProgramData%\nekoguruma\agent.toml` ("Installation file" above). It gives both
directories an ACL of their own, with nothing inherited and nothing kept from an earlier one
(a regular user may create `%ProgramData%\nekoguruma` first; a link there is refused): SYSTEM
and the Administrators group may change them and own them, the Users group may read them. No
regular user can then add to either, which the binary needs and the installation file's
directory does not need to forbid. It then creates the service `ngr-agent`: `connect --mode
device --service` as `NT SERVICE\ngr-agent`, started on demand until it is registered, with a
pre-shutdown timeout of 180 seconds (above the 120-second hint) and no recovery action, and runs
`identity` once ("One-shot runs" above). It refuses when the service exists; after a failed
`-Install`, `-Uninstall` removes what it made.

The agent finds its worker builds in a `workers` directory beside it (`--workers` under
"`ngr-agent run`"), so `-Install` also copies them, from the directory `-Workers` names, to
`%ProgramFiles%\nekoguruma\workers\<ABI>\` (design 7.3, ADR-552). `-Workers` is required and
takes the layout `--workers` reads: `win-x64` and `win-x86`, the two ABIs an x86_64 Windows
host bundles, each with `j2534-0404-service.exe` and `iso22900-service.exe`. A missing ABI or
service is refused before anything is installed, naming each missing file, since an agent
without them reports the VCIs of that ABI unusable. The workers' directories inherit the
program directory's ACL, so they are as safe from regular users as the agent's binary, and
`-Uninstall` removes them with it. Each copy, the agent's included, is made a plain file, since
one copied from read-only media would stay read-only and `-Uninstall` could not delete it.
A running worker keeps its file in use too, so `-Uninstall` refuses, removing nothing, while a
process runs from the installed `workers` directory that the service's own process did not start
(a user's agent's worker, or one that outlived its agent, as a worker stuck in a vendor library
does), and names it (ADR-553). A worker counts as the service's only when its parent is the
service's process and it started after that process did. The service's own workers end with the
service, each within its stop bound (design 7.4); after stopping and deleting the service it
waits up to 10 seconds for them, and when one still runs it stops before deleting any file,
naming it: the service and the login entry are gone, every file stays, and `-Uninstall` (with
`-Purge` if it was given) is run again once the worker has ended.

`-Register` checks the server key and the code file first, then runs `register` once with the
code copied into a run directory only the service's account and the administrators may use,
prints the registration line, and turns the recovery actions and the automatic start on and
starts `connect`. A `register` that succeeds but cannot write its line (a stored registration)
gives a warning and no line, and the script goes on. The actions restart the service 10 seconds after a failure, every time,
with the non-crash flag set, so exit 3 restarts it and exits 1, 2 and 4 do not, as on Linux. It
refuses while the service runs; `-Replace` stops `connect` first and registers with
`--replace`. Each one-shot run is made with the recovery actions off and the service on demand
start, so neither a restart nor a reboot runs the one-shot command again, and `connect` is
restored after it, also when it fails; a failure ends the script with an error naming the exit status and
where its reason is (the Application event log under the source `ngr-agent`, and the agent's log). After a
failed `-Register` the service stays stopped, on demand start and with no recovery action, until
a `-Register` succeeds.

`-Uninstall` first refuses, removing nothing, while a process other than the service's runs
from the installed binary (a user-mode agent in a user's session, below), naming each process
and its session; an `ngr-agent.exe` whose path it cannot read counts as one. It refuses in the
same way while a worker the service did not start runs from the installed `workers` directory
(above). It then removes the user-mode login entry if there is one, stops and deletes the
service, waits for its process to end and then for its workers (above), and removes
`%ProgramFiles%\nekoguruma`; removing a directory never follows a link in it. It keeps
`agent.toml` and the account's state in `%SystemRoot%\ServiceProfiles\ngr-agent\AppData\Local\nekoguruma`
(the key, the registration record and the log): the account belongs to the service's name, so an
installation under the same name reads the same key and registration again and needs no new
code. `-Purge` also removes `agent.toml`, the lock directory below while it holds lock files
only (otherwise it warns and keeps it), that state, and `%ProgramData%\nekoguruma` once it is
empty; the directories above the lock directory stay.

**The lock directory (ADR-547, ADR-550).** When the installation file names a `lock_dir`, `-Install`
creates it, since the agent never does ("Job guards" below, ADR-532). It reads the key from the
file before it changes anything, in the forms a path is written in: a one-line literal string
(`lock_dir = 'C:\ProgramData\nekoguruma-locks'`) or a one-line basic string whose only escapes
are `\\` and `\"`, at the top level of the file. Any other form of the key is refused, and so is
a path that is not on a local drive (`C:\...`), has a `..` component, overlaps
`%ProgramFiles%\nekoguruma`, the run directory or the service account's state, or contains
`%ProgramData%\nekoguruma`. Also before any change, a missing path needs an existing directory
above it, and an existing one must be a directory, not a link, owned by SYSTEM or the
Administrators group, holding nothing but lock files (`vci-*.lock`, `vehicle-*.lock`,
`reprogramming.lock`) owned by SYSTEM, the Administrators group, an account in `lock_owners` or,
in device mode, `NT SERVICE\ngr-agent`, and
neither the directory nor a file in it may give another account a right to change or replace
it: an earlier installation's are kept, and a directory or file a regular user made or may
change (which that user could still change through a handle opened before) or anything else (a mistyped path, whose ACL must not be replaced) is
refused. Each missing directory above it is made with the ACL of `%ProgramData%\nekoguruma`
above; an existing one is left as it is, and the agent refuses the lock directory when a regular
user can change a directory above it. A missing lock directory is created only if it is still
missing when the service exists; an existing one is checked again once its new ACL is set, and
its lock files then take that ACL. The lock directory is owned by the Administrators group and
has no inherited entry: SYSTEM and the Administrators group may change it, and
`NT SERVICE\ngr-agent` may list it, add files to it and read the files in it, but not write or
delete another's file or add a subdirectory, the counterpart of the Linux `1770` mode with the
sticky bit, which also lets an account delete its own file (the OWNER RIGHTS entry for the files
does not stop their owner, ADR-550). A file
the account adds is its own, which the job guards trust (ADR-540). The device-mode service is the
one account, so the script writes no `lock_owners`. The script reads `lock_owners` in either mode,
only as a one-line array (`lock_owners = ['S-1-5-21-...-1001', 'S-1-5-21-...-1002']`) of the
strings it reads `lock_dir` as, and refuses any other form and any value that is not a SID in
the form the agent accepts (S-1-, then 1 to 16 decimal parts below 2^32 without leading zeros);
it resolves nothing, so an account that does not exist yet may be listed. `-Uninstall -Purge`
keeps `agent.toml` when its `lock_dir`, its `lock_owners` or its mode can no longer be read, so
the directory is not lost.

**User mode** (design 6.5, ADR-549, ADR-550). For a file whose `mode` is `user`, `-Install`
copies the binary, the worker builds and the file as above, creates no service and makes no key, and prints how each user
registers once from their own session (`ngr-agent register --mode user --server-key <hex>
--code-file <file>`, as on Linux; each user's key is their own DPAPI key). With `startup =
"auto"` it writes the login entry, the string value `ngr-agent` under
`HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Run`, holding the installed binary's
`connect --mode user`: Windows starts it in every user's session at login, in a console window
that is the user's sign that the agent runs and whose closing stops it, and the end of the
session stops it too ("A stop" under "`ngr-agent connect`"). With `explicit` it writes none and
the user starts the agent. A device has one mode at a time: `-Install` of either mode refuses
while the service, the login entry or the installed binary exists, and switching modes takes an
`-Uninstall` first. `-ServiceEnvironment` is refused for a user-mode file. A `lock_dir` is the
directory the users' agents share: it is made and checked as above, with the Users group
(`BUILTIN\Users`) in place of the service's account, so every user may add a lock file and read
the others' but delete none made with the directory's inherited ACL, the counterpart of the Linux `1777` directory. An agent trusts
another user's lock file only when `lock_owners` lists that user's SID, so a device with several
users lists every one of them; a device with one user may leave the key out. A user added later
is added to `lock_owners` in the installed `agent.toml`; the ACL already covers them, and the
script need not run again.
`-Register` refuses a user-mode installation, naming the user's own `register`. `-Uninstall`
removes the login entry and the binary while no user's agent or worker runs (above); `-Purge` removes the
installation file, and each user's state and key under their own `%LOCALAPPDATA%\nekoguruma`
stay.

`-ServiceEnvironment NAME=value` sets the service's environment; it is for testing a debug
agent, which selects the DPAPI store only through `NGR_AGENT_KEY_STORE`. `crates/agent/tests/packaging.rs`
checks the script's command lines, pre-shutdown timeout and restart delay against the agent and
the Linux unit, the login entry's command line against the Linux user unit's, and on Windows
runs the agent with the service's command lines and runs the script's reader of `mode`,
`startup` and `lock_dir` on files the agent reads the same way.
`crates/agent/tests/windows_installer.rs`, gated like `windows_service_account.rs`, runs the
script on the Windows runner with the debug agent: install with a `lock_dir` and the worker
builds, which the agent's layout then finds for every ABI it runs (the agent's own
check passes the directory, and the service's account, running a batch file in place of
`connect`, reads the administrators' lock file, adds and lists its own, and can neither delete
the other nor add a subdirectory), a second install refused, a register that fails, a register
against a stub server, an uninstall refused, with the service kept, while a process the service
did not start runs from an installed worker build, uninstall, install again with the same key and the lock files kept,
purge, an install refused for a `lock_dir` that holds another file, and installs of either mode
refused, with nothing made, for a `-Workers` that lacks one build; then, for user mode, an install with the login entry, second installs of either mode and
`-Register` refused, an uninstall refused while a process runs from the installed binary or from
an installed worker build, an uninstall that removes the login entry, an install with `startup = "explicit"` that writes none, installs refused for a
`lock_owners` the script does not read, and a user-mode `lock_dir` shared by two services'
virtual accounts standing in for two users (the second reads the first's lock file but can
neither write nor delete it, adds its own, and adds no subdirectory), an
install refused while the directory holds a lock file of an account `lock_owners` leaves out,
and a purge that removes the directory. It uses the fixed places above, so it refuses to start
where an installation exists.

## Control channel session

`agent::control` keeps the agent's connection to the server (design 5.3, 14.1; ADR-466, ADR-471).
It is one task behind two steps, and it never touches the key store: the caller (`ngr-agent
connect`, above) loads the agent key and passes it in.

- **`open(mode)`** takes the connection lock `<state>/control/connection.lock`, then the
  registration lock `<state>/registration/registration.lock`, each tried once, and reads the
  registration record once with `agent::registration`'s strict reader. A held connection lock is
  `AlreadyRunning` (also for a second `open` in the same process) and the registration lock is not
  tried; a held registration lock is `RegistrationRunning`; a lock that cannot be taken is `Lock`;
  no record is `NotRegistered`; a record that does not read, or whose `server_origin` is not
  `http://127.0.0.1` or `http://127.0.0.1:<port>`, is `Record`. Nothing of the record's path or
  content is logged. A record edited while the session runs is not read again.
- **`Opened::start(key, Collaborators)`** (`Collaborators` holds `intake`, `outbox`, `marks`, `clock`, `ledger`, `outcomes`, `log_uploads` and `capabilities`) refuses a key whose fingerprint is not the record's
  (`KeyMismatch`), else spawns the task and returns a `Handle`: `stop()`, `stopped()` (resolves
  once both locks are released) and `status()`, a watch of the phase, the heartbeat interval, the
  next delay and `commands_acknowledged` and `commands_rejected`, the job commands answered
  `commandAck` and `commandRejected` over all connections (a command is counted once its answer
  is written; a job refused for its operator was answered `commandAck` and counts under
  `commands_acknowledged`, and so is a job past its start deadline). `intake` is the `Intake` trait object that takes every new verified instruction whose operator
  the gate allows (ADR-483, ADR-489); `take` returns a future with a result, is called at most once per job ID and generation, returns promptly and tolerates being dropped. `received(job_id, generation)` has a default that does nothing: the channel calls it once the job's `received` event is appended to the outbox (not when the append failed or the stop came first), so that an intake that reports the job's later states does so after it. `connect` passes the job intake ("The job intake" below); the library's default, `LogIntake`, is connected to no job runner: it logs the job ID at `debug` and drops the
  instruction. `outbox` is the `SharedOutbox` around the open `Outbox` of the record's agent ID
  (below); the caller opens it, and the connections send its events. `marks` is the open
  `IssueMark` of the same agent ID and `clock` the device `Clock` (`agent::deadline`, "Start
  deadline" below); `connect` passes the system clock, and a test a clock it sets. `ledger` is the open `ReceivedJobs` of the same agent ID ("Received-jobs ledger" below).
- **Both locks are held from `open` until the task ends**, waits included, and released by drop
  on every path: a stop, a dropped handle, a panic, a runtime shutdown or an `Opened` dropped
  unstarted. The lock files are never deleted. While a session runs, `ngr-agent register` exits 3.
- **One attempt** is the exchange (`POST /api/v1/agent/challenge`, then
  `POST /api/v1/agent/session` with the proof), the upgrade (`GET /api/v1/agent/control` with the
  bearer token and the `ngr-control.v1` subprotocol, no Origin and no extension; the token serves
  this one request), the server's `hello`, and the connected state. Every HTTP call opens its own
  TCP stream to `127.0.0.1:<port>` with the limits of `register` (5 seconds to connect, 30 in all);
  messages and frames are limited to 131072 bytes. A first 401 on the session route takes a new
  challenge at once; a second ends the attempt.
- **The server's answer proof** (design 6.4, 14.4; ADR-504). The agent takes two answers as results
  only with `Ngr-Server-Proof`, one value that verifies under the registration record's
  instruction key for this agent, the record's origin and the request it made: the session
  route's 200 and the upgrade's 101. The upgrade request carries `Ngr-Nonce`, a fresh 32-byte
  nonce from the agent's random source in padded base64, with the bearer token and the
  subprotocol unchanged; the session route sends no such header, since the nonce of its body is
  the proof's. The 200's proof is checked against the exact body bytes sent and received before
  the body is parsed; the 101's against the empty body and the 101's status. A challenge answer
  and every other status are classed by their status as before, with or without a proof, and
  none is checked. An answer without a valid proof (the header missing, twice, not the canonical
  text of 64 bytes, another key, nonce, request or status) is treated as no answer at all: the
  class `session-unproven` or `upgrade-unproven`, and the attempt waits the 60-second cap. So is a
  session 200 whose body is over 4096 bytes or is cut before its end, even if the server proved
  it. A nonce the agent could not draw for the upgrade is not unproven: it is the class
  `upgrade-random`, an ordinary failure at the short back-off, and nothing is sent. An unproven 200 is never parsed, so no token is taken and
  nothing follows it. An unproven 101 is dropped with its socket before the agent writes or
  reads a frame, so a `hello`, an `eventAck` or a command the peer writes behind it changes
  nothing: the outbox, the received-jobs ledger, the intake and the counters stay as they were,
  and the phase never reaches `hello`. No build option or setting waives the check. A server
  whose instruction key was replaced fails it on every attempt until the agent registers again.
- **Connected**, the agent sends `{"type":"heartbeat"}` at `hello` plus each multiple of the
  interval the `hello` gave, and ends the connection with Close 4003 when no frame has arrived
  for three intervals. Every frame received counts, pings and pongs included; a heartbeat it
  sends does not, and neither does an answer to a job command. The other server messages are
  read and dropped. A second `hello`, text that does not decode or a job command without a usable
  command ID is Close 1002, a binary frame 1003, a message over the limit
  1009; after a read error the agent sends its Close and waits 5 seconds without reading.
- **A job command** goes to the connection's gate (`control/gate.rs`), which wraps
  `agent::instruction` ("Job instruction gate" below) with the instruction key and the agent ID
  from the registration record the session holds. A verified instruction then meets the
  operator policy (ADR-483, the shared `agent::operator_policy` module, which the gate calls and any later check of a recorded instruction can call), derived once per session from the record's preset: on `personal`
  and `personalRemote` its operator ID must equal the record's owner ID byte for byte, on
  `shared` nothing is checked, and a preset that does not parse is owner-only. One that fails the
  match skips the `Intake` and has one terminal `jobState` event appended in place of `received`
  (`preconditionFailed`, failure code `operatorNotAllowed`, no detail; the same admission bound
  and failure handling as `received`), and is then answered `commandAck`: the acknowledgement
  settles the delivery, and the refused job is never recorded in the ledger. One that passes the operator
  check is judged against its start deadline ("Start deadline" below): an expired job skips the
  `Intake` as well and has one terminal `jobState` event, `expired` (no failure code, no detail),
  appended in place of `received`, with the same admission bound and failure handling, and is
  answered `commandAck` too. One that passes both is looked up in the received-jobs ledger ("Received-jobs ledger" below): a job ID held under the same or a later generation is a duplicate, answered `commandAck` with no event and no intake call. A new one is recorded in the ledger (a synced write on a blocking task raced with the stop), handed to the `Intake` and then has a `received` event appended to the outbox, on a blocking
  task raced with the stop, before the channel answers `{"type":"commandAck","commandId":...}`. A failed append
  (`Full`, `Poisoned`, a write error) withholds the acknowledgement: the
  command counts as neither acknowledged nor rejected, the server delivers the job again after
  its lease, and a `warn` per failure class (`outbox-full`, `outbox-poisoned`, `outbox-write`,
  `outbox-event`) is written until the next `hello`, `debug` after that. `Full` and an event the
  codec refuses (`outbox-event`) keep the connection; `Poisoned` and a write error
  (`outbox-poisoned`, `outbox-write`) close it with 1011, because the outbox takes no event
  until it is opened again, which the session does before its next connection (below). An
  `eventAck` whose rewrite poisons the outbox closes the connection with 1011 for the same reason. The append is tried once
  per command. The ledger and the intake have the job by then, so its redelivery is a duplicate and appends no second `received` event (ADR-489). A stop that comes during the append ends the
  connection as a stop with no acknowledgement written; the append, if it began, finishes. The
  event itself is sent by the connection's sender (next item), after the acknowledgement. A refusal is answered
  `{"type":"commandRejected","commandId":...,"reason":...}` on the same connection, never
  through an outbox, with the reason the gate gives (`malformed`, `unknownKey`, `badSignature`,
  `unsupportedVersion`, `notForThisAgent`). A `signedJob` that is missing, is not a string or is
  not base64 is `malformed` too, so the command is settled. The answer goes through the
  connection's one writer under the 10-second write bound of a heartbeat: a failed or stalled
  write drops the connection, and a stop during a stalled write drops it at once, with no
  answer. A command read after the stop was asked for, or behind the server's Close, is not
  answered.
- **The capabilities report** (design 9.5, ADR-521). Right after `hello`, before anything else,
  the connection writes `capabilities` with the latest report `capabilities` (an
  `agent::capabilities::Reporter`) holds, and then again whenever the reporter publishes a report
  that differs from the last one written on this connection. While the reporter has none yet
  (its first build has not finished), the first report goes when it arrives. The message is not
  numbered, not stored and not acknowledged, and every connection sends it anew. A report that
  does not encode is logged at `warn` and not sent.
- **The reconciliation** (design 5.3, ADR-520 items 2 and 3). After the report the connection
  reads the jobs the agent holds: the received-jobs ledger's job IDs whose highest generation the
  outcome record does not mark as reported (`ReceivedJobs::listed`, `OutcomeRecord::is_reported`),
  sorted. It then reads the outbox's highest number and its acknowledged one, in that order, and
  writes `reconcile {heldJobs}` once the server has acknowledged up to that highest number: at
  once when it already has, otherwise right after the `eventAck` that reaches it. An event
  appended after the read does not hold it back. It goes once per connection; a connection that
  ends first has sent none, and the next one reads the list again. An agent that holds more than
  1024 jobs sends none on that connection and logs a `warn`. Neither does one whose received-jobs ledger is poisoned: it sends no `reconcile` on that connection and logs a `warn`, until the ledger has been opened again (ADR-569).
- **The outbox is sent** on every connection (design 5.3, ADR-478). After `hello` the connection
  writes the pending events in order from the oldest, one `agentEvent` text each, byte for byte
  as stored, and an event appended later at once; it never has more than 64 numbers on the wire
  past the highest acknowledged. The loop's order is stop, idle deadline, heartbeat tick, read,
  outbox, so a backlog delays neither a heartbeat nor a read. A sent event is not a received
  frame: it does not move the idle deadline. A failed or stalled event write drops the connection
  as the heartbeat's does (the class `transport`, the word `write`), and the event stays. What a
  connection sent and the server did not acknowledge is sent again by the next, from the oldest
  pending event. `eventAck` is cumulative and counts as a received frame: the events up to its
  number leave the pending ones (on a blocking task; the file is rewritten as the outbox's rules
  say), those not yet sent by this connection are skipped, one at or below what is acknowledged
  changes nothing, and one above the highest number assigned closes with 1002 (the class
  `event-ack`) and drops nothing. After an acknowledgement whose rewrite failed, the connection
  takes the later ones at once, in memory, and tries the owed rewrite again only with the first
  one after a 10-second pause, so the rewrite is tried about once per pause and the window keeps
  moving. The server stores each event and acknowledges it after the commit
  (ADR-479), so a connection sends again only what an earlier one left unacknowledged; against a
  server that acknowledges none (a test's), every connection sends the whole outbox again.
- **Only local facts end the task**: the `open` and `start` refusals above, an outbox or a ledger that is poisoned and, when opened again
  before an attempt, is found corrupt (`Handle::ended()` is `OutboxUnusable` or `LedgerUnusable`; `connect` exits 1), and a stop. Every
  answer of the server, a 403, a 429 and Close 4002 included, is retried, and nothing is erased.
  The delay before the next attempt starts at 1 second and doubles after every wait, up to 60
  seconds; 403, a 429 on the session route, an unproven answer and Close 4001 or 4002 set it to 60 seconds at once.
  A 429 on the challenge route with a `Retry-After` of 1 to 60 seconds waits the longer of the two.
  A connection that received frames for at least 60 seconds after its `hello` sets the delay back
  to 1 second when it ends, unless it ended with 4001 or 4002. The first attempt starts at once.
  Each wait is the delay times a uniform share of 50 to 100 percent, drawn from the operating
  system's random source (a failed draw waits the whole delay), and a longer `Retry-After` is
  waited in full (ADR-520 item 7). All timing uses tokio's clock, never the wall clock.
- **A stop** drops an HTTP call or an upgrade in progress, and after the 101 sends Close 1001
  (at most 10 seconds to write it and 5 to read the answer); a stop during a heartbeat write
  drops the connection.
- **Logging**: one `info` line when the connection is up and one when it ends, with the close
  code the server sent; one `warn` per failure class (an unproven answer is `session-unproven`
  or `upgrade-unproven`, with fixed words that name both causes) until the next `hello`, and one per refusal
  until a session token is issued again, with `debug` for the repeats ("Entries with a rule of
  their own" in `operational-log.md`). The WebSocket library turns a Close code it does not
  accept (2000, for example) into 1002 before the agent reads it, so such a close is logged as
  1002 at `warn`. A refused job command writes one `warn` per reason on a connection and `debug`
  for the repeats, and when the connection ends one `info` line with the count per reason, if any
  command was refused (the operator refusals, the expired jobs, the duplicates and the commands for an earlier generation are counted in it too).

## Capabilities report

`agent::capabilities` builds the report the control channel sends (design 9.5, ADR-521 item 2).
`build` judges from files and launches nothing; it is blocking, so `Reporter` runs it on a
blocking task.

- **Platform**: the OS, the operating mode, the host's architecture (`uname`'s machine on Unix,
  `IsWow64Process2`'s native machine on Windows, in Rust's names; the build's own when the
  system does not say) and `emulated`, true when that differs from the build's architecture.
- **Workers**: one entry per worker service and ABI the build runs (`launch::runnable_abis`:
  the ABI of each Windows worker build, the host table's on Linux). One is available when its
  binary is a regular file in the `workers` directory beside the executable and, for
  `linux-x86` on an x86_64 build or `linux-armhf` on an aarch64 one, the ABI's program loader
  (`/lib/ld-linux.so.2`, `/lib/ld-linux-armhf.so.3`) exists; otherwise `workerMissing` or
  `runtimeMissing`.
- **VCIs**: the names the registration sources give, read as each worker build reads them
  (`launch::resolution_views`): the J2534 definition directory (on Windows the registry view of
  each build, or the debug override directory) and the D-PDU API root file. A name both APIs
  name is `ambiguous`, as the lookup refuses it. While a source of one API cannot be read, every
  name of the other API is `unresolved`, since the lookup cannot rule out that the unreadable
  source names it too. Otherwise the builds are tried in the launch's
  order, each skipped when its source names the name twice or in an unusable entry, or names a
  library that cannot be read or is built for another ABI, and the first library built for its
  build is taken. When none is, the name is `ambiguous` if a build's source named it twice,
  else `unknownAbi` if a library's header named no ABI the build serves, else `unresolved`. A
  library whose worker is not available is `workerUnavailable`. Otherwise it meets `check_library`
  under the system's trusted owners: it is loadable when the check passes; with findings it is
  `invalidSignature` or `writable` and is still loadable in user mode, which warns and loads
  (7.2); a library the signer check cannot read is `unreadable`. A trusted signer is reported
  with its subject and SHA-256 thumbprint. At most 64 names are listed, the first by name, and
  a name over 256 bytes is left out, with one `warn` per build.
- **IR schema versions**: the one this build runs.
- **`Reporter`** builds the report when the session starts, again each time the outcome record
  makes a job's end durable (`OutcomeRecord::watch_ends`) and every 5 minutes, and publishes it
  only when it differs from the last one. A build that panics is logged and tried at the next
  occasion.
- **A supplied session** (`connect::run_with`, the `harness-worker` feature): the session sends
  the report its caller gives and never rebuilds it, since the agent's own report judges the
  workers beside its executable, which the caller's supply replaces. `capabilities::supplied`
  makes one: the platform and IR schema version as above, no workers, and each VCI the caller
  serves loadable through its API. Without it the server would hold every job of a hardware
  check (design 9.5, ADR-521 item 6).

## Start deadline

`agent::deadline` judges the start deadline of a verified instruction (design 5.3; ADR-486, ADR-461 Decision item 6). The deadline is expired when it is at or before `max(device clock, mark)`, where the mark is the highest issue time of the instructions verified so far and of the offline kits opened for the kit store (Unix seconds, no skew allowance, no check against the clock); an instruction whose own issue time is at or after its deadline is expired too.

- **The file** is `<state>/registration/<agent-id>.issue-mark.v1.json`, one JSON object with `version` (1), `agent_id` and `highest_issued_at`, at most 1 KiB, mode 0600. It is written whole (a temporary file, synced, renamed over the file, the directory synced) and only when the mark in memory is above what the file holds. `IssueMark::open` takes its own lock file `issue-mark.lock` in the same directory (a second open, or one while a write still runs after a stop, is `InUse`, exit 3), then reads the file: absent is 0 and nothing is created; a symbolic link, a directory, an oversize or empty file, an unknown or missing field, another version, another agent ID or a value that is not a `u64` is corrupt (exit 1, register again; never repaired, never read as 0); a read that fails is exit 3. A file that reads back has its directory entry synced before its value counts as written (a sync that fails is exit 3), so a redelivery is never acknowledged on a rename a power loss could still undo. The mode of an existing file is not checked. A re-registration is a new agent ID and so a new file; the old one is left alone.
- **The order on a command**: the gate verifies; the channel raises the mark to the instruction's issue time (a maximum, the one place a command changes the mark; keeping an offline kit raises it too, "Offline kit store" below); the operator check; the duplicate check (ledger, below); the deadline (the device clock is read once, here, and not for a rejected, an operator-refused or a duplicate command); the synced write when the file is behind, for every verified command, a duplicate included; the ledger record; the intake; the first event; `commandAck`.
- **A write that fails** (the write, a sync, the rename or the directory sync) withholds the intake, the event and the acknowledgement, warns once per `hello` under the class `mark-write` and closes with 1011. The mark in memory stays raised and the file's known value unchanged, so the next verified command writes again. A stop during the write ends as a stop.
- **Status**: an expired job adds one to `commands_acknowledged`; `commands_rejected` is for the gate's refusals only.
- **After the acknowledgement**: the job intake judges the deadline again, with the same mark, when the job leaves its queue and while it waits for the server or the locks ("The job intake"); the deadline is decided once more at the job's first step, which refuses to begin a job whose deadline has passed (it ends `expired`, with nothing sent to the ECU); once the job has begun the deadline no longer applies. A job the agent holds after a restart is judged again where its program would start from its first instruction ("Resuming held jobs" below).

## Received-jobs ledger

`agent::received_jobs` records the jobs the agent has taken, so that a command redelivered is acknowledged and not taken again (design 5.3; ADR-489, ADR-229, ADR-461 Decision item 9).

- **The file** is `<state>/registration/<agent-id>.received-jobs.v1`: the magic `NGRRJOB\0`, the format version (`u32` LE), then frames in the journal's framing (length, CRC-32, payload): a header (agent ID, a protection word that is 0) and one record per accepted instruction (a number from 0, consecutive; the job ID; the ownership generation; the signed envelope byte for byte, at most 97 + 64 KiB). The first record creates the file (a temporary file at mode 0600, synced, renamed, the directory synced); later records are appended and synced; nothing is removed or pruned, and there is no size bound. `ReceivedJobs::open` takes its own lock file `received-jobs.lock` in the same directory, reads the file once and keeps the index from job ID to the highest generation only: absent is empty and nothing is created, a torn last frame is cut off (the cut synced, one `warn` with the byte count), a stale temporary file is ignored, the mode is not checked. Corruption (above) is exit 1 and never repaired; the agent ID must be a canonical UUID. A re-registration is a new agent ID and so a new ledger; the old file is left alone.
- **The rule**: a verified instruction for job `J` at generation `g` is a duplicate when `J` is recorded at `g` or higher; otherwise it is new, and a higher generation adds a second record. A duplicate is answered `commandAck` and counted in `commands_acknowledged`; no event, no intake call, no ledger write, no clock read, and a job past its deadline is still a duplicate. The record is made after the deadline check and the mark's write and before the intake.
- **The held jobs** are read through `ReceivedJobs::open_held_in(dir, agent_id, ended)`, which opens the ledger as `open_in` does (same lock, same torn-tail cut, same errors) and also returns a `HeldJob` (job ID, generation, envelope) for each job's highest-generation record, in the order those records lie in the file, leaving out the jobs for which the caller's `ended(job_id, generation)` says true. While reading it keeps one record per job, the newest of the highest generation so far. `highest()`, the duplicate check and the index are the same as after `open_in`; an ended job keeps its record.
- **A record that fails** (write, sync, rename, directory sync; a blocking task that panics fails the command the same way but does not poison the ledger) withholds the intake, the event and the acknowledgement, warns once per `hello` under `ledger-write` and closes with 1011; the index is unchanged and the ledger then refuses records (`ledger-poisoned`, 1011) until `ReceivedJobs::reopen_if_poisoned` succeeds, which the session calls before each connection: a frame that reached the file counts, a torn one is cut, a corrupt file ends the session (`Ended::LedgerUnusable`, exit 1), another failure warns once per `hello` as `ledger-reopen` and is tried again. A duplicate is acknowledged while the ledger is poisoned. An `Intake` that fails after the record was made leaves the record, writes no event and no acknowledgement and closes with 1011 under `intake`.
- **A stop during the write** ends as a stop; the write goes on holding the store and its lock, so a session started at once finds it in use (exit 3) until it ends.
- **After a restart**: the jobs `open_held_in` returns are the jobs the agent holds, and the intake runs them again before any job the channel delivers ("Resuming held jobs" below). A recorded job whose hand-over failed after the start is held at the next start.

## Job instruction gate

`agent::instruction::open(envelope, trusted_key, own_agent_id)` is the only way to a `VerifiedInstruction` (design 5.3, 11.1; ADR-461 Decision items 9 to 12). The envelope is the signed blob the server delivers; the trusted key is the server's instruction key, which the caller passes in (the registration record stores it, and the gate itself reads it from no file, variable or command-line option); the agent ID is the agent's own. The gate takes no worker handle and opens no link. Steps 1 to 4 below are `shared_crypto::instruction::open`, which the openings of the approval token and the offline kit share (`shared_crypto::approval::open` and `shared_crypto::offline_kit::open`, each under its own domain tag); the gate maps its errors to the refusals, and the offline kit's gate uses the same mapping. It checks, in this order, and stops at the first failure:

| Step | Check | Refusal |
|---|---|---|
| 1 | the format byte is known, then the envelope is long enough for its header and its payload is within 64 KiB | `Malformed`; `UnsupportedVersion` for an unknown format byte |
| 2 | the key fingerprint is the trusted key's | `UnknownKey` |
| 3 | the signature's r and s are in range | `Malformed` |
| 4 | the signature verifies over the payload bytes as delivered, under the instruction's own domain tag (not the connection proof's); a high-S signature is refused here | `BadSignature` |
| 5 | the body decodes with no byte left over and within its bounds | `UnsupportedVersion` for an unknown body version, else `Malformed` |
| 6 | the agent ID in the body is the agent's own | `NotForThisAgent` |

The operator check is not a step of `open`: it runs in the control channel's gate on the instruction `open` returned (ADR-483), because its answer is a job state and not a rejection.
Nothing reads the payload before step 4 has passed and nothing re-encodes the decoded instruction. `VerifiedInstruction` has private fields, no public constructor and no `Clone`; it gives the decoded `JobInstruction` by reference and the envelope bytes it came from, byte for byte, for the journal that will keep and re-verify them. A refusal writes one `warn` entry (reason, the envelope's length and, for `UnknownKey`, the fingerprint the envelope offered; `operational-log.md`) and returns the reason, which the control channel sends back keyed by the command's ID. The control channel's gate calls the variant that returns the refusal without writing the entry, and writes a bounded one itself; the free `open` keeps its own entry for one-shot callers.

## Offline kit gate and judgement

`agent::offline_kit::open(envelope, trusted_key, own_agent_id)` is the only way to a `VerifiedKit` (design 5.7.2, 11.1; ADR-593). It runs the six steps of the job instruction gate on an `OfflineKit` body signed under the kit's tag, with the same refusals.

`agent::offline_kit::judge(kit, preset, owner_id, documents, plans)` then accepts or refuses the kit whole. It keeps no state, so it judges neither expiry nor run count, and it opens no link. `documents` (`KitDocuments`) and `plans` (`identification::PlanSource`) give bytes by SHA-256, which the judgement hashes again. The checks, in order, stopping at the first failure:

| Check | Refusal |
|---|---|
| the preset is `personal` or `personalRemote` | `PresetTakesNoKit` |
| the kit's operator is the owner ID, byte for byte | `OperatorNotAllowed` |
| each document, and then the plan and each document the plan names, is served and hashes to its name | `DocumentUnavailable` |
| each procedure document loads and passes `diag_ir::policy::check_kit_procedure` (the job check under `Permission::ReadOnly`, a usable declared link and the kit's own bars), the check the server applies before a document is marked for the kit (ADR-612); the plan passes `load_plan` and `check_plan`, and a document the plan names that carries a procedure is one of the kit's document hashes | `NotReadOnly` |
| no procedure holds an `HmiRequest`, `HmiRequestFromStack` or `RecordInput` instruction | `NeedsServer` |
| no procedure is marked an actuator test | `ActuatorTest` |

Each procedure is judged in turn (the third to sixth rows), then the plan. A refusal is logged (`operational-log.md`).

## Offline kit store

`agent::offline_kit::store::KitStore` keeps the held kit and its run count (design 5.7.2; ADR-594) in `<state>/registration/<agent-id>.offline-kit.v1.json`, one JSON object with `version` (1), `agent_id`, `envelope` (the signed kit envelope in base64) and `runs_used`. The file is replaced whole (a temporary file made at mode 0600, synced, renamed, the directory synced), and the store holds `offline-kit.lock` while it is open.

| Call | What it does |
|---|---|
| `held` | the held kit and its count, or none |
| `keep(kit)` | for every kit that opens under the store's key and agent ID, kept or not, raises and syncs the issue-time mark (5.3) before reading the store, so a stale kit raises it too; then: with no kit held, holds it with no runs; the same envelope again keeps the count; a kit issued later replaces the held one, with no runs; any other is refused as stale |
| `begin_run` | reads the file again, refuses when no kit is held, when the expiry is at or before the later of the clock and the issue-time mark, or when the runs reach the kit's limit; otherwise writes the count plus one and then returns the permit |

`expired(kit)` raises and syncs the mark the same way and says whether the kit's expiry is at or before the later of the clock and the mark.

The caller judges a kit (`judge`) before `keep`; `keep` itself refuses only a stale kit and one that does not open under the store's key and agent ID, and does not judge the expiry.

Every read opens the stored envelope with the gate's checks. A file that does not parse, is not a regular file or is over 128 KiB, has another version or agent ID, or whose envelope does not open is an error for every call and is left as it is. Registering again (a new agent ID, a new file) or removing the file clears it; removing it also forgets the count.

## Receiving an offline kit

The control loop hands each `offlineKit` message to the `offline_kit::receive::OfflineKits` seam (`control::Collaborators::offline_kits`) as a task beside its reads and heartbeats, one at a time, and writes the `offlineKitAnswer` when the task is done. One more offer waits; a newer one replaces it, and the replaced one gets no answer (ADR-615). The kit in hand is not interrupted. When the connection ends the task is aborted (file work already started finishes), and no answer is sent.

`offline_kit::receive::Receiver` is the handling for a registered agent (design 5.7.2, "Receiving a kit"). It takes the documents from a `KitFetcher`, whose `fetch` returns only once everything the kit needs (its document hashes, its plan and the documents the plan names) is fetched and cached. `ngr-agent connect` wires a `Receiver` over the held kit store and the intake's own `Fetcher` (`fetch::kit`, ADR-615): each object is asked for by the kit's ID, with at most three attempts, and cached as a job's objects are, under the fetcher's lock for one object at a time, so a job's fetch is not held up for a whole kit. The fetched documents are read back from the cache, and hashed again, when the kit is judged. A kit whose object is not fetched is answered `documentUnavailable`.

## Operational log

The agent logs its own `tracing` events (design 12.2, ADR-348), with the settings of its own
table in the configuration file, `[config.agent.logging]` (`level`, `output`, `dir`;
`crates/vci-service-config/docs/logging-config.md`). Without them it logs at level `info` to two
places; `output = "null"` turns both off, the only setting that turns the file off (ADR-348
item 3).

- **stderr**, as one line of text per entry. When stderr is not a
  terminal, for example when a service manager collects it, each `external` field is written as
  its length only, since the OS may forward that output off the device (ADR-348 item 6).
- **A JSON Lines file** (`ngr_oplog`) in the configured `dir`, else the user's state directory:
  - `$XDG_STATE_HOME/nekoguruma/logs/` (an absolute `XDG_STATE_HOME`), else
    `~/.local/state/nekoguruma/logs/`, on Unix;
  - `%LOCALAPPDATA%\nekoguruma\logs\` on Windows.

  Each running agent writes a file of its own, `agent.{n}.log`, where `n` is the smallest
  number whose `agent.{n}.lock` it can lock. The file is rotated at 10 MiB, and 5 rotated
  files are kept. When the file cannot be opened, the agent warns on stderr and logs there alone;
  that stderr is the fallback ADR-348 item 5 treats as forwardable, so it writes `external`
  fields as their length only even on a terminal.

The agent checks the configuration file with the design 7.2 writability rules before it reads
the settings, as a worker does (ADR-285), with the device's `--mode`: in device mode a file
regular users can change is not read, and the agent logs with the defaults above and warns; in
user mode the file is read and the findings are logged as a warning. A setting that cannot be
used (a level that is not a filter directive, an output other than `"stderr"` or `"null"`, a
relative directory) keeps its default, with a warning, and so do all of them when the file does
not parse. The paths and the file's own text in those warnings are in their `external` field.

A run's entries are in a `job` span with its job id (the communication log's, when there is
one), generation 0 and the VCI name in the span's `external` field. The span is kept at any
configured level, so an entry logged during a job carries those fields even when the level is
above `info`. What an entry may hold is
`operational-log.md`.

## Configuration file

The agent and the worker find the library without `config.toml`, from the registry on Windows
and the registration definition directory on Linux (design 7.1.1), so the configuration root
(`vci-service-config`'s `config-root-*` features) does not change which library either one
resolves. The definition directory is fixed at build time (`NGR_J2534_DEFINITION_DIR` when
building, ADR-228); build the agent and the workers with the same one, or the agent can detect
the ABI, and pass the `LongSize`, of a different library than the worker loads. The worker's per-library settings still
come from its own `config.toml`, which with `config-root-exe-dir` is the file next to its build
under `--workers`.

## Write-job journal

The `agent` library's `journal` module keeps the write-job journal (design 5.5, ADR-244): one
append-only file, `{job_id}.g{generation}.journal`, per job and ownership generation, in a
directory the caller passes. Every commit is synced before it returns. Only the job's writer opens
the journal for writing: `Journal::create` and `Journal::open` take an exclusive OS lock on the
sidecar `{job_id}.g{generation}.journal.lock` and hold it while the journal is open, so a second
writer gets `JournalError::InUse` (ADR-255). Dropping the `Journal` unlocks the sidecar before
closing it, so a child process spawned meanwhile, which shares the open lock file until it runs its
program, does not keep the journal locked. The lock goes with the process, so a crashed run never
blocks the next one. Other readers use `Journal::read`, which takes no lock and never
changes the file. `JournalState::resume_total()` is the resumes of all stages added together, and `JournalState::begun()` says whether the job's run began: the journal holds a run start, or progress only a run makes (a completed step, an intent, a transfer or a first request, which covers a journal written before run starts existed). A journal that was only created, or holds only a resume, is not begun. The journal only records; committing an intent marker before the request it guards, and stopping the job when a
commit fails, are the job runner's duties.

`agent::run_program_journaled` is the runner that keeps it (ADR-252). It takes a
`JournalSetup` (directory, job key, the `ServiceSources` table for the ECU's identity, which
only a job without a document uses (below), and the VIN the job targets, which a first run records as the journal's first record and a
restart compares against, and the software version the job intends to write, recorded right
after it in the same creating write and compared the same way, ADR-268) and the job's guards ("Job guards"
below), which it returns with the result, and,
for every program (ADR-335 item 1; before it, only for one with a flash recovery plan or a section
marked `RecoveryRequired`, ADR-293), creates the journal once the link is open and the policy
allows the program, before anything is sent to the ECU. A journal that already exists ends the job with nothing sent: a job that ran before goes
on through `resume_program_journaled` ("Restart entry" below). Every run from instruction 0, a first
run or a plain start on an existing journal, commits the VM state it starts from as its first
record (the run start, ADR-272), at the run's first step count and before anything is sent, so
the journal marks where each such run began. The restart's replay commits one too, carrying the
entry state it starts from (ADR-274; "Replay to the erase" below); the continuation after it
commits none. Each time execution arrives at a plan's boundary, before that
instruction runs, it commits:

- at the entry, once per job and before its first transfer: the hardware part number and
  software version, read as raw field bytes (`inputs::read_field_bytes`) through the sources
  the program declares. A software version answered with the plan's declared "no valid
  application" response is not recorded, and the job goes on;
- at the erase: the transfer-start marker;
- at RequestTransferExit: its marker;
- at the first diagnostic primitive at or past a plan's recovery-required point that is neither
  of those: a request intent, so a crash before its response still places the interruption
  there (ADR-253);
- at the first diagnostic primitive of a pass through a section marked `RecoveryRequired`
  outside every plan's range: a request intent (ADR-291). A pass ends when execution arrives at
  an instruction outside such a section;
- at the first diagnostic primitive of a pass through instructions of a section that is not
  interruptible, ahead of the intent and the request marker there: a `SectionEntered` record
  ("Section passes" below, ADR-607);
- at every diagnostic primitive outside every plan's range (`entry_pc` up to, not including,
  `post_transfer_end_pc`) that is not safe to repeat: a request marker (the `Request` record,
  ADR-335 item 2). A primitive is safe to repeat when at least one section covers it and every
  section covering it is `Safe` (`restart::safe_to_repeat`); one outside every section, or under a
  `Safe` and a non-`Safe` section at once, is not. The runner takes the cancel check an intent
  has before the commit, so a cancel that arrives while the marker is being committed still
  leaves a marker for a request that was never sent, as an intent can.

When an instruction completes, it first commits the `SectionLeft` record of a pass that the step
leaves ("Section passes" below), then the block of a `FlashTransfer`, under the host's
running index (`TransferProgress`, ADR-250); a step record for every diagnostic primitive inside
a plan's range; the VM state on the record of a step that brings execution to a plan's entry
(a job that starts at the entry has its run start instead); a checkpoint, the VM state after the
step, for every diagnostic primitive outside every plan's range, except where the step already
carries a boundary state at the same step count (the `Checkpoint` record, ADR-335 item 2); the VM
state on the record of a step from inside the plan that brings execution to its post-transfer end, whatever its
instruction (one record when that pc is also the next plan's entry; a jump to the end from
outside the plan, such as a polling loop after it, records nothing; ADR-271 item 2, ADR-274); and the post-transfer completion
with that same step, right after the state. A commit that
fails, or a declared identity source that gives no value (`JobError::IdentityUnreadable`, or
`JobError::IdentityRead` when the read cannot be sent), ends the job before the next
instruction runs, so a guarded request is never sent without its marker and nothing is erased
without the identity.

When the procedure ends itself as failed (`Op::Fail`, ADR-280), the runner commits a
procedure-failure record before it returns `JobError::ProcedureFailed { pc, code, detail }`: the
`Fail` instruction's position and the procedure's code and detail, the detail decoded lossily and
the code and detail cut to 128 and 1024 bytes (`Program::validate` already keeps the code within
128 bytes and non-empty). It is the journal's last record except the control records below: it must come
after the last step, and the journal refuses every other record after it, in a commit and when it reads
the file back (`RecoveryFacts::procedure_failed`). A job without a journal (`ngr-agent run`, or a
plain start of a missing journal, "Restart classification" below) ends in the same error with
nothing recorded.

A run that stops on the step limit (`JobError::StepLimit`), on an instruction the VM refuses
(`JobError::Vm`), on a refused take of control (`JobError::ControlRefused`) or on a control held
past its time limit (`JobError::ControlTimeLimit`) commits a run-stop record the same way before it returns its error (ADR-288): the
instruction it stopped at, the step count it had reached and the reason (`RunStop::StepLimit` or
`RunStop::Vm` with the VM's error, `RunStop::ControlRefused` or `RunStop::ControlTimeLimit` with
the data identifier). It is terminal like the procedure-failure record
(`RecoveryFacts::run_stopped`): it must come after the last step, nothing but the control records and the cleanup pass's records (`CleanupPass`, `SectionInterrupted`) may follow it, and a
commit that fails ends the job in `JobError::Journal` instead. A VM error found before the run
(the program's or the journaled state's schema version) is not a run's stop and is not recorded.

A restart that ends in `JobError::IdentityMismatch { identity }` (the gates of step 2 or step 3a)
commits an identity-abort record first (`Journal::commit_identity_mismatch`, ADR-286): the
`IdentityKind` only (a VIN or a hardware part number; the journal refuses a software version), with
no position, VIN or value. It is terminal like the procedure-failure record: the journal refuses
every record except the control records after it and after a procedure failure, in a commit and when it reads the file back.
`RecoveryFacts::identity_mismatch` and `RecoveryFacts::procedure_failed` hold the two endings. A commit that fails ends the job in `JobError::Journal`, and the mismatch is only
logged. No on-site ending is journaled.

`ngr-agent run` uses `run_program` and keeps no journal; it sends read-only requests, or any
request to `sim-vci` or `iso22900-mock` in a debug build (ADR-247, ADR-331).

**Section passes** (ADR-607). A pass is the consecutive arrivals at instructions that lie in a
section whose `interruptible` is not `Yes`; its key is the instruction it began at, and a flash
plan's `entry_pc` always begins one. `SectionEntered { entry_pc }`
(`Journal::commit_section_entered`) is committed before the pass's first diagnostic primitive,
and `SectionLeft { entry_pc }` (`Journal::commit_section_left`) on the step that goes to an
interruptible instruction or to a plan's entry, before a cancel is taken there. The program's
end writes no exit, and a pass with no diagnostic primitive writes nothing. A replay and a redo
begin at the plan's entry, so they record the key the interrupted run left open, and a later
complete pass clears it. A continuation after a read-back verification does not run the plan, so
before its cancel check `JobJournal::continue_after_plan` settles the passes keyed within the
plan's range (ADR-609): where the plan's end may be interrupted, or is a plan's entry, it commits
their exits; where the end lies in a wider section, it goes on in the latest of them, whose exit
the step that leaves the section commits. A restart whose `check_state` gives any verdict but
`ReadBackVerification` on a journal with the rewrite complete (`completed_pass_interrupted`)
commits the entry of the plan's `entry_pc` first (a cancel before a verdict commits nothing), and
until the redone plan's post-transfer completion the redo commits no exit for that key
(`JobJournal::keep_open_until_rewritten`), and the completion commits it where execution is not in
that pass. A failed commit of the entry keeps an on-site verdict and otherwise ends the run in the
journal error.
Once the entry is committed, the program's start is no interruptible point
for that pass (ADR-337). Both records are appended to the format, with no version change, so an
older build refuses a journal that holds one. `JournalState::open_sections` folds them into the
keys not yet left, and is `None` for a journal with neither record. The records are no progress
of their own (`JournalState::holds_progress`). A leave of a key that is not open, and
either record after a verdict, is refused.

**A cancel with a pass open** (ADR-610). While the journal holds a pass open, the run takes no
operator's cancel: `cancel_flag` gives the step loop, the restart's steps and the continuation the
agent's own stop flag (`Job::with_stop`, read through `ProcedurePosition::stop_flag`) in its place,
and a resume's first check before the link opens does the same (`restart::section_open`). That
covers the restart's checks, the erase, the replay, the redo, a checkpoint resume, a rerun from the
program's start, which is no interruptible point for the cancel then, and the reopening of a lost
link. A software-version answer that decides is judged before that flag is looked at
(`restart::check_state`). The flag is taken at the first interruptible instruction once no pass is open; a program that
ends first ends `completed`. A stop is held only where the instruction holds it. Dropping the
run's future sets both flags. The intake treats such a job as not cancelled until the run ends
(`RunMode::by_cancel` gives `Held`): the cancel ends nothing at the dequeue or before the run, the
deadline and the attempt bound apply, `supervise` sets only the job's flag (never the shell's, so
the wait for the locks goes on), and the first-step hook does not answer `Cancelled`.

`restart::section_open` says whether a run was interrupted in a section: where the journal holds
section records, a pass is open; otherwise the newest record that places the run lies in one
(ADR-568 item 9, ADR-592). The restart and the dequeue consult it before a run's first step: a cancel is held (above), and a passed start
deadline and a failure of the agent's own (a refusal before a resumed run, a resumed run's
failure before its first step) end such a job `needsOnSiteRecovery` rather than
`expired` or `failed` (`RunMode::ended_by_expiry`,
`job_report::ended_by_standing`). A journal's own verdict stands.

The end of a live run consults it too (ADR-608). `Worker::supervise` reads the journal once
(`JournalReading`: the standing and whether a pass is open) after the run, and after a panic of
the run task. With a pass open, `job_report::ended_with_open_pass` turns `cancelled` (an
operator's), `failed`, `preconditionFailed` and `expired` into `needsOnSiteRecovery`. A resumed
run that stopped on an error `repeats_on_every_resume` does not list
stays open, so the attempt bound judges it, and so does a run, a first one included, whose
standing leaves it open (`Resumable`). `JobError::Panicked` is not such an error: it ends on
site, open standing or not. A procedure's failure, an identity mismatch, a run's stop, a decided
journal, a journal with something held (its cleanup runs first) and an actuator test's
interrupted end keep their ends; an actuator test cancelled with a pass open ends
`interruptedOutputsReturned`. After a panic of the run task, a decided journal gives its verdict
and one with something held leaves the job open (`JournalStanding::keeps_own_end`).

A journal written before the records is read by position, which a later run's records move. So
a resume on such a journal that places the run in a section and is going to run the program
first commits `SectionEntered` with the key of that pass (`restart::unrecorded_pass`: the first
of the uninterruptible instructions leading up to the position, not past a plan's entry or a
function's start), and from then on the records decide.
A run that a journal does not let be read is judged by what was known before it
(`RunMode::in_section`).

A plain procedure, the steps outside every plan, is journaled by two records appended to the
format, with no version change (ADR-335 items 1 and 2; `Journal::commit_checkpoint` and
`Journal::commit_request`). Both carry the position of the primitive (its pc and the step count
before it runs, as a step record does), so a checkpoint and the step record of the same primitive
share one step count:

| Record | Committed | Folds into |
|---|---|---|
| `Checkpoint { at, vm_state }` | after a diagnostic primitive outside every plan's range, with the VM state after it; not where the step carries a boundary state | `JournalState::latest_checkpoint` only |
| `Request { at }` | before a diagnostic primitive outside the plans that is not safe to repeat | `RecoveryFacts::first_request` and `last_request` |
| `RequestNotSent { at }` | when a run ends with the newest `Request` provably unsent (ADR-392, "Repeating a failed primitive" below) | `RecoveryFacts::last_request_unsent`; `last_request_withdrawn()` says it names `last_request` |

The checkpoint must come after the last step and not before the last request or the latest
checkpoint (it may share their step count), and a request after the last step and after the
previous request. A request-not-sent record must name the newest request, once, and come after the last step; the record is appended to the format like the others, with no version change. A VM state whose record would not fit in a frame (`MAX_FRAME`) leaves no
checkpoint and does not end the job: the commit is refused before anything is appended, the
journal is unchanged, and the run goes on. A missing checkpoint only makes a restart more
conservative (ADR-335): the latest checkpoint stays an older one, and a completed request that is
not safe to repeat with no state after it counts as unconfirmed. `JournalState::latest_checkpoint` is the newest state of any record that carries
one: a checkpoint, a run start or a step with a state (a run start is at the step count it starts
at, the others at the step they completed). The facts a flash plan's restart reads (the last step,
the last and previous VM state, the last intent, the interruption point) are not changed by either
record, so the classification of a journal with a plan is the one described below.
`JournalState::last_completed_state` is the newest state of a checkpoint or a step, which a run
start does not replace; for a journal with no section record, a restart reads it to decide
whether a completed state is held and whether the interruption lies inside a section (ADR-592,
ADR-607).
`restart::next_steps` counts them, so a run that goes on with the journal records after them. A
primitive costs one fsync for its checkpoint and two when it is not safe to repeat. The restart
classification reads the new facts ("A plain procedure" below).

Because every journaled job now keeps a journal, a plain program's declared failure, step-limit
stop or VM refusal is terminal across resumes, as for a plan program (ADR-280, ADR-288), and
`run_program_journaled` called again with an existing job key on a plain program fails because
the journal exists, instead of running the program again.

The restart's use of the records is the classification of a plain procedure, below.

The journal also holds what a job has taken control of or started and has to give back (ADR-605
item 3), in two records appended to the format, with no version change
(`Journal::commit_control_started` and `Journal::commit_control_settled`):

| Record | Meaning |
|---|---|
| `ControlStarted(ControlStart)` | a request that takes control or starts a routine is about to be sent: the target's index, the item (`ControlItem`, a data identifier or a routine identifier), the returnControlToECU or stopRoutine request without its mask, and the mask bits the request takes |
| `ControlSettled { target, item, outcome }` | how an attempt on an open item ended: settled (`SettledBy`: a positive answer, a listed NRC, the end of the session, or a start that was not taken), for the whole item or for the mask bits it names, or not returned (`NotReturned`: an NRC, no answer, or not sent) |

Three more records belong to the cleanup (ADR-606): `RunCompleted { vm_state }`
(`Journal::commit_run_completed`), committed by the runner when a run completes while something is
held, with its final VM state, before the cleanup starts, and followed only by the control records
and the cleanup pass's records; `CleanupPass { count }` (`Journal::commit_cleanup_pass`), committed
by a restart's cleanup pass before its first request; and `SectionInterrupted`, committed by a pass
that finds the run interrupted inside a section that may not be interrupted. The last two are
accepted after a verdict too.

`JournalState::open_controls()` folds them into the items not fully settled, in the order they were
first started. A later start of an open item adds its mask bits and keeps the item's place; a
settle that names mask bits leaves the other bits held; an item that was not returned stays open
with the reason. `OpenControl::cleanup_request()` is the request followed by the bits still held.
Both records may follow a terminal record, and they change no `RecoveryFacts` field, so the handover
summary carries none of them. A commit is refused, and a file that holds such a record is corrupt,
when a settle names no open item or a mask of another width, when a `NotTaken` settle has a mask or
no start to undo, when a start changes the width of an open item's mask, or when a start has a
target beyond `MAX_TARGETS`, a request that is not the returnControlToECU or stopRoutine of its
item, a mask with no bit, or a mask on a routine. A refused commit changes nothing. The runner commits them
("Controls and routines a run holds" below).

Further properties of the format:

- `NotTaken` undoes the item's newest start alone: the item goes back to the mask bits and the
  not-returned reason it had before that start, and is removed if that start opened it. Any other
  outcome of the item after a start leaves nothing to undo.
- The records hold no step position: the record order is the order of the starts.
- The open items are kept outside `RecoveryFacts`.

An agent that predates these records reads a journal that holds one as corrupt
(`UnreadableJournal`) and ends the job on site, as with the earlier record additions (ADR-268,
ADR-272). A crash after a `ControlStarted` is durable and before its request is sent leaves the item
open, so a cleanup after the restart returns a control that was never taken: the ECU either accepts
that, or answers with an NRC the item does not list, which ends the job on site.

## Controls and routines a run holds

The runner follows every request the procedure sends (design 8.2.5, ADR-605, `controls` module).
`diag_ir::control::classify` names what each request does from the job document's variant; without
a document, a 0x2F request that takes control is refused, since no service is declared. One
registry per run, kept by the worker host (`OpenControls`, the fold the journal uses), holds what
is taken or started:

- A take, or a start of a routine whose variant declares its stop, is committed
  (`ControlStarted`, when the job has a journal) before it is sent. A negative answer, or a failure
  that proves nothing was sent, undoes it (`SettledBy::NotTaken`). A commit that fails ends the run
  in the journal error with the request unsent. A take whose mask selects no bit is not followed.
- A request that would take control and is no declared service, or does not fit its service's
  parameters, is not sent: the run stops in `JobError::ControlRefused`, journaled as a run stop
  and reported as `failed` with `procedureError`.
- The procedure's own return or stop settles on a positive answer that echoes the request's item
  (data identifier and control parameter, or sub-function and routine identifier; a mask's bits
  only) or a listed NRC, and records `NotReturned` for another NRC, no answer or an unsent request. The silence of a
  suppressed positive response settles nothing.
- An accepted DiagnosticSessionControl to the default session, or an accepted ECUReset with
  sub-function 1 to 3, answered positively, settles every entry of the target
  (`KeepAlive::session_after` on the answer). The silence of a suppressed positive response
  settles nothing, since a request lost on the way is silent too.
- A take also sets the entry's deadline, the service's `control_time_limit_millis` from a reading
  of the monotonic clock taken before the request is journaled and sent. An entry keeps the
  earliest deadline of its takes until it is settled; a take undone as not taken gives the
  deadline back. The deadline is in the run's registry only, not in the journal.

Before each step of the VM, which includes each poll of a wait, again after the identity reads and
marker commit of an arrival at an instruction, and when the program ends, the
runner looks for passed deadlines (`controls::expired`), whatever section the run is in, and
before it takes a cancel or the step limit there. The run stops in `JobError::ControlTimeLimit`,
reported as `failed` with `procedureError`: an unsent request's marker is withdrawn and the run
stop journaled, and then `controls::return_expired` sends the `cleanup_request` of each expired
entry, last started first, with the origin `cleanup`, the repeats the cleanup makes and the
settling rule of the procedure's own return, and records the outcome. The cleanup does not send
those entries again, so one the ECU refused or did not answer ends the job on site. If a send loses the
path to the VCI, it and the entries not yet sent are left to the cleanup, which reads the VIN
first. Nothing checks a deadline while a request waits for its answer, while a resend pause or a
wait for the VCI to come back lasts.

When the run is over, whatever its end, and before the link closes, the cleanup sends
`OpenControl::cleanup_request` for each entry, last started first, with the origin `cleanup` in the
communication log, past a latched session loss or keep-alive failure. A request is
repeated (`JobLimits::max_primitive_repeats`, after `wait_poll`) after the errors the run repeats a
request safe to repeat for (`restart::resend_of`): no answer, a failed primitive, lost events, a
held link or a full queue. When the run lost the path to the VCI, or the cleanup does, the job's
VIN (the journal's target VIN, else the one the job was given) is read again first, and the link is
opened again if need be, up to the run's reopen limit (`max_link_reopens`), counted for the cleanup
on its own, each waiting `vci_return_wait`. Without a VIN to compare, as for a job without a
journal, nothing more is sent after a lost path. A journal that cannot be opened for the cleanup leaves
it unrecorded. If any entry is left, the run's result is replaced by
`OnSiteInterventionRequired(ControlsNotReturned)`.

A resume of a job whose journal holds an open entry runs only the cleanup (design 8.2.5, ADR-606;
`runner::cleanup_after_restart`). After the job content, VIN and intended-version comparisons of
every resume, it counts the pass (`CleanupPass`, at most `JobLimits::max_procedure_resumes`), journals an interrupted
section, reads the VIN through `restart::check_procedure_identity`, which takes the per-vehicle
lock, and fills the host's registry from the journal, so the cleanup above gives it back before the
link closes, with each request sent once (no repeat, and no resend after a lost path). A resume refused by one of
those comparisons ends `ControlsNotReturned`. Each pass sends each request once; a later pass
sends what is still open again. After a pass has begun the program never runs again. A vehicle
that is not shown to be the job's, or a pass over the limit, sends nothing more and ends
`ControlsNotReturned`. With everything given back the result is the journal's verdict, and without
one `JobError::ActuatorTestInterrupted` for a program marked an actuator test and
`OnSiteInterventionRequired(InterruptedHoldingControls)` for any other.

## Outbox

The `agent` library's `outbox` module keeps the events the server has not confirmed (design 5.3, ADR-478): one file per agent ID, `<state>/outbox/<agent-id>.outbox`, in the journal's frame format (length, CRC-32, payload). A header frame holds the format version, the agent ID, a protection field that is 0 and the floor, the number of the last event the file no longer holds; each event frame is its number followed by the exact text of the control frame that carries it, so a resend is byte-identical. `Outbox::open(mode, agent_id)` takes an exclusive lock on the sidecar `outbox.lock` of the directory (a second opener gets `InUse`), creates the file whole when it is missing, cuts a frame that a crash left unfinished (the last frame, also when it is complete but fails its checksum, as in the journal; a damaged length field or zeroed block followed by a whole event is not torn but `Corrupt`), syncs the file, then the rename (the directory on Unix, the final file on Windows; a failure fails the open), once before its frames count as pending, removes a stale temporary file, and leaves the files of other agent IDs alone with one warning that counts them. A file whose header names another agent ID, whose format version or protection is unknown, whose frame fails its checksum before the last one or whose numbers are not contiguous is `Corrupt`: it is not repaired, replaced or set aside, and the owner registers the agent again.

`append(kind, text)` is blocking (a file sync). It numbers the event with the highest assigned plus one, asks `text` for the frame's text with that number in it, writes and syncs the frame, and only then returns the number and lists the event in `pending()`; a text over 128 KiB is `TooLarge` and a full file is `Full`, both before the event is written and without using a number; before answering `Full` an append retries a rewrite an earlier acknowledgement owes, and answers `Poisoned` if that rewrite poisons the outbox. The file may grow to 16 MiB; a `Kind::Received` event is refused above 8 MiB so that the events that finish accepted jobs keep room. Nothing is dropped for room: the producer keeps the fact in its own journal and reports it later. The outbox poisons (`Poisoned` until it is opened again) in exactly these cases: an append whose write or sync fails; a rewrite whose handle cannot be reopened, after a failed or a successful rename; and a rewrite whose sync after the rename fails (the directory on Unix, the reopened final file on Windows). While the file is being created the last two fail the open instead. A counter that would give `u64::MAX` is `Corrupt` (the highest number given is one below, so the file reads back). `ack(n)` is cumulative and changes memory only: a number at or below the last acknowledged one drops nothing and one above the highest assigned is `OutOfRange`. The acknowledged prefix leaves the file by a rewrite (a temporary file, synced, renamed over the old one, directory synced) when nothing is pending or 64 KiB are acknowledged; the header's floor keeps the counter across an empty file. The old handle is closed before the rename, which Windows needs. A rewrite that fails keeps the old file and is owed: any later acknowledgement, a repeated one too, and an `append` that would answer `Full` try it again first. After a restart an acknowledged event that was not rewritten away is pending again and is sent again. `reopen()` is the way out of `Poisoned`: it releases the file handle and the writer lock, then repeats the open (a torn tail cut, the counter continued from the file, the pending events read back); on failure the outbox stays poisoned, holds neither, and may be reopened again.

`control::SharedOutbox` shares the open outbox between the control channel and the producers of events: `append(kind, text).await` runs `Outbox::append` on a blocking task and wakes the connection that waits for events (a wake-up that finds nobody waiting is kept, so the next wait ends at once). `Outbox::acked()` and `Outbox::rewrite_owed()` give the acknowledged number and whether a rewrite is owed; the channel reads them to apply its window and its pause. The channel sends the events and applies `eventAck` ("Control channel session" above). `reopen_if_poisoned().await` runs `reopen` on a blocking task when the outbox is poisoned; the session calls it before every connection attempt, after the reconnect delay, so the delay paces the retries. `Corrupt` (or `BadAgentId`) from it ends the session with the handle's `ended()` set, and `ngr-agent connect` exits 1 as for a corrupt outbox at start; any other error is logged (class `outbox-reopen`) and the reopen is tried again before the next connection.

## Upload ledger

The `agent` library's `upload_ledger` module keeps the objects still to be uploaded over the data channel (design 5.2, ADR-493 items 11 and 24 to 28): one file per agent ID, `<state>/uploads/<agent-id>`, in the journal's frame format, with the lock `uploads.lock` beside it. The header frame holds the agent ID, a protection field that is 0, the highest entry number ever given when the file was written and how many entries that write held; each entry frame holds its number, the job and generation (`JobKey`), the kind (`Result` or `CommLog`), where the bytes are, their length and their SHA-256. Its caller is the uploader, which `connect` runs beside the control session (ADR-493 item 10).

- **Enqueue.** `enqueue_result(key, bytes)` writes the bytes to `<agent-id>.objects/<n>` (owner-only, synced, the directory synced) and then appends and syncs the entry; `enqueue_comm_log(key, path, digest)` appends an entry that names an absolute UTF-8 path and covers its first `length` bytes, with the `Digest` that `digest_file(path)` took beforehand, and never opens, changes or deletes the file. Each is blocking (file syncs). The same job, generation and kind with the same length and digest returns the pending entry's number and writes nothing; another length or digest is `Conflict`. A result over 64 MiB or a log over 4 GiB is `TooLarge`; an enqueue that would take the file past 1 MiB or the stored results past 1 GiB is `Full`. A refusal uses no number.
- **Order.** `pending()` lists results before communication logs and, within each, the oldest first; `next()` is its first entry, and `object_path(entry)` where its bytes are.
- **Removal.** `finished(n)` rewrites the whole file without the entry (a temporary file, synced, renamed over the ledger, the directory synced) and then deletes a stored result's file. A number already removed answers `Ok` and writes nothing; one above the highest given is `OutOfRange`. A failure before the rename leaves the entry pending and the ledger usable.
- **Open.** `UploadLedger::open(mode, agent_id)` takes the lock (a second opener gets `InUse`), creates the file whole when it is missing (the first open only; see `reopen()` below), cuts an append a crash tore, syncs the file and the rename, removes a stale temporary file, and only then deletes stored files no entry names. A file whose header names another agent ID, whose version or protection is unknown, whose rewritten entries are damaged or fewer than the header says, whose appended entries do not continue one by one from the highest number, or that holds two entries for one job, generation and kind is `Corrupt`: nothing is cut, swept or repaired.
- **Poisoning.** A failed append, or a failure after a rewrite's rename, poisons the ledger: enqueues and removals answer `Poisoned` until `reopen()` succeeds, and the result's file is kept, since the frame may have landed. A reopen that finds the file gone answers `Corrupt` rather than creating it, so the results the lost entries named are not swept. Reads serve what the ledger holds in memory.

## Data channel client

The `agent` library's `uploader` module holds the uploader (design 5.2, 5.4, ADR-493 items 10 to 14, ADR-495): the client below and the loop that drives it from the upload ledger. `ngr-agent connect` runs it as its second task ("The uploader" under `ngr-agent connect`). Nothing enqueues a job's result in production yet: that belongs to the item that runs jobs. A log is enqueued when the server's `logUploadCommand` asks for it ("Log requests" below), and `debug enqueue` (below) drives it for tests.

- **The loop.** `uploader::start(record, key, ledger)` starts one task and returns a `Handle` (`stop`, `stopped`, `status` with the counts delivered, passed over, abandoned, set aside and retried, and `ended`); `SharedLedger` wraps the open `UploadLedger`, runs each ledger call on a blocking task and wakes the loop on every enqueue. The task takes the ledger's entries in its order (results before communication logs, the oldest first), one object and one connection at a time, and exchanges a token of its own only while work is pending; a 401 drops it, exchanges again and repeats that request once; an answer the server did not prove drops it too, with no repeat (below).
- **An attempt** starts at begin, after the source check, and ends in one of five ways (ADR-495 items 5 to 10): delivered (`finished` removes the entry), retried after the back-off (1 second doubling to 60, back to 1 when a part is stored or a removal follows a `finished` answer), passed over (a refusal: the entries behind it go first and it is tried again every pass; nothing durable changes), abandoned (`UploadLedger::abandon`, only when the source file is missing, shorter than the entry or hashes otherwise, or when the server answers begin with a proved 409, ADR-526 item 7; a result's ledger copy goes with the entry and a communication log's file is never touched), or set aside until a restart (a second `failed` completion in a row; the first one re-checks the source and begins once more). A status answering 503 for an `open` row (the server's store could not list its parts) is followed by one completion, whose answer decides; an `open` row whose upload the store has lost is completed by the status itself, which answers the outcome in its 200 form. A completion answering 409 `open` twice in a row passes the entry over, so a store that keeps losing the parts cannot make the agent send the object again and again. After any attempt that stored no part and got no `finished`, the next attempt waits the back-off before it starts, also when it made no request (a source that cannot be read, an abandon that fails to write); a failed token exchange always waits, keeping a `Retry-After` or the 60-second cap. An answer that is not proved by the server (the next item) is retried the same way at the cap, also after parts were stored in the attempt.
- **The source** is checked once per run, by hashing the first `length` bytes, and again after a `failed` completion; a part that reads short clears the check and is retried.
- **The ledger.** A poisoned ledger is reopened at the top of each pass; a reopen that fails for I/O keeps uploading from memory with one warning, and a ledger that does not read back ends the task (`Ended::LedgerUnusable`). A removal that fails is passed over and tried again by the next pass's begin, which answers `finished` without a byte sent.
- **Warnings** are one per entry and class (its number, kind, class and status; never a URL, token or digest); retries log at debug level only.

The client:


- **`uploader::http`.** One HTTP/1 request per connection over a loopback stream the agent dials, `Connection: close`, no redirect followed (a 3xx is an answer like any other). The head is bounded as `server_http`'s is, a JSON answer at most 64 KiB, and a body is read only for the statuses the request names (for the four routes 200, 201, 202 and 409; for the download route every status that is verified, below). Every JSON request carries a fresh `Ngr-Nonce` (32 random bytes, standard padded base64) and the answer's single `Ngr-Server-Proof` value is kept beside its body; a PUT and a GET carry neither. A body cut short is reported as cut, not as a failed request. A PUT's body is streamed from a blocking reader in 64 KiB chunks with its length declared, so memory does not depend on the server's part size. No progress: a connection with no byte read or written for 30 seconds is dropped, a connect takes at most 5 seconds, and a JSON route at most 60 seconds in all; a PUT that keeps moving has no total.
- **The pinned TLS dial (ADR-505).** The client's `put` and `get` take a certificate pin (`ngr_pinned_tls::CertPin`), not an optional one: no object is sent or read without TLS. The dialled stream runs a TLS 1.3 handshake before the request, inside the same 5-second connect bound as the dial, and accepts the server only when its leaf certificate has that SHA-256 and the handshake is signed by that certificate's key (validity dates, names and certificates after the leaf are not judged; no session is resumed). The handshake runs above the byte-counting stream, so the 30-second no-progress clock counts the bytes on the socket, and above the dial seam, so the loopback literal stays in `LoopbackPorts`. A refused handshake is `Error::Tls` (the certificate, the signature or the handshake's mechanics), classed a retry with the words `object-tls-certificate`, `object-tls-signature` and `object-tls-handshake`; no byte of the request was sent, so the part URL's bearer never reaches a refused peer. A refused handshake has no cap of its own: it is not the unproven class (no session token goes to the object port, so a peer that refuses or fakes the handshake learns nothing a retry gives away further), and the entry stays in the ledger for the next attempt, whose answer carries the pin the object server has then (a process that took the port, the real certificate without its key, a plain HTTP server, and a certificate regenerated while the agent held an older answer all end this way). The JSON routes to the server stay plain HTTP on the registered origin.
- **`uploader::part_url`.** The rule for an object URL (a part URL or a download URL): it must begin with `https://` in lowercase (`http://` and `HTTPS://` are refused) and the registration origin's host, byte for byte, followed by `/` (port 443) or by `:` and a port from 1 to 65535 written without leading zeros, and holds no userinfo, `#` or non-graphic byte, within 4096 bytes; anything else is refused and not sent to. The rest of the URL is sent unchanged as the request target, its authority as `Host`, and no token goes with it. The target made by the rule also holds the pin of the certificate its answer carried, and only there: the pin is in no requester and no client, so a URL and its certificate cannot be paired wrongly.
- **`uploader::routes`.** The four routes with the session token as bearer, and their answers read strictly: an upload ID that is a canonical UUID, the part count the agent computes from the length and the server's part size (at most 10000), `partsHeld` within it. A part-URL answer is `{url, certificatePin, expiresInSecs}`, and so is the download answer; both are judged by one function (`routes::object_target`) in one order: the body's shape (the pin is a required member; no unknown member), a life above zero, the pin's spelling (64 lowercase hexadecimal digits: 63 or 65 digits, uppercase, a space or a non-hexadecimal digit is refused, not normalized), then the URL rule. A shape, a life or a pin that fails is an answer the route never promises (class `PassOver` for an upload, which ends a fetch) and a URL that breaks the rule is a retry; nothing is dialled for either. Each answer is either a typed result (begun, a status, a part URL, a completion that is finished, completing, open, failed or unstated) or a failure classed for the loop: a 401 asks for a new exchange; no answer, no progress, a 3xx, 408, 429, 502, 503, 504, a 409 on a part URL and any failed PUT are retried; a begin 409 that the server proved (it answers one only for a `finished` row of another declaration, another agent's row, ADR-526, or a slot that has started as many uploads as it may, ADR-531) is the class `Abandon`: the entry is removed, whatever the problem body says; and a 400, 404, 413, 500, any other 4xx or an answer the route does not promise is passed over.
- **The server's proof (ADR-504).** The statuses a route promises as results (begin 200, 201 and 409, part URL 200, status 200, completion 200, 202 and 409) are verified with the shared `answer_proof::Verifier` before any of the body is read: the proof must bind the answer's status and exact bytes to the request's method, target, body and nonce under the instruction key the agent took at registration. An answer that is not proved is the class `Unproven`, however its body looks (a body over 64 KiB or cut is not proved): the token is dropped as for a 401, there is no repeat, the next attempt waits the 60-second cap, and nothing of the answer is acted on (a `finished` removes nothing, a part URL opens no connection, a failed completion sets nothing aside). Any other status is classed by its status alone and not checked (a 401, the retried statuses, the other refusals, a part URL's 409). The part's PUT to the object store carries no nonce and expects no proof. The exchange's `session-unproven` is one warning since the last token was issued, debug after; the data routes' `unproven` is one warning until a data route's answer is proved (each unproven answer drops the token, so a token issued says nothing of it), debug after; both with a fixed text naming both possible causes (another process holding the server's port, a changed instruction key); never the nonce, the proof, the token, a body or a URL (`operational-log.md`). A body that stalls after the head of a checked status arrived (a proof is checked on the head's headers and the whole body, so the stall is met while the body is read) ends as a transport retry by the no-progress or the total limit, not as `unproven`; nothing durable changes, and an impostor could cause the same with a status the agent does not check.
- **Shared with the control channel.** The token exchange (`control::exchange`) takes its dial, signer, randomness and identity as seams and logs through a small trait, so the uploader can run its own exchange (ADR-493 item 10) with its own log lines; the control channel's behaviour and lines are unchanged. The dial gains a port-taking form whose production implementation dials the IPv4 loopback address only.

## Fetching a job's objects

The `agent` library's `fetch` module is the download leg of the data channel (design 4.1, 8.2.6, 14.3, ADR-497 items 6 to 8): it fetches the documents and the artifact that a verified instruction names, and an identification instruction's plan with the documents the plan lists (ADR-600), from the object store, through `POST /api/v1/agent/downloads`. `connect` opens the cache once and gives the `Fetcher` to the job intake ("The job intake" below), which calls `Fetcher::fetch_all` with the verified instruction before the run's first step (an offline kit's receiver calls the same `Fetcher` as a `KitFetcher`), `Fetcher::read_document` for the bytes of each document it runs and `Fetcher::read_plan` for an identification job's plan; no other code reads the cache's files.

- **API.** `Fetcher::new(record, key, ObjectStore::open(mode)?)`. `fetch(instruction, kind, digest)` makes one attempt and returns the cached file's path and length (`Fetched`); `fetch_retrying` is the bounded loop (the control channel's back-off, 1 second doubling to 60, a longer `Retry-After` honoured, at most the given number of attempts); `fetch_all(instruction, attempts)` takes every document hash, then the artifact hash, then an identification instruction's plan hash and the documents the plan lists; `read_plan` returns those bytes (`PlanObjects`), with no documents when the plan does not decode; `read_document` returns a document's bytes from one load that reads and hashes them under the fetcher's lock, so no other task's commit or delete interleaves. Only a digest the instruction (or, for a kit, the kit and its plan) names, under the kind it names, is fetched (`NotNamed` otherwise, with nothing sent); the documents a plan lists count as named only inside `fetch_all` and `read_plan`, after the plan's bytes hashed to the signed plan hash. One fetch runs at a time, so a second request for the same digest finds the cache. A stop is dropping the future: the temporary file is deleted, nothing is reported.
- **One attempt.** The cache first (a hit sends nothing and exchanges no token); then the token, exchanged only now, by the fetcher's own exchange through `control::exchange` (the token holder and its log, `crate::data_token`, are shared with the uploader) (a 401 from the route drops it, exchanges once more and repeats once; a second 401 is a retry) and dropped when the call ends; then the route's answer, verified first (below), and read strictly (`{url, certificatePin, expiresInSecs}`, at most 64 KiB, no unknown member) and the object URL's rule, as the part-URL answer is (`uploader::routes`); then `uploader::http::Client::get`; then the digest check and the rename.
- **The GET.** No `Authorization` and no redirect. The body is read only for a 200 with exactly one canonical `Content-Length` (digits only, no leading zero, no `Transfer-Encoding`) of at most the kind's bound: a document or a plan at most 16 MiB (`shared_proto::MAX_DOCUMENT_BYTES`, which the document-store route shares), an artifact at most 4 GiB. It is written on a blocking thread through a bounded channel into a temporary file while it is hashed, so memory does not depend on its size. The clock is the 30-second no-progress one; there is no total. A body cut short fails the attempt, and bytes past the declared length are never read. A completed write counts as progress as a byte on the socket does, so a slow disk that keeps taking bytes is not a stalled connection; a write that blocks for 30 seconds is. There is no minimum rate: a slow download that keeps moving is bounded only by the caller (ADR-497).
- **The cache** (`fetch::store`, the **Object cache** of the glossary). `<state>/objects/documents/<hex>`, `<state>/objects/artifacts/<hex>`, `<state>/objects/plans/<hex>` and `<state>/objects/tmp/<random>`, all owner-only (the directories 0700 on Unix, the temporary files 0600). `ObjectStore::open` takes the directory lock `objects.lock` (a second process is refused, `InUse`) and then sweeps `tmp/`, so a live download is never swept; an entry the sweep cannot remove is warned about once and the sweep goes on. A dropped download's file is deleted, retried briefly on a thread of its own where the writer still holds it. A matching download is synced, renamed to its digest and the directory is synced; a file is never written in place. Every load opens the name without following a link (and without blocking on a pipe) and judges the kind on the opened file, then hashes it against the expected digest (a document's bytes are read within the bound; an artifact is hashed in chunks and its path returned, which its reader hashes again) and deletes one that differs or is over the bound, warning once per kind and fetching again. A name that is not a regular file (a directory, a link) or a file that cannot be read is a local failure and nothing is deleted. Nothing evicts the cache.
- **The server's proof (ADR-504).** The request carries a fresh `Ngr-Nonce`; the GET to the object port carries none. The 200 and every status that would end the fetch (400, 404, 413, 500, another 4xx, a status the route never gives) are verified with the shared verifier before any of the body is read, so the client reads those answers' bodies up to 64 KiB (a body over it, or cut, is not proved). A proved 200 goes on to the host rule and the GET; a proved refusal is `Refused` and ends the fetch. An answer that is not proved is `Unproven`: nothing is fetched, no temporary file is made, the mismatch streak is untouched, the token is dropped, and the retry waits the 60-second cap. A 401 and the statuses retried (3xx, 408, 429, 502, 503, 504) are classed by status and not checked.
- **Classes.** Each attempt ends in `Fetched` or one `FetchError`: `Retry` (no answer, a cut, no progress, a 3xx, 408, 429, 502, 503 or 504 from the route, a URL that breaks the host rule, a refused connect, a refused TLS handshake with the object server (`object-tls-certificate`, `object-tls-signature` or `object-tls-handshake`: nothing is stored), a GET status that is not 200 with a new URL asked for next time, and a `Retry-After` kept only for 429 and 503, and a failed exchange), `ExchangeCapped` (the exchange gave no token and the back-off goes to its cap as the uploader's does: 403 or 429 from the session route, or a session 200 the server did not prove; class word `retry`, never a refusal), `Unproven` (class word `unproven`; the route's answer was not proved), `Refused` (the server proved a 400, 404, 413, 500, another 4xx or an answer the route does not promise, a 200 whose pin is missing or malformed included; a 200 with no usable length), `Local` (the disk, a bad cached name), `Mismatch` (the full body's digest differs from the instruction's hash; the temporary file is deleted and one more attempt is allowed) and `MismatchTwice` (the second in a row for the object: it fails until the agent restarts), and `NotNamed`. All of `Retry`, `ExchangeCapped`, `Unproven` and `Mismatch` may be retried, so attempts that run out report the last of them, never a refusal (`debug fetch` exits 3). The library classes; the caller bounds the retries.
- **Logging.** The loop writes the kind, the class, a fixed word and the HTTP status, never a URL, a token, a digest or a body (`operational-log.md`).

### Debug commands

A debug build has two commands more, `ngr-agent debug enqueue` and `ngr-agent debug fetch`; a release build compiles neither, and its parser reports `unknown command` (a test of the release build checks both).

`ngr-agent debug enqueue --mode <device|user> --job <uuid> --generation <n> --kind <result|commLog> --file <file>` puts one object into the agent's upload ledger (design 13.4, ADR-493 item 10) and prints `{"seq": <n>}`. For `result` the file's bytes are the result, which the ledger copies; for `commLog` the file stays where it is and its whole current length and SHA-256 are enqueued, its path made absolute. The command reads the installation file and the registration record (for the agent ID), needs no key and no connection, and takes the ledger's lock, so it cannot run while `connect` or another `debug enqueue` has the ledger (exit 3, `InUse`): the test enqueues first and starts `connect` after, or between two runs of it. The command refuses, with exit 1 and before it touches the ledger, a job ID that is not a canonical UUID and a generation of 0 (such an entry would be passed over at every pass), and a result file over the ledger's 64 MiB bound is refused from its length, before it is read. The file is read, or a log hashed, before the ledger is opened, so the lock is held for the enqueue alone. Exit status: 0 enqueued (the same object again answers its entry's number); 1 it cannot as asked (the above, no registration or a record for another server, another object of the same job, generation and kind, a file the ledger refuses or that cannot be read, a corrupt ledger); 2 a usage error (an unknown or repeated option, a missing one; `--file` may be any path, the others are text); 3 it may work later (the ledger is open in another process, the state directory, a read or a write is unusable). A `commLog` enqueued this way is refused by the server at begin (404, which the uploader passes over) until a request row exists for this agent, job and generation (ADR-508); the end-to-end test seeds one. The end-to-end test is the server's `tests/postgres/agent_upload.rs`.

`ngr-agent debug fetch --mode <device|user> --instruction <file> --kind <document|artifact> --sha256 <hex> [--attempts <n>]`, for the end-to-end tests (design 13.4); a release build does not compile it, and its parser reports `unknown command`. `--instruction` is a file holding one signed instruction envelope as the server delivered it. The command reads the installation file as every command does, reads the registration record without the control channel's locks (the cache has its own lock), verifies the envelope against the record's instruction key and the agent's ID, loads the key, opens the cache and runs `fetch_retrying` (`--attempts` defaults to 4). It prints `{"path": ..., "length": ...}` of the cached file on stdout. Exit status: 0 fetched; 1 it cannot as asked (not registered, an envelope that does not verify, a digest the instruction does not name, a refusal, a digest that did not match twice, a key just created); 2 a usage error; 3 it may work later (retries ran out, an exchange refused for a revoked agent, an answer the server did not prove, the disk, the cache locked, the key store).

### Network faults

A debug build cuts and slows its own connections for the network-fault tests (design 13.4,
ADR-522). When `NGR_AGENT_NET_FAULT_FILE` names a file, every connection the dial seam opens
(`control::dial::LoopbackPorts`: the control channel, the downloads and the uploads, not
registration) obeys it. Each line is `<port> cut`, `<port> delay <milliseconds>`, or the same with
`*` for every port; blank lines and `#` comments are skipped, and a line that does not parse is
ignored with a `warn`. A missing or empty file means no fault. A cut refuses each new connect to
the port (`ConnectionRefused`) and fails the next read, write or flush of an open connection with
`ConnectionReset`; that connection stays failed after the cut is lifted. A delay holds back each
read and each write by its length; the longest delay for a port counts, and a cut wins. A
connection rereads the file at most every 20 ms, on its own I/O, an operation that waits (on the
peer or out a delay) is woken every 20 ms to look again, so a cut reaches an idle connection and a
changed delay a waiting operation, and each connect reads it. A delay counts from when the
operation began waiting, against the delay the file names now. A
release build has neither the variable nor the code.

## The job intake

`agent::intake` is what a verified instruction becomes (design 5.3, 5.6, 8.2.6; ADR-511). `JobIntake` is the `control::Intake` the `connect` command gives the session, and `intake::start(Parts)` returns it with a `Handle` (`stop()`, `stopped()`; dropping the handle stops the task). `Parts` holds the seams (the jobs held at the start and what judges them again are `Parts::resume`, "Resuming held jobs" below): `Objects` (the `Fetcher` in production), a `VciLookup` (`RegisteredVcis`, which gives the `workers` directory next to the executable and the lock directory `vci_shell::resolve_lock_dir` returned, the installation file's `lock_dir` or `locks` in the mode's state directory, "Job guards"), the journal directory's source (`journal::dir_source(mode)`), the shared outbox and upload ledger, the issue-time mark and clock, and the outcome record.

- **The queue.** `take` only stores the instruction and returns; it is an error only once the task has ended. When the channel has appended the job's `received` event it calls `received`, which moves the job to the end of the ready queue. One task serves the ready queue one job at a time, in that order, across the session's connections: a connection that ends neither ends nor repeats a job, and a job is served only after its `received` event, so no state of a job precedes it in the outbox. The queue has no bound.
- **The order of a job's checks** (ADR-511 item 2); the first that fails decides.
  1. The start deadline, judged by `IssueMark::judge` as the channel judges it, when the job leaves the queue: a job past it ends `expired` and the next is served.
  2. The shape: a job whose confirmation level is `twoPerson` is `failed` with `instructionRejected`, since the agent cannot take a second person's approval (design 6.3, ADR-564). A kind other than identification names exactly one document; an identification instruction has a plan hash. A failure is `failed` with `instructionRejected`, before any fetch.
  3. The fetch: `Objects::fetch_all` with three attempts. A refusal the server proved (`FetchError::Refused`) is `instructionRejected` at once; `Local`, `Task` and `NotNamed` are `preconditionFailed` with `internal`; every other class (`Retry`, `ExchangeCapped`, `Unproven`, `Mismatch` and `MismatchTwice`) is the server unavailable: the intake waits 60 seconds (`UNAVAILABLE_WAIT`) and fetches again, until the start deadline passes, which ends the job `expired`. The deadline is looked at every second, so it also cuts a fetch in flight and the wait.
  4. The documents: each named hash is read with `Objects::read_document` and nowhere else, so a cached document the instruction does not name is never used, built into a `JobDocument`, and the set of their `JobDocument::sha256` values must equal the named set (otherwise `preconditionFailed` with `internal`). A document that does not load is `preconditionFailed` with `jobRefused`. The artifact the instruction names is read from the fetched object of its kind. An identification job's plan and the documents it lists are then read with `Objects::read_plan`, waited for and refused as a document is (ADR-600).
  5. The kind against the document: a job of the kind `actuatorTest` whose program is not marked an actuator test (`Program.actuator_test`), and a job of another kind whose program is, are `instructionRejected` (ADR-576); the identification path runs no document's program and makes no such comparison. Then an `acquire`, `monitorSession` or `monitorCapture` job whose program `writes` is `instructionRejected`, before `check_job`. An identification plan is loaded with the verified instruction (`load_plan`), so a plan whose SHA-256 is not the plan hash is `instructionRejected` before any link; another refusal of the plan or of `check_plan` is `jobRefused`. Then `check_job` with the build's ceiling: its refusal is mapped as the run's own would be (`job_report::outcome` on a first run, ADR-475).
  6. The VCI: `VciLookup::find` (a VCI no definition names, one both APIs name, a lookup that fails: `preconditionFailed` with `linkNotOpened`), then `run_on_vci` ("The VCI shell" below) with a cancel flag. A worker that does not launch is `linkNotOpened` too; a lock that cannot be taken is `internal`.
- **The refusals.** An `instructionRejected` has no detail: which check refused is written to the operational log only. Every other failure before the run has a fixed detail, and its cause is in the log (as `external`, escaped).
- **The wait for on-site approval** (`intake::approval`, design 6.3, ADR-564). After the checks and before the VCI lookup, a job whose level is `onSiteApproval` or whose kind is `actuatorTest` and that has no decision on record ends this dequeue as `Ending::AwaitingApproval`: it goes to the waiting set, keyed by job ID, with its envelope and start deadline; nothing is reported or recorded, and the queue goes on. `JobIntake::decide(job, token)` takes the decision the token names, approve or refuse (ADR-580): the token opens with `shared_crypto::approval::open` under the record's instruction key and reads with `ApprovalToken::decode` (else `DecideError::BadToken`); `ApprovalToken::check` judges it for this agent and job, the registered owner on the personal presets, at `IssueMark::now` (else `Refused`); then, under the waiting set's lock, the job waits, no other decision of it is being taken and its deadline has not passed (else `NotWaiting`, whose cause is logged), and the agent is not stopping (else `Unavailable`). The decision is then written with the lock released, while the job keeps its place in the set, where nothing else takes it; a write that fails leaves it waiting (`Unavailable`). A task that fails is `DecideError::Uncertain`: the decision may or may not stand. The work runs on a task of its own, so a caller that goes away does not interrupt it. The `onSiteDecision` event is then appended and the job queued as a held entry, so "Resuming held jobs" checks it again; a refused one ends `cancelled` there. While the intake is idle it looks at the waiting set every second and queues a job whose deadline has passed, which then ends `expired`; a job of a later generation removes the waiting one as it is taken. A job that has begun and has no decision on record does not wait: it ends by its journal's standing with `internal`.
- **The on-site approval listener** (`intake::listener`, design 5.7.1, ADR-579). `ngr-agent connect` starts it beside the intake (a hardware check's session does not), on `127.0.0.1` at the registered port, independent of the control connection; it ends with the intake. It looks every 250 ms whether a job waits: one in the waiting set, before its start deadline and with no cancel noted. While one does it is bound, and it closes when none does; a port that cannot be bound is warned about once and tried again every 3 seconds (`BIND_RETRY`). One connection carries one request, at most 16 are served at once (another is closed unanswered), and a request's head and body each have 10 seconds. A request is judged in this order: the body (over 8 KiB is 413), `ngr_local_guard::decide` with the listener's port, the record's server origin and `Origin` required, the route `POST /v1/jobs/{jobId}/on-site-decision` (404; `OPTIONS` answers the preflight; another method 405), `Ngr-Request: 1` (403), the JSON body `{"token"}` with no other field (400; the token names the decision, ADR-580), then `JobIntake::decide`. The answers are 204, 409 `NOT_WAITING` (also a job ID that is no canonical UUID), 403 `TOKEN_EXPIRED` (`ApprovalRefusal::Expired`), 403 `TOKEN_REFUSED` (any other refusal, a token that does not open, read or decode from base64), 503 `UNAVAILABLE` (`Unavailable`) and 500 (`Uncertain`). The log has the job ID and the status, never the token or the body.
- **The decisions file** (`agent::on_site_decisions`, `<state>/registration/<agent-id>.on-site-decisions.v1`, lock `on-site-decisions.lock`): the frame layout of `agent::frame_file`, magic `NGRODEC\0`, two records: `Decided` (job, generation, approved, the token's operator, the device's time) and `Reported` (job, generation). The first decision of a job and generation stands. `Decided` is synced before the event is appended and `Reported` follows the append, so a decision with no `Reported` is appended at the next start and while the intake is idle; a crash between the two appends the event once more. A write that fails closes the file to writes; while idle the intake opens it again (with the other owed retries), as the next decision does, and a decision found there stands: its job is queued and its event is owed. An open that fails is `connect`'s exit 1 for a file that does not read back and exit 3 otherwise, as the ledger's.
- **The run.** A program job is `run_program_journaled` with the journal under `journal_dir(mode)`, the job's key, its VIN and the instruction's intended software version (the artifact's, ADR-534; none for a job without an artifact), which a first run records and a resume compares with the journal's; its communication log is the journal's, beside it. An identification job is `run_identification` with `CommLogSetup::for_run_key` in the same directory. The run is a task of its own, watched by the intake. `running` is appended when the run's first-step hook lets the job begin (a send on a channel), at every run that begins, a resume included. The hook (`runner::FirstStep`) returns `Begin::Go`, `Begin::Expired` or `Begin::Cancelled` (the operator's cancel, looked at first), and it judges the deadline in two steps. It judges the start deadline itself, with the issue-time mark and the clock the intake already holds in memory (no I/O on the job thread), and cuts the `StartGate` when the deadline has passed, so a deadline that passes between two of the watching task's one-second polls still expires the job. Otherwise it moves the gate out of its waiting state by a compare-and-swap. The watching task's deadline poll cuts the same gate, and each of them moves the gate out of its waiting state by a compare-and-swap, so exactly one of them wins. Until the job begins the start deadline cuts the gate and sets the shell's cancel flag, which ends the wait for the locks, or the launch, as `expired`; a job whose deadline has passed, or whose gate was cut, after the launch is refused at its first step with `JobError::StartDeadlinePassed`, sends nothing (an identification run closes its first link), and `job_report` maps it to `expired` with no failure code and no detail. The journaled run creates its journal before the hook, and a journal with no step counts as a plain start, so the job stands clean. Once the job has begun the deadline no longer concerns it. A run's end is `job_report::outcome` with the journal's standing read after it (an identification run has none and is `Clean`); `Open` and `None` report nothing terminal and the queue goes on.
- **The operator's cancel** (`intake::cancel`, design 5.6, ADR-568). The channel hands a `cancelCommand` to `Intake::cancel`, which returns at once. `JobIntake` ignores a job ID that is not a canonical UUID, then looks up the ledger's highest generation and the outcome record: a job that is not held is ignored. Otherwise the job's generation goes into the queue's map of cancels (a `watch` channel, so that a wait can end on it; memory only, removed when the job ends or is dropped, or a later generation is taken), a job still waiting for its `received` event is made ready as a held entry, whose checks append that event first, a waiting job is moved from the waiting set to the queue (`Approvals::wake_due`), and the serving task takes cancelled entries before others (`Queue::next_ready`). A repeated cancel does the same, so a job given back to the waiting set after a failed write is queued. `decide` refuses (`NotWaiting`) a job whose cancel is noted, under the waiting set's lock. What ends the job is the serving task: `Worker::interrupted` ends the fetch, document and unavailable waits; the dequeue and the check after `refine` end a job before the VCI (`RunMode::ended_by_cancel`, which for a begun journal that only the program reads waits for the program to load, as it does for one with no section record that holds a completed step's state, `restart::section_open_without_program`), and the attempt bound yields to it; `supervise` sets the shell's cancel flag and the job's own, before the run is spawned when the cancel is already in, with no bound on how long the run then takes; the run's first-step hook answers `Begin::Cancelled` for a cancelled job, so that one noted after the locks are held does not begin and reports no `running`, whatever its start deadline says; and a cancel ends the 60-second wait of a job queued again, unless it came before that job ended open. A cancel of a job that was interrupted with a section pass open ends nothing here: it is held ("A cancel with a pass open" above), and the attempt bound is judged after `refine` where only the program could tell (`Worker::held_past_bound`). A run that ends `Cancelled` with a journal a resume would go on from is `job_report::cancelled_over_resumable`: `cancelled`, or `needsOnSiteRecovery` where the journal had reached a flash plan and does not show the rewrite as completed (`JournalStanding::Resumable { flash_unfinished }`, from `restart::flash_unfinished`: `reached_flash_plan` and not `completed_pass_interrupted`, ADR-609). A run that began and ended `Cancelled` also ends this way, through `JournalStanding::ended_by_run_cancel`, when its standing is on site for `NotResumable` or `UnconfirmedRequest`: `cancelled`, or `needsOnSiteRecovery` if a flash rewrite was left unfinished (ADR-569, ADR-609). A run that took a cancel with a pass left open all the same ends `needsOnSiteRecovery` instead of `cancelled` (`job_report::cancel_end`, ADR-608). A stop wins: `finish` reports nothing but `completed` while the agent stops.
- **The stop.** `Handle::stop` sets the shell's cancel flag, the job's own (`Job::with_cancel`, the `cancel` of `run_identification`) and the job's stop flag (`Job::with_stop`, which a held operator's cancel does not hold, ADR-610), and keeps awaiting the run for `RUN_STOP_BOUND` (20 seconds: the wait for a job's end on the link, 10, the worker's stop, 5, and 5 of margin), so the job ends at its next interruptible point, its worker is stopped and its locks are released; a run that does not end in time is dropped, with a warning, and its job stays open. `connect` waits for the task at most `STOP_BOUND` (30 seconds). A run that is giving back what it holds ("Controls and routines a run holds") is waited for longer by both: until the cleanup's deadline and then that bound again. The deadline, set before the first return at a control's time limit and again when the cleanup begins (the later end stays), allows each of the `max_link_reopens` reopens its whole `vci_return_wait`, and each request (one per held item and the VIN reads) `1 + max_primitive_repeats` sends of the link's send-receive ceiling (`controls::allowance`). A service manager's own stop limit (systemd's `TimeoutStopSec`, the Windows service's timeouts) is not extended and may still end the process first. While it stops, nothing terminal is reported and nothing is recorded, so the job stays open for the resume, except a run that ended `Ok` (also one that ended while the stop was being carried out): its `completed` is reported and recorded and its result enqueued. The start deadline cuts the gate and sets only the shell's flag, so it ends a job that has not yet begun (waiting for its locks, launching its worker, or opening its link or journal before the first step) and no job past its first step. A job taken after the task ended is an `IntakeError`.
- **The result.** Only a run that ended `Ok` enqueues a result in the upload ledger: the final VM state as JSON (`result_json::vm_state_json`, which `ngr-agent run` prints too) or the identification report. A run that ended another way enqueues none. The communication log is not enqueued by the intake: it is uploaded on an operator's request ("Log requests" above).
- **The outcome record** (`agent::outcome_record`, `<state>/registration/<agent-id>.outcomes.v1`, beside the received-jobs ledger in the frame layout of `agent::frame_file`, which both share) holds two records, in the order written: `ended` (job, generation and the terminal state) and `reported`. The order of an end is the result's enqueue, the `ended` record synced, the append to the outbox, then `reported`. At its start, and every minute while idle with one owed, the intake appends the ends that have no `reported`, so an end is appended at least once and, after a crash between the two records, one more time at most. A failed enqueue, record or append is logged and does not stop the others: the state is reported all the same. An end appended in this start is not appended again whatever becomes of its `reported` record; an end that is neither recorded nor appended is kept in memory and tried again, and is lost only if the agent ends first (logged at `error`). A file that does not read back is corrupt and never repaired, and a poisoned record is opened again before its next write.

### Resuming held jobs

A job is held when the ledger's record of its highest generation has no `ended` in the outcome record (design 5.3, 5.6; ADR-513). `connect` opens the outcome record, then the ledger with `ReceivedJobs::open_held`, then the attempt file, and gives the intake `Parts::resume`: a `Resume` with the held jobs in the ledger's order, the ledger, the `ResumeAttempts`, the decisions file ("The job intake" above) and a `Trust` (the registration record's instruction key, agent ID, owner ID and preset). `intake::start` queues the held jobs first, as entries of their own, so they are served before any job the channel takes later, one job at a time like the others.

- **At the dequeue** (`intake::resume`, the order of ADR-513 item 3), the first check that refuses decides. (1) The ledger's highest generation of the job is still the held one and the outcome record has no end for it; otherwise the entry is dropped (`Ending::Dropped`: no event, no record). A job refused at the vehicle then ends `cancelled`, with no further check (ADR-564). (2) `instruction::open` verifies the recorded envelope with the record's key and agent ID, and the verified job ID and generation equal the record's. (3) The mark is raised to the instruction's issue time and synced when behind. (4) `operator_policy` accepts the operator, as the channel's gate does. (5) The journal is read without the program (the code reads it before (2), read-only, so that every refusal can end by its standing; the order of the outcomes is the same). (6) The start deadline is judged where the program would start from its first instruction: for a job that has not begun, or whose journal is clean without the program. A begun journal that only the program can read is read with it once it has loaded (`Worker::refine`, after the intake's checks and before the run); one the program reads as clean is a plain start and is judged then, `expired` when the deadline has passed, and any other standing is not judged. A clean journal with no section record that holds a completed step's state is read with the program too, for where the run was interrupted, and is judged then. With a section pass open ("Section passes" above), a passed deadline ends the job `needsOnSiteRecovery` instead of `expired`. (7) The attempt bound. (8) `received` is appended again (`Kind::Received`) when the job has not begun. (9) The attempt is recorded and synced. Then `handle` makes the intake's own checks and the run. A dequeue that ends with the job in the waiting set for on-site approval takes its attempt back with a further record (the fields of an attempt followed by one marker byte), so restarts do not end a job nobody has decided; an attempt that could not be taken back is logged and stays counted.
- **An interrupted actuator test** (ADR-576, ADR-606): a held job of the kind `actuatorTest` whose journal says its run began is never run again. It is decided once its envelope has verified, before the operator check, the start deadline, the attempt bound and an operator's cancel. A journal with an open control entry goes on to its run, which is only the cleanup ("Controls and routines a run holds"). A journal that holds a verdict and nothing open ends the job with that verdict. A journal that cannot be read ends it `needsOnSiteRecovery` with the detail that outputs may still be under tester control, its reason going to the log only. Any other journal ends it `failed` with `interruptedOutputsReturned` and the detail that it held no outputs, with nothing fetched and no link opened. A live run of one that began gives back what it holds when the run ends (design 8.2.5) and then, where it would end other than `completed` (a host, VM or link error), ends `failed` with `interruptedOutputsReturned`, or `needsOnSiteRecovery` with `ControlsNotReturned` when something stayed held (`Worker::supervise`, `Watched::actuator_test`); an operator's cancel with a section pass left open ends it `interruptedOutputsReturned` too (ADR-608); a panic of the run task ends it `needsOnSiteRecovery` with the interrupted-test detail, unless its journal holds a verdict or something held ("Section passes" above). The procedure's own failure, an identity mismatch, a decision the journal holds and an operator's cancel that ends it `cancelled` keep their ends; an end that leaves the job open is left open and ends at the next dequeue.
- **A cleanup run** (`RunMode::cleans_up`, ADR-606): an operator's cancel sets neither flag and its first-step hook does not answer `Cancelled`; an end of its own is not turned into the actuator test's interrupted end, and a panic of its run task leaves the job open.
- **The journal without the program** (`JournalStanding::without_program`): a decision the journal holds (`restart::decided`) is its standing at once; a journal that holds an open control entry is `CleanUp`; one on which a cleanup pass began, with nothing open and no verdict, is `GivenBack`; a journal that cannot be read back is `OnSite` with `UnreadableJournal`; a missing journal, or one that holds no completed step, intent, transfer, request, held control or completion (`JournalState::holds_progress`), is `Clean`; any other is not known. A journal directory that cannot be resolved, like a journal read that fails for an I/O reason, says nothing of whether the job began: either leaves the job open and records an attempt against the last baseline recorded for the job (`ResumeAttempts::last_baseline`, `None` when there is none); the sixth such start ends the job `needsOnSiteRecovery`, so a journal that never reads does not hold it for ever. The job is held again at the next start. `JournalState::begun` is true for a run start or any such progress; `resume_total` is the baseline an attempt counts against, `None` with no journal.
- **How a refusal ends** (`job_report::ended_by_standing`): not begun, `preconditionFailed` with the code; begun and `Clean`, `failed` with it, or `needsOnSiteRecovery` where a section pass is open (ADR-607); a decided or unreadable journal, its own ending; anything else, `needsOnSiteRecovery` with a fixed detail. The codes are `instructionNoLongerVerifies`, `operatorNotAllowed` and, for the attempt bound, `internal`; the details of the first three are empty.
- **The run's mode** (`RunMode`): a job whose journal exists is run with `resume_program_journaled`, any other with `run_program_journaled`; a job that has not begun is a first run for the mapping of its end (`job_report::outcome`, `JournalStanding::read`, `check_job`'s ending), whatever the files hold. The start deadline (`RunMode::deadline`) is `Some` for a job that has not begun and for a begun one whose standing is clean (once the program has loaded, where a journal with no section record holds a completed step's state), and `None` otherwise: the checks, the waits and the first-step hook then never expire the job. Both entry points take the first-step hook, so `running` is appended at every run that begins; `resume_program_journaled` calls it before the restart's own checks, so `running` is sent when a resumed run begins, before the restart order's identity checks. A resume that those checks refuse has sent `running` and then its ending, with nothing sent to the ECU. The held job's span has its `external` (VCI) field filled in once the instruction verifies, as a channel job's has it from the start.
- **Failures before the run** are `Ending::Transient` or permanent. A transient one (a fetch that failed locally, an artifact missing or unreadable in the cache, a log directory that is unusable, definitions that cannot be read, a worker that does not launch, the locks) ends a job that has not begun as before and leaves a begun job open. A permanent one (the instruction's shape, a refused object, a document or plan that does not load, a held set that differs, the kind against the document, `check_job`, an unknown or ambiguous VCI) ends a begun job by the standing with its own code (`RunMode::pre_run`), which first logs the replaced failure's code and detail at `warn` (the `check_job` error's cause is logged where it is found). A begun job whose run fails before its first step began (the run's own link or journal did not open; the start deadline, and a refusal every resume would meet again such as a declared link the worker refuses, aside) is a transient failure too: the cause is logged at `warn` and the job stays open.
- **The attempt file** (`agent::resume_attempts`, `<state>/registration/<agent-id>.resume-attempts.v1`, lock `resume-attempts.lock`): the frame layout of `agent::frame_file`, magic `NGRRATT\0`, one record per attempt (a number from 0, the job ID, the generation and the baseline: `None` with no journal, else the journal's resume total). `ResumeAttempts::count(job, generation, baseline)` is the number of trailing records of that job that carry the baseline; progress is another baseline, and nothing is reset or removed. The record is written and synced before the run starts, so a job that crashes the agent is counted; a job with five such records for its baseline ends at its next dequeue (`MAX_ATTEMPTS`). A write that fails poisons the file as the ledger's does and is opened again before the next record; a job whose attempt cannot be recorded stays open. An open that fails is `connect`'s exit 1 for a file that does not read back and exit 3 otherwise, as the ledger's.
- **What stays open, and the re-queue** (ADR-513 items 13 and 15): a stop, an I/O error, a mark, `received` or an attempt that could not be written, a failure a later attempt may not meet, a run that ended open and the bound of the lock wait end the job `Ending::Open` (or `OpenBeforeLock`). `Worker::serve`, the one place an ending is handled, queues such a job again 60 seconds later (`REQUEUE_DELAY`) with `requeue_later`: a task of its own sleeps and then pushes an `Entry::Held` to the end of the queue, so the queue is not blocked; a stop cancels the sleep, and a queue that is closed takes nothing. A job the channel took comes back as `Entry::Held` too, built by `held_of` (only when the job is queued again) from its verified instruction's envelope, which the ledger recorded before the hand-over, so every re-queued job goes through the resume pass at its next dequeue (still held, verify, mark, acceptance, probe, deadline, bound, attempt). `Ending::Dropped` is not queued again, and neither is an ending while the agent stops: the job is held again at the next start.
- **The bounded waits** apply to a job whose `RunMode::deadline` is `None`: `wait_unavailable` ends such a job open instead of waiting 60 seconds (one `fetch_all` round, and one `read_document` round per document), and `supervise` cuts the start gate and cancels the shell's wait when 60 seconds (`Worker::lock_wait`, `LOCK_WAIT`) pass before the locks are held and the worker is launched (`Watched::locked`, set once the worker is up), so the bound covers the launch after the guards are taken too; the run then ends open, and the job is queued again. A job whose deadline is judged keeps its waits until the deadline.
- **The attempt of a re-queue**: only the waits above end `OpenBeforeLock` (the fetch or document round that ended on an unavailable server, and the bound of the wait for the locks and the launch). A held entry that ends so keeps its attempt record for the job's next dequeue in this process (`Worker::reusable`, set and cleared by `serve` after each dequeue), which writes none; a job's `received` is appended once per process (`Worker::received_sent`), and a restart appends it again. The first run of a job the channel took has no record, so its re-queue writes one. Every other open ending (a transient failure before the run such as a local fetch failure, an artifact missing, an unusable journal or log directory or unreadable definitions, a failure before the first step, a run that began and ended open) is counted at the next dequeue, so a job that never makes progress ends at the bound of five. A job whose locks another job holds loops every 120 seconds (the 60-second wait and the 60-second delay) without being counted (ADR-513 Consequences).

## Reporting a run's end

`agent::job_report::outcome` maps a run's `Result<VmState, JobError>`, whether it was the job's first run and the journal's standing to a `JobOutcome` (design 5.6, ADR-475): `Terminal(JobState)`, `Open` (report no terminal state; the job is resumed as after a crash) or `None` (`JobError::Journal(InUse)` or `AlreadyExists`: another run owns the job, ADR-255). The match on `JobError` has no wildcard arm, so a new variant must be placed, and it reads no worker kind, API or vendor code.

The standing is what the next resume would decide: `JournalStanding::of` calls `restart::classify` on the journal and does not re-derive its rules. `PlainStart` is `Clean`; `OnSiteInterventionRequired(reason)` is `OnSite { reason, reached_flash_plan }`; a decision the journal holds (`Failed`, `Aborted`, `Stopped`, `Completed`) is `Decided`, which carries that verdict; `CleanUp` (an open control entry) is `CleanUp`, which a refusal every resume would repeat ends `needsOnSiteRecovery` with `ControlsNotReturned` and any other error leaves open; a restart or a checkpoint resume is `Resumable`. Two cases are `Clean` without asking `classify`, because nothing can have been sent: no journal on a first run (the run creates it before it sends anything), and `JournalError::InvalidJobId` on any run. On a resume a missing journal is `classify`'s call (a plain start only for a program with no plan, no recovery-required section and no primitive unsafe to repeat). `JournalStanding::read(dir, key, program, first_run)` computes it after the run with `Journal::read`, which takes no lock and does not change the file, so it works while the journal's writer is still open.

With a section pass left open, the end the rules below give is judged again ("Section passes" above, ADR-608).

`Journal(InUse)` and `Journal(AlreadyExists)` are `None` whatever the standing. Next, a `Decided` standing ends the job at once with the journal's verdict, whatever the error other than a journal I/O fault or a poisoned journal (a decision whose sync failed may not be durable, so the job stays open), because a resume's pre-run checks refuse before the journal is read: `Failed` is `Failed` with `Procedure`, the journal's code as the procedure code and its detail (cut as for the run's own failure); `Aborted` is `VinMismatch` for the VIN, `VariantMismatch` for the hardware part number and `Other` for any other kind, the detail naming the kind only; `Stopped` is `Failed` with `ProcedureError` and the `log_text` of the error the stopped run returned (`StepLimit`, `Vm`, `ControlRefused` or `ControlTimeLimit`). Otherwise the procedure's failure, an identity mismatch, a step limit, the two stops for a control and an on-site ending are terminal whatever the standing (the runner journals them); a VM error is too while the standing is `Clean`. For every other error:

- `OnSite { reason, .. }`: `NeedsOnSiteRecovery` at once, whatever the error, its detail the reason's name and plain numeric fields (never the string of `UnreadableJournal`). The exception is a run that began and that an operator's cancel ended, where the reason is `NotResumable` or `UnconfirmedRequest` ("The operator's cancel" above, ADR-569).
- `Resumable`: a refusal that every resume repeats (`Program`, `Vm`, `SeveralTargets`, `Undeclared`, `NoDeclarations`, `Sources`, `Refused`, `NoArtifact`, `ArtifactMismatch`, `SegmentOutsideArtifact`, `ArtifactDiffersFromJournal`, `CommLogMismatch`, `NoCommLogDir`, `CurrentThreadRuntime`, `GuardsMissing`, and `Link` with a declared link the document does not give; a refused link setup is not, as it also carries the worker's answer at the open) is `NeedsOnSiteRecovery` with the error's `log_text`; any other error (`Link` otherwise, `Host`, `IdentityRead`, `IdentityUnreadable`, `NoReprogrammingSlot`, `VehicleLock`, `LinkUnconfirmed`, `Journal`, `Panicked`, `Cancelled`, `Unanswerable`) is `Open`.
- `Clean`: a first run's refusal (`Program`, `SeveralTargets`, `Undeclared`, `NoDeclarations`, `Sources`, `Refused`, `NoArtifact`, `ArtifactMismatch`, `SegmentOutsideArtifact`, `ArtifactDiffersFromJournal`), `Link` and `LinkUnconfirmed`, and the agent's own configuration faults (`NoReprogrammingSlot`, `CurrentThreadRuntime`, `CommLogMismatch`, `NoCommLogDir`, `GuardsMissing`) are `PreconditionFailed` with `jobRefused`, `linkNotOpened`, `deviceLocked` and `internal`; on a resume they are `Failed` with the same codes, except `Link`, which is `exchangeFailed`. `Panicked` and a journal fault can happen mid-run, so they are `Failed` with `internal` on a first run too. `Host`, `IdentityRead`, `IdentityUnreadable` and `VehicleLock` are `Failed` with `exchangeFailed` and `Unanswerable` with `other`.

A detail is `LogSafe::log_text` cut to 1024 bytes and left out of the event when empty; `log_text` carries no operating-system text (the I/O error of a journal or a guard lock shows its kind only), no document text (`Sources`, a declared link), no job ID and no reason string of an unreadable journal or an invalid entry state; that text is in `log_external`. An on-site reason is written as its name and plain numeric fields by hand (strings, the supply voltage and the nested teardown outcomes stay out). `on_job_thread` ends a job as `Cancelled` when the runtime shuts down before its thread starts, so the intake sends nothing terminal while the agent shuts down, except a run that ended `Ok` ("The job intake" below).

## Log requests

The `agent` library's `log_upload` module answers the control channel's `logUploadCommand` (design 5.2, 8.11, ADR-508 items 4 and 5). The control loop hands each command, with its job ID and generation, to the `LogUploads` seam (`control::Collaborators::log_uploads`; `LogUploader` in `ngr-agent connect`, `NoLogUploads` where nothing is connected) and runs the returned future as a task beside its reads and heartbeats, so a large log being hashed delays neither. At most four run at once, a command past that waits its turn (up to 32 wait; the rest are dropped and the server asks again), a command for a job and generation that is already running or waiting is dropped, and the loop writes the `logUploadAnswer` when a task is done. A task that fails (the ledger or the file system) sends no answer, and when the connection ends the tasks are aborted and a flag is set that the blocking read looks at before each 64 KiB chunk, so a read that was running stops, frees the writer lock and enqueues nothing (the next connection's command is the retry and does not meet `busy`). A failed task sends no answer and is logged once per `hello` (class `log-upload`); the server's next command is the retry. A command counts as a received frame for the idle deadline; its answer does not.

`LogUploader` answers in this order. (1) `unknownJob` unless the job ID is a canonical UUID and the received-jobs ledger's highest generation for it is the one asked for, so an earlier generation is as unknown as a job never taken. (2) `queued` when the upload ledger has an entry for the job, generation and a communication log, whatever bytes it covers, without reading the file or trying the lock. (3) On a blocking task, `comm_log::digest_for_upload` first answers `noLog` for a log file that does not exist (before the lock is touched, so no lock file is made), takes the log's writer lock once (`busy` when a run holds it), finds the last line end by reading back from the end of the file (a torn last line is not part of the entry), answers `noLog` when there is none, `tooLarge` when it is over the ledger's 4 GiB bound (a `LogUploader` built in a test may lower it), and otherwise hashes the file up to that offset with the lock held. (4) The entry is enqueued with the log's path, which `comm_log::comm_log_path` builds in the journal directory of the agent's mode (`journal_dir(mode)`, resolved at each command) and which the log's writer uses too, and `queued` is the answer once the entry is durable. A run that reopens the log cuts it only after its last line end and appends, so the bytes an entry covers do not change. A ledger that refuses the entry as `Conflict` (another command queued the log first) is `queued`.

The job intake writes every server job's log at that path: a program job's log goes beside its journal under the same key, and an identification job's log is made with `CommLogSetup::for_run_key` in the same directory. A job that never reached its run (a refusal, a fetch that never came) has no log and answers `noLog`.

## Communication log

The communication log (design 8.11, ADR-346) records a job's exchanges for a reader who must
tell a vehicle fault from a fault of the diagnostic system. `agent::comm_log` writes it
(ADR-347):

- **File.** `{job id}.g{generation}.commlog.jsonl`, one JSON object per line, beside the job's
  journal, under a writer lock of its own (`{job id}.g{generation}.commlog.lock`). Every run of
  the job and generation appends to the same file. The journaled entry points log under their
  journal's directory and key; `run_program` logs when the job carries a setup
  (`Job::with_comm_log`), and a journaled job whose setup names another directory or key ends in
  `JobError::CommLogMismatch` before anything opens. A procedure that logs with `diag.log` always
  has a log, since its messages go nowhere else (ADR-348 item 6): a `run_program` job without a
  setup gets one of its own (`CommLogSetup::for_run`) in the agent's communication-log directory
  (`Job::with_comm_log_dir`), and without that directory it ends in `JobError::NoCommLogDir`
  before anything opens.
- **Lines.** Every line has the next `seq` and an `event`. A new log starts with the `header`
  (seq 0: the job's ID, generation, kind (`procedure` or `identification`; whether the job writes
  is in `job_start`), the document SHA-256 of a procedure or the plan SHA-256 of an
  identification job (ADR-398), the target VIN when the job names
  one, the ECU variant, the agent and IR schema versions, and a reading of the agent's clocks).
  Each run writes `job_start` (the agent's version, `run`: `first`, `resume`, or `plain_start`
  for a resume that finds no journal, and whether the job writes) and, when it ends,
  `job_end` with the outcome (`ok` or the `JobError` variant's name). A reopen writes
  `agent_clock` first, a new reading that starts a new agent epoch. Right after the link opens,
  before anything is sent on it, the run writes `vci_connected`, then `link_opened`.
  `vci_connected` names the API (`dpdu` or `j2534_0404`) when the job was told it
  (`Job::with_vci`, which `ngr-agent run` sets from the worker it launched, and the `vci` argument
  of `run_identification`, which `ngr-agent identify` sets the same way), the `unsigned long`
  width of a J2534 worker, and the module's version data, which the link reads with
  `GetVersion` in every build (`null` when the worker gives none):
  - a D-PDU module's vendor, hardware name, serial number and version, firmware name and
    version, and API library name and version;
  - a J2534 worker's firmware, library and API versions only, which is all v04.04 gives.

  Its `drift_bound` (`ppm`) and `clock_margin` (`us`), and `link_opened`'s `timing_margin`
  (`us`), each give the value in force and its `source` (ADR-357): `profile` when the job was
  given it (`Job::with_vci_margins`, which the hardware harness fills from its profile's
  `[vci]` keys; an identification run takes the same margins as a parameter of
  `run_identification`, and `ngr-agent identify` passes none, as `ngr-agent run` does), else, for the drift bound and the clock margin, `default`, the agent's own
  (`VciMargins::DEFAULT_DRIFT_BOUND_PPM` 100 ppm, `DEFAULT_CLOCK_MARGIN_US` 1 ms), which place
  a clock's times, telling a wrap from a step back but never deciding how many wraps a silence
  holds (half a wrap of silence opens an epoch, ADR-383), and never settle a loss: with
  either at its default, `vci_loss_settled` records its comparison and gives `power_kept`
  `unknown` (ADR-378). The agent
  has no timing margin of its own: without one, `timing_margin` is `{"source":"none"}` and the
  link's times are recorded and not judged (`not_judged_reason` `no_margin`, ADR-377).
  A run that loses the VCI writes `vci_loss`, and writes it again, whole, after each further
  exchange the loss ended or caused, syncing each one (ADR-373). When the log holds a loss no
  `vci_loss_settled` names, the next run whose VCI connects reads the VCI's clock once
  (`GetTimestamp`) before `vci_connected`, timing its round trip, and writes `vci_loss_settled`
  right after it. Every reopen starts a new agent epoch, so the agent's clock cannot measure the
  gap since the loss, and `power_kept` is `unknown`. On Linux the machine's boot clock
  (`CLOCK_BOOTTIME`) measures the gap when both runs lie in one boot (the kernel's boot id),
  and the entry records it with the machine's sleep in it and the comparison it gives, for a
  reader to weigh; the log judges nothing from it (ADR-374, ADR-379).
  `link_opened` then gives the link, its endpoint and
  channel, the protocol, baud rate and identifiers, and every ComParam by name with its value
  and `set_by` (`link` for those `agent::link` sets to its own value, `document` for those
  whose value the document gives, declared or the baud rate and a declared timing,
  `library_default` without a value for the timing ComParams design 8.11 lists that neither
  sets). The link sets `CP_RC21Handling` and `CP_RC23Handling` to 0, so the API repeats no
  request on a busy answer, and turns `CP_TransmitIndEnable` and `CP_StartMsgIndEnable` on;
  their entries carry `accepted`, and a library that refuses one opens the link without it.
  `transmit_confirmation` names `transmit_indication` when the library accepted
  `CP_TransmitIndEnable` (the link turns no loopback on). The event gives
  `response_times_judged`, true when the transmit indication is on, and the timing margin in
  force (`timing_margin`, above; none without a profile, so no time is judged, ADR-377).
  `forwards_pendings` is what the worker answered to `CreateComLogicalLink`
  (`Link::forwards_pendings`, ADR-355): `true` for the J2534 worker, `false` for the D-PDU
  worker, `null` from a worker that does not say. The agent takes it from that answer alone, and
  each exchange on the link has `pending_visibility` `forwarded` only when it is `true`, since
  the link has the API handle 0x78 alone (`send_receive`'s supported pending codes); otherwise
  `absorbed_by_vci`. The host keeps each pending bound to the primitive for the exchange's
  `pending` list, with its VCI time and clock as the worker gave them and the agent's time when
  the host read it, so a forwarded link's empty list means no pending came. The entry's VCI
  times (`times.vci`, `exchange::VciTimes`) each come from their item, with that item's clock
  and an epoch of 0 until the log unwraps them:
  - The transmit done comes from the response's own `tx_msg_done_timestamp`, or else from the
    attached transmit indication. A response-carried transmit done confirms the send when no
    indication did (`sent_evidence` `tx_done_time`).
  - The response's start comes from its own `start_msg_timestamp`, or else from the latest
    attached start of message. That start counts only when it came after the last pending on one
    clock (with a pending whose time or clock is unknown the order is unknown, so it does not) and
    the response is longer than seven bytes, so that it spans frames whatever the addressing format: a
    start comes only with a multi-frame response's first frame, so one before a single-frame
    answer was a transfer the ECU aborted.
  - Of two times for one point, the one with a clock wins.
  - The response's end comes from the final response's item. Its times are kept only when the
    exchange ended with that response.
  - The error comes from the error event the entry names: a lost VCI, a failed primitive's last
    error, else the last link error or the receive timeout.

  So on a J2534 link a frame's time is on `device` and the receive timeout's on `worker`. Each pending gives its
  interval from that transmit done or the previous pending
  (`exchange::pending_intervals`), only between two VCI times on one clock and only forward (a
  raw time below the one before, a wrap or a reset, gives none, since the log does not unwrap the
  32-bit VCI times yet); otherwise none. A result bound to the primitive that does not answer
  the request (`Progress::answers`), and is no indication, transmitted message or break by its
  RxFlag, goes in the entry's `rejected` with its response identifier (the header's, else the
  link's), bytes, times and reason (`wrong_echo` or `pattern_mismatch`, ADR-359); it counts for
  neither the classification nor `link_history`, except that a primitive that ended with no answer
  after a rejected result of positive form gives that response as the entry's outcome,
  `positive_unusable` (`unanswered_end`, `Evidence::end_rejected`), redacted as a rejected result
  and counted for no answer in `link_history`; the job still gets no answer. The log offers each
  `wrong_echo` result of a request that is not collecting to the exchanges kept owed, with the
  unbound items in the order the host read them and before the entry
  (`Inner::offer_rejected`, `late_response_owner_with`, ADR-447): one owner is settled by a
  `late_response` with `primitive` `in_flight`, several by an unowned one that names no
  `unattached` line, and the item then carries that line's `seq` as `late_response`, which the
  entry's classification reason reads (`Evidence::end_placed`, below the rows of the VCI's wait
  against the limit, so a timing fault stays `system`). The exchange itself counts as an owner in
  flight only when the result is its own positive prefix cut short (`Evidence::own_cut_short`),
  which leaves the answer unowned: each earlier exchange that could own it is raised and none is
  settled, and the texts say it could be the exchange's own response cut short. A `pattern_mismatch`, a collecting request's rejected answers and a result read
  in a stray's wait after the deadline are not offered. A collecting
  request lists such results among its `answers` instead (`Answer::is_rejected`): a rejected
  answer is no answer on its identifier, so it folds no pending, covers no identifier or unnamed
  pending (`standing_answers_covering`) and leaves its identifier silent; `collecting_end` gives
  the entry's end as the first standing answer that is neither pending nor rejected, else the
  first rejected result's bytes with `end_rejected` set, and the host, `primitive_ended` and the
  late-answer restatement all take both values from it (ADR-437). For timing the VCI took a
  rejected result as a response and ended its wait, so it still ends a pending's window
  (`answer_windows`), a final answer delivered late is judged against P2 from its end, and it
  restarts the window of the answer after it; the link errors read for an end are ordered
  against the first answer for which `Answer::is_response` holds, as the host orders them. An ordinary
  primitive keeps its first answering result as its response and its times; when the worker
  binds more than one answering result to it, the entry lists all of them in `answers` (ADR-400).
  A collecting request (the presence request) takes no response times for its entry and lists
  every answer: each is placed on its clock (`clock`, `epoch`), judged from the end of the answer
  before it, with its pendings kept per response identifier, and classified as an exchange of its
  own (`Evidence::as_answer`) against its own link history, with its response time from the
  transmit. Its end is its first standing answer that is neither a pending nor a rejected result,
  else the first rejected result, else no response (`primitive_ended` keeps a
  `response_incomplete` end while `collecting_end` gives no response), and it
  stays owed on each response identifier whose last answer is a pending (ADR-429). The entry's
  classification is the most severe of its answers' (design 8.11
  `answers`); its `timing` judges where the window ended, by the primitive's finished item when
  that is on the clock the answers are, and its transmit done comes from the first answer that
  carries one. Lost events end the wait at the worker's first
  report, which the entry records in `events_lost` with the agent time it was read. When the
  agent's own deadline, not the
  worker's receive timeout, ends an exchange with no response, the entry's outcome is
  `vci_did_not_end` (`deadline_end`), classified `undetermined`, since the limit in force may not
  have run out, with or without a pending (a collecting request with answers is the exception:
  it takes the most severe of its answers' classifications, at least `undetermined` with the
  deadline named as an open reading, ADR-434); a pending then silence is `vehicle` only when the
  VCI ended the wait. It is `system` when the send was confirmed, the link's start-of-message
  indications are on and showed no response under way (none attached, none bound to the
  primitive, which the host notes, none unbound that names no identifier or the link's
  response identifier, and no rejected result, which the worker matched and may have ended the
  VCI's wait), and the reading at the deadline below, less the time from the deadline to the
  read's answer, is on the device clock and epoch of the transmit and past the latest
  limit in force plus the margin by more than a single frame's transfer
  (`comm_log::timing::past_vci_limits`, `LinkConfig::single_frame`): the VCI did not end the
  exchange within its own timing. At that deadline the host reads the VCI's clock for an exchange whose entry
  it writes (`GetTimestamp` of the link's module, one more unary call's budget at most), and the entry's `times.vci.deadline`
  gives the reading with the clock the worker names in `TimestampResponse.timestamp_clock` and
  the time from the deadline to the read's answer (`round_trip_us`), which bounds when after
  the deadline the clock was read; a read that fails gives none. A primitive whose end the host did not read may still hold the link: its
  own deadline, lost events or a failed event stream ended the wait, though not a lost VCI,
  whose primitives the worker cancels. The host cancels such a primitive before the link's next
  request (`WorkerHost::stray`, design 8.11 "Settlement"). The primitive is gone when the cancel
  succeeds, when the worker names its handle invalid (`PDU_ERR_INVALID_HANDLE`: it had ended), or
  when the VCI was lost. Any other answer leaves the link held: the request is not started
  (`HostError::LinkHeld`, logged `not_sent`, refused by the agent with the cause `link_held`), and
  the next request tries the cancel again. Every start carries a `cop_tag` of the host's own
  (an 8-byte counter, never reset, ADR-204), so a start that got no answer in time, or answered
  with no handle, leaves a stray with its tag and no handle (ADR-416). The next request waits
  one unary call's time for an item carrying the tag; the first one gives the handle and the
  cancel above runs, and with none the request is refused as `link_held` and the stray stays.
  A lost VCI or an ended event stream during that wait drops the stray (its end cannot be
  read), and the request goes on to its start. At job end the same wait is bounded by the
  job-end wait below, and with no tagged item nothing is cancelled and nothing is written for
  the exchange. The cancelled primitive's end, when the next
  exchange's wait reads it (its own items until its finished or cancelled status, lost events,
  a lost VCI), settles its exchange in a `primitive_ended` entry, as at job end; with no end
  read, a cancel the worker carried out is recorded as the agent's (ADR-367). Its results and
  errors that no end carries, and every item it leaves after that, are logged `unattached` with
  `primitive` `earlier`. At job end (`WorkerHost::settle_at_end`, before the
  link closes) the host keeps the link open for such a primitive until it ends (its finished or
  cancelled status, or a lost VCI) or the link's job-end wait passes after the agent's own
  deadline for it (`LinkConfig::job_end_wait`, ADR-358: one `CP_Cr` wait, 1 s when unset or 0,
  plus a 4095-byte response at `CP_STmin`, capped at 10 s), then cancels it; one whose cancel
  before a request already failed, or whose event stream fails, is cancelled at once; a failed cancel is logged and leaves
  the job's result as it was. The host reads what the primitive gives meanwhile as its exchange
  would have (a fresh `Progress` for its request's answer), and hands the log every item it read
  for the end, in read order with the agent's clocks at each read: the primitive's own and the
  link's result and error items of no primitive or of an earlier one, at job end and on the
  next request's wait alike. The log places each once, in that order, keeps the exchange's own
  VCI times and overlays the end's, and writes the end, or the agent's cancel, as a
  `primitive_ended` settling entry of the exchange
  (`WorkerHost::log_primitive_end`, `CommLog::primitive_ended`, ADR-366, ADR-386): a link error
  counts as before its answer only when it was read before it. Each link error read meanwhile
  then goes through `late_item`: one of no primitive at or after the exchange's earliest placed
  start, or not set against its starts, is that exchange's own; the rest are placed by their
  time. A settling entry that changes an exchange a `vci_loss` record lists rewrites the record.
  The stray of a collecting primitive (the presence request) goes on collecting, so what it
  reads after the deadline reaches the entry (ADR-425): each result as an answer (`EndItem::Answer`,
  a pending with the identifier it came on) and the finished status (`EndItem::Finished`). The
  entry lists them after the exchange's own answers, folds a lone pending whose identifier then
  got its final answer (a lone pending that stays one leaves the exchange owed, ADR-429), and
  judges all of them, and its own window from the last answer, with the
  one function the exchange's entry uses (`judge_windows`, ADR-400).
  After the entry the log renews an exchange it leaves owed and keeps its record when a pending
  is open on an identifier or the end read the VCI's receive timeout (whatever it read after),
  or the finished status of a collecting window that took a result, usable or only rejected,
  or of a primitive that is not collecting and finished on a wrong echo (the host's `vci_ended`,
  ADR-440, ADR-443),
  so the exchange's response is its `late_response`; an end that read none is released
  (ADR-429, ADR-431).
  The `primitive_ended` entry gives the end as an
  exchange entry does, classified by the exchange rows as if the agent had waited, except that a
  final response or a receive timeout at the limit is `system`; a cancel by the agent, written
  only when the cancel succeeds, settles nothing, and a failed event stream is `unknown`.
  The worker host reads every item of the link while a primitive runs and hands the result and
  error items of no primitive (a transmit indication, a link error) or of an earlier primitive
  to the log with the exchange during which it read them, for an exchange it logs
  (`CommLog::exchange_with`). A transmit indication that carries the exchange's request
  identifier (from the item's header) is the exchange's send evidence (`sent_evidence`
  `tx_indication`), unless an ended exchange on the link could still own it: one with `sent`
  `unknown`, which a late TxDone may belong to (design 8.11 `sent_evidence`, ADR-346 item 4).
  A transmit indication bound to the request's primitive is the exchange's own: it confirms the
  send and gives the transmit time whatever other exchange could own an unbound one, in the
  exchange's entry and, read at job end, in its `primitive_ended` entry (`Progress::bound_tx`).
  Design 8.11's other conditions hold on the agent's link by construction: one primitive runs at
  a time on the job's one link, and the API's own tester present, which runs once the link's
  first session control has started communication ("Keeping a session alive" below), sends no
  request while a primitive is outstanding (ISO 22900-2:2022 8.1.3 Table 1, ADR-419) and has its
  own transmit indications discarded by the J2534 worker (ADR-099). On D-PDU the
  condition holds by the standard's structure: an item of no ComPrimitive has no extra info
  header (ISO 22900-2:2022 10.1.4.11, 10.1.4.11.4, D.2.1), so the API's tester-present
  indication gives the agent no identifier to match, and the worker logs one that has a header as
  a sign of a non-conforming library (ADR-430). A start-of-message indication that carries the exchange's
  response identifier is the first frame of its response, which counts as an answer of the ECU
  (design 8.11 "Link settings for the log", "Answer of the ECU"), unless an owed request on the
  link expecting a response on that identifier could own it (one that stays owed after a reopened
  link too, so it only keeps the indication `unattached`). The exchange then has `sent`
  `confirmed` with `sent_evidence` `answer` (a transmit indication still wins), and counts as
  answered for the later exchanges. A start with no final response or pending is no matched
  answer and leaves H2 open, in this exchange and the later ones, since the worker may have
  discarded the full response (`Evidence::bound_answer`, design 8.11 "Matched answer",
  ADR-354); the rows of a pending seen do not take it either, while every other row still
  counts it as an answer of the ECU. Every
  start with that identifier read during the exchange attaches, since the ECU may have aborted and
  begun again. An exchange the VCI ended with no response (the worker reported a receive timeout
  for the primitive) ends as `response_incomplete`, classified `undetermined`, with H2 among
  its readings unless a pending in the exchange or a matched answer excludes it; one the agent's
  own deadline ended is `vci_did_not_end`, since the response may still be arriving (design 8.11).
  The log writes no time for the start yet: its VCI time needs per-clock epochs (ADR-353), and
  the agent's entry has no field for it. A received message that exactly one owed exchange the
  VCI ended could own (by its response identifier and match), that the exchange in flight does
  not also await and that is not a pending, is a `late_response` settling entry instead,
  written in the same place: it refers to that exchange, which is owed no more, and classifies
  it again by the response's end against that exchange's limit in force
  (`comm_log::timing::judge_late`, `exchange::settle_late_response`, ADR-365). The log keeps
  each owed exchange the VCI ended, with its evidence, limits and VCI times, for this
  (`exchange::Kept`); a late response after a timeout not judged at the limit is at most
  `undetermined`, since the VCI may have ended its wait early. The answer it adds, like the end
  a `primitive_ended` adds, reclassifies the later exchanges among the last 16 logged on the link
  (`exchange::LinkState::reclassify_after`, emptied by an accepted ECUReset or session change):
  each whose classification or reason changes is named in the same entry, and one that has left
  the window is not (`not_reclassified_through`, ADR-368). The answer also counts for the
  exchanges logged later, and a later exchange whose answer no owed request can own any more is
  owed no more. A response two or more exchanges could own stays `unattached`, followed by a
  `late_response` that chooses no owner and raises each owed one that could own it to at least
  `undetermined`; the exchange in flight that could own it is at least `undetermined` too. A
  rejected `wrong_echo` bound to the exchange in flight is settled or raised the same way but with
  `primitive` `in_flight` and no `unattached` line (ADR-447). Every other
  item is an `unattached` event, except a link error of no primitive read during the exchange
  (not a receive timeout or a lost VCI) whose VCI time is not before the exchange's earliest one,
  or cannot be set against it: that is a link error of the exchange itself. Any other link error,
  of no primitive or of an earlier one, is a `late_item` (ADR-372). Within an earlier exchange
  (by its VCI time on one clock and epoch), that exchange takes it: its own fault on its own
  link, H3 on another. An exchange with only end-side times may have held one no later than
  its latest time while no exchange has left the window, and takes it as H3 only. Between exchanges, it settles the exchanges after
  it alone. Either way, the matched answers and the answers since an error from before it end
  for every target, and the later exchanges are reclassified. An answer counts as matched, and
  as an answer since a late error, only when its answering item's time, which every exchange
  keeps, is shown after the error's on one clock and epoch, or its exchange was logged after
  the error was read: the settling entries, the error's recount and an answer freed through
  its owners all use that test; the stored time does not place a later error (ADR-384,
  ADR-385). Before the window,
  every window exchange is reclassified from the window alone.
  One that cannot be placed on one clock with the exchanges is a possible link error (H3) during
  each exchange written since the link's items were last read before it; with none, it stays
  `unattached`. One bound to the stray primitive the host cancelled before the request is that
  primitive's exchange's, whatever its time: the host names the exchange's `seq` with it
  (`UnattachedItem.owner`). An unbound transmit
  indication, loopback echo or start-of-message indication that the one ended exchange which
  could own it (one whose `sent` is still `unknown`, or an owed request awaiting a response on
  that identifier) owns, and not the exchange in flight, is a `late_item` settling entry
  (ADR-370): the exchange in flight was not yet in flight with the identifier when the item's
  VCI time comes before its own transmit done (`before_starts`). `exchange_with` goes through
  the unbound items and the rejected wrong echoes once, in the order the host read them
  (`Offer`, ADR-447, ADR-453), and judges each against what the items read before it left: the
  one ended owner's `late_item` first, else the exchange's own transmit indication or start when
  no ended exchange could own it by then (`may_own_tx_indication`,
  `may_own_start_indication`), else `late_response` or `unattached` with the possible owners
  named (`place_unbound_item`). A pending, start or transmit indication read after a late final
  therefore meets the record that final left, in one read as across two. The link errors follow
  the pass, since they are set against the exchange's span, which the pass completes;
  `primitive_ended` goes through the items read in its primitive's wait in the same order, after
  choosing the indications its own entry takes, which it still does first. The
  `late_item` restates that
  exchange's `sent` and outcome, judges its timing again, and reclassifies it (not a record whose
  evidence settles its exchange, below) and the later exchanges
  (`exchange::LinkState::update_kept`); a start before the limit less the margin is kept
  (`Kept::late_start`), so a late response that completes it, spanning frames, is `system`; a
  start after the limit plus the margin is kept the same way, and any response completing it is
  judged as a late one (`vehicle` when the VCI ended its wait at the limit).
  For a collecting exchange these judgements (and a late response's) run from the window that its
  response identifier's final answer would get at that place, by `late_window`, which reuses
  `answer_windows`; the time reported stays from the transmit (ADR-426).
  One that two exchanges could own stays `unattached`, followed by a `late_item` that raises each
  owed one to at least `undetermined` (once: an owed one already raised is not named again), and
  the exchange in flight that could own it is at least `undetermined` too when the item could
  change it: a transmit indication while its send stays unknown, a start while it has no answer
  of its own. A forwarded pending bound to no primitive (`7F`, the service, 0x78) is a late item
  the same way (ADR-371): the owed request whose negative pattern it carries takes it, judged
  against that request's limit in force before it as a late response is (`system` within it;
  past it plus the margin, `vehicle` when the VCI ended its wait at the limit and `undetermined`
  when that is not shown; otherwise `undetermined`, and not judged on a link whose VCI absorbs
  pendings). That judgement stands when the exchange is classified again, and the request's own
  timing is judged without it. Only a pending in time carries the limit in force on for a later
  late response; after one whose time is not shown, that limit is not known. A pending or start
  whose one possible owner is a record kept only for its rows that a late final would not settle
  (`Kept::late_pending_or_start_settles`) is not settled this way, and the record stands
  (ADR-450). Such an item, and the
  others, are `unattached` events, written in the order read
  and before the exchange's entry: an item bound to an earlier primitive, a
  start-of-message indication no exchange takes as above, and a transmit indication whose header
  is not a plain 4-byte CAN identifier (extended or mixed addressing), which therefore never
  confirms a send. The confirming indication's read time is the entry's
  `times.agent.tx_confirmed_us`. A transmit indication or loopback echo whose one owner is a record whose evidence
  settles its exchange (`Kept::late_transmit_reclassifies` false) is still that record's
  `late_item`, which confirms the send (`sent`, the transmit done kept with the record and its
  window entry through `LinkState::restate_send`, its `seq` out of the unknown sends) and leaves
  the classification, the reason and the timing as they were (ADR-452).
  Status and information items are not written. Each gives the `link`, the `item` (from a result item's
  RxFlag, ISO 22900-2:2022 D.2.2: `transmit_indication`, `loopback`, `start_of_message`,
  `break` or `received`; or `error_event`), the `primitive` (`none`, `earlier`, or `in_flight` on the `late_response` of a result bound to the exchange in flight that the host rejected), a result's
  `identifier` when its header carries one, the raw
  `vci_us` with the `clock` the worker gives the item (`device` or `worker`, ADR-353), or none
  when the worker gives none, since the agent does not infer it from the worker (design
  principle 6), the agent's `epoch` and `read_us`,
  and for a result its `rx_flag` in hex and its `message`, redacted as a request for a transmit
  indication or a loopback and as a response otherwise; for an error event its name and its
  extra error information as the worker gave it (ADR-351).
  Each ECU identity value the runner reads from a source the program declares (the hardware
  part number and software version a write job records at its plan's entry, and the VIN,
  hardware identity and software version a restart checks) is an `identity` event as it is
  read. It has the `kind`, an `outcome` (`value`, `negative_response` with its `nrc`, or
  `unreadable`), and the value as `text` when it is printable ASCII, else as `hex`. A read
  whose request failed writes none; its exchange entry says why. A `diag.log` message is a
  `procedure_log` event with its `level` and `message`; the operational log (`tracing`) records
  only that the procedure logged one, with its level.
- **Clean close and reopen.** A log was closed cleanly when it holds its header and its last
  run's lines (from that run's header or `agent_clock`) number on from the largest `seq` before
  them, with nothing blank or damaged between them, to a complete `job_end`. Each run judges only
  the run before it: damage further back was reported by the run that found it. A reopen cuts a
  torn last line, goes on after the largest `seq` the file holds, so numbering never goes back,
  and starts the epoch after the largest the file holds; when the close was not clean, its
  `agent_clock` is marked incomplete. A file that holds no header (an empty one an earlier run
  created included) gets one, marked incomplete, after whatever it holds, and so does a resume that finds no log, since the job ran before. A
  file whose `seq` or epoch has no successor is not opened (`NotOpened` with `InvalidData`). A
  new or empty file's directory is synced, as the journal's is, so its name survives a power
  loss, and on Unix a new log file is its owner's alone (mode 0600).
- **Writes.** One write per line from the job's thread, synced after the opening lines and
  after `job_end`. A failed write or sync stops the log for the rest of the run, which writes no
  `job_end`, so the next reopen sees an unclean close.
- **Status.** Every entry point returns a `JobRun`: the job's `result`, its `guards` and
  `comm_log`, a `CommLogStatus`. It is `None` without a log (none configured, a job refused
  before its thread starts, or one that ends before the log opens: a cancel, a journal another
  run holds, a resume its journal turns away), `Complete`, or `Incomplete` with the reason: `NotOpened` (a log another run holds
  is `WouldBlock`), `WriteFailed`, `UncleanReopen` or `CloseFailed`. The result is the same
  whatever the status.
- **Redaction.** Message bytes reach the log only through `comm_log::redaction::redact`. The
  service and sub-function stay in clear, and:
  - SecurityAccess (ISO 14229-1:2026 9.4): a key is its length, a seed its length and whether it
    is all zero; a request or response outside the seed and key levels (the supplier-specific
    range and the reserved values, which define no pairing) is its length in both directions;
  - Authentication (9.6): the data is its length, and a response keeps its return value;
  - TransferData (14.4): the data of a download's requests and an upload's responses is its
    length and SHA-256, the block counter in clear.

- **Exchange classification.** `comm_log::exchange` builds an exchange entry from what the
  agent saw of it (`Evidence`) and the link's history (`LinkState`: answers, matched answers,
  owed requests, the last link error, an accepted ECUReset or session change), and classifies it
  by design 8.11's table, first matching row. It decides only the rows the agent's evidence
  reaches today: a request is `sent` `confirmed` by its transmit indication (above) or by an
  answer no owed request could own, and a confirmed send with no response is `vehicle` from an
  ECU that has answered requests matched this way with no link error, `undetermined` otherwise
  (on a link whose VCI absorbs pendings, the possible-pending row below comes first).
  `comm_log::timing` judges the window against the limits `link_opened` recorded for the link
  (P2, P2* and the 0x78 completion timeout, with the timing margin; with none, every time it
  would compare is `not_judged` `no_margin`, while the reasons the times' own placement gives,
  such as `no_transmit_time` or `other_clock`, stand, ADR-377), from the transmit done to
  a VCI time on the same clock and epoch (ADR-361): a response start and the receive timeout
  both ways, a response end as proof the response was on time and, for a response of at most
  six bytes on UDS on CAN (one frame whatever the addressing, at most 160 bits at the baud rate,
  `LinkConfig::single_frame`), as proof it was late past the limit, the margin and that frame's
  transfer, each forwarded pending against the limit in force before it in the same way (a late
  one makes the window `late` with `late_pending`, and the exchange `system` whatever follows,
  ADR-364), and on a link whose VCI
  absorbs pendings past P2 as `possible_pending` up to the bound from the transmit (P2 plus the
  completion limit), narrowed by any pending the worker still passes on there (ADR-362). A
  receive timeout after a response may have begun is the transport's and is not judged; one
  early or late otherwise is `system`; a final response whose start is late is `system`; a
  suppressed request's silence with a timeout judged at P2 on a link that forwards pendings, a
  confirmed send and no hidden cause is `none`. Without a transmit time on the same clock the
  timing is `not_judged`, with the reason, so on a link whose VCI absorbs pendings a response
  with no pending seen is `undetermined` (a pending may have come first), while one after a
  pending seen takes its own row. Nothing presumes a timer right (ADR-376, `exchange::row`):
  a final response whose time is not judged is never `none` or `vehicle`, since it may have
  come late with the VCI past its own limit, and a silence is `vehicle` only after a receive
  timeout judged at the limit on a link that forwards pendings (`exchange::silence_open`);
  an answer an owed request could own leaves the exchange that received it `undetermined`, and
  both stay owed (the earlier exchange is reclassified only by a settling entry, which comes
  later). An accepted session change or ECUReset, of any type (ADR-346 item 6), ends the matched
  answers and the owed requests, and an unusable answer to either ends only the matched
  answers, as does either one sent with its positive response suppressed whose silence is not
  `none` (`LinkEffect::unsure_restart`, ADR-376). Read late, in a `late_response` or a `primitive_ended`, either answer ends them as of
  its exchange's entry (`exchange::LinkState::reset_after`, ADR-369): the later exchanges in the
  window are reclassified on their matched answers counted again from the window and, after an
  acceptance, without the owed requests from before it as owners. A link error ends the matched answers too, but a final response that came after
  every link error of its exchange, in the order the host read the link's items, counts as an answer
  since the error (VCI times are not compared); an error after it, or from another link of the
  channel, ends it. A late link error read afterwards tests that answer's time as above. A reopened link, a worker
  restart or a VCI reconnect (`LinkState::reopened`) ends the matched answers and keeps the owed
  requests. It also empties the set of unknown sends (kept by exchange, ADR-448), so a kept record
  from before it keeps its `sent` and rows, owns no transmit indication read afterwards, and
  its later release takes no later send out of the set; what an owed request owns otherwise is
  unchanged by it. `CommLog::link_opened` makes that call, on the state of the target its event
  names, after the line is written (ADR-451). It does so for every `link_opened` of a target:
  the host's own reopening after a lost VCI or a worker's end (`WorkerHost::reopen`, which first
  writes what the old link left) and each link an identification run opens for a target it used
  before. A target's first `link_opened` finds no state. The other rows stand as comments where
  the table puts them, and evidence only they could classify falls to the last row,
  `undetermined`, at the place in the table where that row stands.
- **Exchange entries.** The worker host writes one entry for each request a VM step, the runner
  or the restart sends through it (`send_recv`, the generic send-receive) and for each it refuses
  before sending (`not_sent`: the request policy, an undeclared service, TransferData outside
  `FlashTransfer`, a block with no transfer, one longer than the ECU's block length, or one
  refused for its RequestDownload's response, which `caused_by` names). A request the worker
  refused to start and named a reason for (ADR-350 item 2: invalid parameters, a full queue, a
  request the protocol cannot carry) is `not_sent` too, refused by the worker for its own
  reasons (`system_own_reasons`, `system`), with the reason's name in `detail`'s
  `worker_detail`; a failed start without a reason stays `unknown`
  (`primitive_failed_to_start`), since it does not show the request was not sent. Each has its
  `origin`, the link's identifiers as its `target`, the agent's times, and in `detail` the host
  error's variant name, the error event's name and the gRPC status code, never their text. The
  named error event's extra error information (ISO 22900-2:2022 D.4.2) goes in too, as the
  worker gave it (ADR-351): its code in `extra_error_info` and its name in
  `extra_error_info_name` (the D-PDU worker's from the library's MDF, the J2534 worker's own).
  The host does not interpret either, so neither changes the outcome or the classification. A
  lost VCI the worker reports before a request starts carries neither. A step's
  request has `origin` `procedure` and the step's `at` (pc, step count, the source position the
  program's source map gives, and the sections in force); the runner tells the host where each
  step begins and that it ended (`ProcedurePosition`). The runner's and the restart's own reads
  have no `at`, and the origin the runner names around them (`ProcedurePosition::own_reads`):
  `identification` for the identity read at a plan's entry and every identity read of a restart
  (its gates included) or a checkpoint resume, `precondition` for every precondition read (the
  gates', and the checks before the replay and before the erase), `teardown` for the ECUReset,
  `restart_check` for the default-session confirmation and the restart's other checks, and
  `guard` for the software version read. A supply voltage read is an IOCTL, not an exchange.
  The log keeps
  one `LinkState` per target for the run, so it outlives the link within the run; a later run of
  the job starts it over, since the log is not read back. A link error an entry carries is handed
  to every other target's state too. Writing an entry never reaches the job, a panic included.

## Repeating a failed primitive

`restart::repeat_decision` is the one place that decides what the runner (`run_vm`) does with a
host error of a diagnostic primitive (ADR-392). It reads the error's `HostError::send_state`
and `HostError::resend_class`, the program's idempotency (`restart::safe_to_repeat`) and the
count of failed sends of the arrival, which the runner keeps in memory and starts over at every
arrival at an instruction (`VmState::steps` before it). Only `ServiceRequest`, `ReadDtc`,
`RoutineControl` and `SendReceive` outside every plan's range are considered; every other
instruction, anything in a plan's range and an error that is neither a refusal that passes nor
a lost path to the VCI (`Setup`, a refusal that does not pass) end the run in `JobError::Host`
as before. A lost path to the VCI (`ResendClass::PathLost`: `VciLost` of either kind,
`EventStreamEnded`, `WorkerUnresponsive`, and an `Rpc` that failed in transport with
`Unavailable`, `Cancelled` or `Unknown` and no refusal) is decided too, with a link to open first
("Continuing after a lost path" below, ADR-393).

| Error | Primitive | Decision |
|---|---|---|
| `NoResponse`, `DeadlinePassed` (the agent's own deadline), `PrimitiveFailed`, `EventsLost` (the request may have reached the ECU) | safe to repeat, bound not used up | send the same request again after `JobLimits::wait_poll`, with a cancel check, in place: the arrival is not repeated, so no second `Request` record; every attempt after the first of the arrival is logged with `origin: repeat` (design 8.11), also when the first was refused before it was sent |
| the same | safe to repeat, `JobLimits::max_primitive_repeats` resends used (default 2, three sends) | the run ends in `JobError::Host` |
| the same | not safe to repeat (unsafe, `CheckState`, uncovered, or covered by a safe and a non-safe section) | the verdict of `classify` on the journal as it now stands: when it refuses a resume, `OnSiteInterventionRequired` with its reason (`RecoveryRequiredSection` from the pass's intent, also for a request after the section; else `UnconfirmedRequest { at }`); when it would not (after a completed flash transfer a resume takes ADR-229's restart), the run ends in `JobError::Host`. The `Request` record stays unconfirmed and the ending is not journaled. Without a journal, which no resume reads, `UnconfirmedRequest { at }` |
| `LinkHeld`, or a start refused with the reason QUEUE_FULL (nothing was sent) | any, bound not used up | resend as the first row, whatever the idempotency; at the bound the run ends in `JobError::Host` |
| a lost path with `send_state` `MayHaveReached` (`VciLost { refused_after_loss: false }`, `EventStreamEnded`, `WorkerUnresponsive`, a transport `Rpc`) | safe to repeat, bound not used up | `RepeatDecision::ReopenThenRepeat`: continue on a new link when the conditions below hold, else the run ends in `JobError::Host`; at the bound the run ends in `JobError::Host` |
| the same | not safe to repeat | the verdict of the third row, with no new link |
| `VciLost { refused_after_loss: true }` (the worker refused the start on the offline link; nothing was sent) | any, bound not used up | `ReopenThenRepeat` whatever the idempotency |
| any other error with `send_state` `NotSent` | any | the run ends in `JobError::Host` |

The first arrival's `Request` record is written once. When a run ends with it provably unsent (an
error whose `send_state` is `NotSent`, with no earlier send of the arrival that may have reached
the ECU; or a cancel taken after `arrive` committed the record and before the request was sent),
the runner first commits `RequestNotSent { at }` (`JobJournal::withdraw_request`). It is never
written when a send may have reached the ECU. The classification of a plain procedure reads it as
no request ("A plain procedure" below). A cancel held by an uninterruptible or recovery-required
section stays held through the resends.

## Continuing after a lost path

On `RepeatDecision::ReopenThenRepeat` the runner (`continue_on_new_link`) goes on in the same run,
on a link opened again, when the checkpoint resume's conditions (ADR-335 item 3) hold at the VM's
current pc (ADR-393). The program decides first, contacting nothing
(`restart::continues_after_loss`): (I) the pc is an interruptible point
(`restart::interruptible_point`), and (S) nothing reachable from it, with the suspended callers
of the VM's call stack, is a hazard (`restart::continuation_hazard`, the check
`classify_plain_procedure` makes: a flash plan, a diagnostic primitive in a `RecoveryRequired`
section, or one not safe to repeat). A request that was never sent is not counted itself; the
search starts at the instruction after it. If a condition fails, `max_link_reopens` reopens have
been made already, or the host cannot reopen, the run ends in `JobError::Host`, which a later
resume handles as before.

The host trait `ProcedurePosition` has the method `reopen_link`, whose default is
`ReopenAttempt::Cannot` (a test host and the flash tests' host need not implement it).
`WorkerHost` implements it from a `Relink` the runner gives it: the job's `WorkerSource`, the link
configuration and the handles of the open link, which the runner's link guard shares. An attempt
settles a primitive left by the loss, drops the event stream and closes the lost link
(`link::teardown`, told the path was lost): a close that fails marks the guards (ADR-258, they
stay marked) and gives `Cannot`, so the run ends in `JobError::Host`. On this path alone a
successful module disconnect confirms the close even when the link's own disconnect failed, if
the worker answered that failure (any failure status but a transport one, never read from which
worker answered) and the client does not hold the module, since disconnecting the module
releases every link on it (ADR-393). A lost path's close that still fails is made once more,
and only once: the second close confirms when the link answers that no object has its handle (or
its disconnect fails with a worker's answer) and the module's disconnect succeeds, since a J2534
library releases the device on the first close yet may report the loss from it (ADR-393). The
runner's final close follows the same rule when a step of the run failed on a lost path, whatever ending followed (the host error, on-site intervention), and the link has not opened again since; a link that opened again is healthy, so a later failure to close it stays unconfirmed. The second close is made only when the worker answered every step of the first. The host then takes
a client from the source (every `WorkerApi` client is a source of itself, giving clones, so the
entry points `run_program`, `run_program_journaled` and `resume_program_journaled` take either),
opens the link (`link::open_tracked`) and `WorkerHost::reopen` puts the new link in place of the
old: the document, artifact, communication log and link identifiers stay, the waits, the
transfer counter, the runtime input ids and the settling state start over. An open that fails
and was cleaned up is `NotYet`; one whose cleanup failed marks the guards and is `Cannot`.

The runner repeats the attempt every `JobLimits::reopen_poll` (default 1 s) until
`JobLimits::vci_return_wait` (default 60 s), counted from the end of the first attempt (which closes the lost link), has passed, taking a cancel before each attempt
(the run's cancel, which a section that holds the cancel keeps held): `JobError::Cancelled`. Each
continuation counts one against `JobLimits::max_link_reopens` (default 2) in memory, whether or
not the VCI came back. A VCI that does not come back ends the run in the original `JobError::Host`.
With a journal, once the link is open and before any request on it, the continuation is counted as a resume
under the plain procedure's stage (`count_procedure_resume`, `JobLimits::max_procedure_resumes`:
at the limit `OnSiteInterventionRequired(ProcedureResumeLimitReached)`), and when the journal
names a target VIN it is read again through the program's source
(`restart::check_procedure_identity`, logged as an identification read): another VIN is
`JobError::IdentityMismatch`, journaled first and terminal (ADR-286), one that cannot be
established `OnSiteInterventionRequired(ProcedureIdentityNotEstablished)` with the resume counted
(ADR-290). The per-vehicle lock is not taken (no restart is made). A run without a journal
(`run_program`) counts nothing and reads no VIN. No new `RunStart` is written, the step budget is
the run's, no session is entered again (ADR-335 item 8), and the resend counts against
`max_primitive_repeats` and is logged with `origin: repeat`. The communication log writes
`vci_connected` for the new link (the run's own loss is settled right after it) and
`link_opened` again (design 8.11).

### A worker that exited

A lost path may be a worker that crashed, which only the worker's process tells from a lost VCI
(ADR-394); the repeat decision and the conditions above are the same. `WorkerSource` has three
methods besides `client`: `status` (`Alive`, `Exited(WorkerExit)` with the process ID and how it
ended, or `Unknown`, the default of every bare client), `end` (ends a worker that is alive and
does not answer, reaping it; an error by default) and `pid`. `launch::RelaunchingWorker`
implements them over the process of `launch_worker`'s worker, kept in a `WorkerSlot`
(`Arc<Mutex<Option<WorkerProcess>>>`) that `main.rs` stops at the end; it is built from a
`LaunchRecipe` (the binary, service kind, VCI, mode and the launch and connect options of the
first launch, which `LaunchedWorker::recipe` returns), so a test can build one for
`CARGO_BIN_EXE_j2534-0404-service`. `WorkerProcess::try_wait` reaps a child that has exited
without waiting, and `kill` ends one that does not answer.

An attempt of `reopen_link` asks `status` first (once the worker's end was taken in, it asks
again only after a client of a new worker was given):

- `Exited`: the log gets `worker_exit` (design 8.11 "Worker events") naming the exchange the
  host had left running, the stream and the primitive in settlement are dropped, the link counts
  as closed and the shared handles are emptied, with no close made through the dead worker, and
  the guards' mark is cleared (`Relink::worker_gone`, ADR-258 item 3: a reaped process holds no
  link). `client` then starts a new worker from the recipe; the log gets `worker_restart` before
  the link opens (`vci_connected` and `link_opened`, as after a lost VCI).
- `Alive` or `Unknown`: the lost link is closed through the worker as above. If the close fails
  and the process has exited meanwhile it is taken in as `Exited`. If any step of the close got no
  answer in time (`link::teardown_observed` reports it as `CloseEvidence::hung`, also when an
  earlier step failed with the worker's own answer, which `teardown` returns as its error) and
  the process is alive, `end` ends it (`worker_exit` with
  `killed_by_agent`) and a new worker is started. If `end` fails, or the close failed in any
  other way, the guards are marked and the attempt is `Cannot`, as before.
- A start that fails because the system will not create the process is
  `HostError::WorkerStart { spawn_failed: true }` and gives `Cannot` (the log has the exit and no
  restart; the run ends in the original host error). Any other failure to start or to connect
  (`spawn_failed: false`) gives `NotYet`: the poll starts again until `vci_return_wait`.
- The reopen a start belongs to counts against `JobLimits::max_link_reopens` with the reopens
  of a lost VCI; several starts within one reopen (tried again at each poll) count once.
- A close with a step that got no answer from a worker still reported alive asks `status` again every
  50 ms for up to `Relink::exit_grace` (1 s), since a killed process closes its sockets before
  it can be reaped; `end` kills a worker still alive after that, waiting at most 5 s for the
  reap, and reports the worker's own exit when it had exited on its own. The source starts a
  new worker only after `status` or `end` recorded the exit, never at the run's first client.
- One start can delay a cancel by up to the launch's startup and connect timeouts.

At the run's end, when the run's path was lost (`path_lost`, whatever ending followed),
`run_job` asks `WorkerHost::reap_exited_worker` before it settles the stray primitive and closes
the link: a worker still reported alive is asked about again every 50 ms for up to the exit
grace (a reopen's own first look does not wait), and one that exited is taken in as above, so the final close through it is not made
and does not mark the guards. The process stays in the slot, and `main.rs`'s stop finds it gone
(`Stopped::Exited`). A bare client says `Unknown`, so a run on one behaves as it did before.

## Restart classification

`agent::restart::classify` reads a job's journal with the program and decides, without
contacting anything, how the job goes on (ADR-253). The interruption point is the latest, by
step count, of the last completed step, the two transfer markers and the last request intent.

| Journal | Decision |
|---|---|
| an open control entry, checked before every other row (ADR-606) | `CleanUp` |
| a cleanup pass begun, nothing open and no verdict (ADR-606) | `GivenBack` |
| a run-completion record, after the three verdict records below | `Completed`, with the final VM state |
| none (`NotFound`), program with no plan, no `RecoveryRequired` section and no diagnostic primitive that is not safe to repeat (`restart::missing_journal_is_plain_start`, ADR-335 item 1) | plain start, with no journal |
| none (`NotFound`), any other program (ADR-293, ADR-335 item 1) | `OnSiteInterventionRequired` (`MissingJournal`; the journal is created before anything is sent, so a missing one cannot be told from one lost after a request that changed the ECU) |
| unreadable (corrupt, unknown format version, another job, I/O) | `OnSiteInterventionRequired` |
| a procedure-failure record (ADR-280), checked before every row below | `Failed`, with the record's position, code and detail |
| an identity-abort record (ADR-286), checked right after the procedure-failure record | `Aborted`, with the `IdentityKind`, whatever the transfer state |
| interruption point at or past a plan's recovery-required point and before its end, or inside a `RecoveryRequired` section the journal can place it in (inside a plan, on the step into a plan's entry, or at a completed plan's end); a point no later than the last post-transfer step of a completed transfer counts as at that plan's end; also, whatever the point, an intent of a `RecoveryRequired` section outside the plans with no transfer-start marker after it (ADR-291) | `OnSiteInterventionRequired` |
| no transfer-start marker | the plain procedure's classification (below): a plain start, a checkpoint-resume decision or `OnSiteInterventionRequired` |
| transfer-start marker | `Restart`, for the plan of the marker's stage, with the VM state at its entry; `OnSiteInterventionRequired` if that plan never allows a restart |

The runner first compares what the journal says the job is with the job the resume is given, and
refuses another one (ADR-485, "Restart entry" below). It then compares the journal's artifact hash with the resume's before it acts on a plain
start, a checkpoint-resume decision or a `Restart` (ADR-344, "Restart entry" below); an
`OnSiteInterventionRequired` decision stands as it is.

A restart's entry state is the newest state the journal holds if it stands at the plan's entry (a
run start included, so a plain start never inherits an earlier run's state). It is the state before
the newest only when the newest stands at the plan's post-transfer end (the state of ADR-271 item
2), is the current attempt's end-state record (the transfer's last post-transfer step is the step
that carries it) and the interruption point is that same step (no later step or request marker;
the completion and a resume record may follow). So after a journal cut after the end state, or a
crash after the completion, the entry state stays available whenever classification allows a
restart and the state check calls for a redo; when it finds the intended version with the steps
complete it decides the read-back verification instead (ADR-271), which resumes from the end state
(ADR-274). Any other newest
state that does not stand at the entry gives `OnSiteInterventionRequired` (`MissingEntryState`);
for adjacent plans, a crash after the first plan's completion with a pre-erase primitive of the
second journaled is refused (ADR-253). The journal keeps those two states only, and
`restart::plan_end_state` gives the end state for the continuation of ADR-271 item 3 only while it
is the newest (an entry state or run start recorded after it makes it stale). Only a journal that
holds no state (written before the run-start record) falls back to the program's initial state,
for an entry at instruction 0.
The run start names no request, so it does not move the interruption point; the step count
counts it. It must decode, pass `Vm::check_state` and stand at the
plan's entry; otherwise, or for a stage the program does not declare, the decision is
`OnSiteInterventionRequired`. Its step count continues after the journal's last record
(`restart::next_steps`), so the restart's records come after the old ones.

### A plain procedure

A journal with no transfer-start marker is a plain procedure's (ADR-335 items 3 to 7), after the
checks above (a failure, an abort, a stop and a `RecoveryRequired` section) have not decided it. A
started transfer keeps the flash path. `restart::classify_plain_procedure` decides in this order:

| Journal | Decision |
|---|---|
| no `Request` was ever recorded, whatever the journal's states | plain start on the same journal, counted (below) |
| every `Request` is withdrawn (`RecoveryFacts::standing_request` is `None`, ADR-392) | the same plain start: no request ever left. Otherwise the newest request that is not withdrawn is the one judged by the rows below |
| the last `Request` is not older than the state of the latest checkpoint (the newest record that carries a VM state), or there is no such state | `OnSiteInterventionRequired(UnconfirmedRequest { at })`: the unsafe primitive may have reached the ECU. It holds at every later resume until a person acts |
| the latest checkpoint's state does not decode, or fails `Vm::check_state` with its step count set to `restart::next_steps` | `OnSiteInterventionRequired(InvalidEntryState)`, before the conditions below read the state |
| otherwise, from the latest checkpoint's state, one of the conditions below fails | `OnSiteInterventionRequired(NotResumable { cause })` |
| otherwise | `ResumeFromCheckpoint`, with the checkpoint's step and its state, whose step count is `restart::next_steps` and which passed `Vm::check_state` |

The comparison of the request is with the state's own step count: a checkpoint or a step state is
taken after the completed step, so its count is one past its record's, and a run start's is the
step about to run. A cancel while a request's marker was committed leaves a marker with no later
state, which reads as unconfirmed too unless the runner withdrew the marker (ADR-392). The conditions of the checkpoint resume are checked in this
order, and the first that fails is the cause:

1. the checkpoint's pc is an interruptible point (`restart::interruptible_point`, the rule the
   runner marks cancel points with, ADR-330): not inside a section whose `interruptible` is not
   `Yes`, and not a `Ret`. Otherwise the cause is `UninterruptibleSection { pc }`, also for a
   checkpoint standing on the return after a `No` section's last primitive (ADR-335 item 3). A
   plain procedure declares no re-entry point, so such a checkpoint never resumes (ADR-335
   item 5);
2. nothing reachable from the checkpoint is a hazard. Reachability (`Program::reachable_from`) is
   the forward closure over fallthrough, jumps, calls and returns, with the state's suspended
   callers as the returns' targets; it is conservative (both ways of a conditional jump). The
   lowest reachable pc that is one of these is the cause: an instruction in a plan's range
   (`PlanAhead { flash_session }`), a diagnostic primitive in a `RecoveryRequired` section
   (`RecoveryRequiredAhead { section, pc }`), or a diagnostic primitive that is not safe to repeat
   (`UnsafePrimitiveAhead { pc }`; one outside every section is not safe, and a loop's back edge or
   a call can make an earlier one reachable);
3. the job names a well-formed target VIN and the program declares a VIN source, otherwise
   `NoIdentity`.

A plain start on an existing journal counts as a resume of the plain procedure: the runner commits
the existing resume record under the reserved stage `diag_ir::PLAIN_PROCEDURE_STAGE` before anything
is sent, after a cancel check, and a stage already resumed `JobLimits::max_procedure_resumes` times
(agent policy, default 3, not in the IR) ends the job in
`OnSiteInterventionRequired(ProcedureResumeLimitReached { resumes, max })` with nothing sent. A
plain start of a missing journal runs without one and is not counted.

A `ResumeFromCheckpoint` decision runs in this order, each failure ending the job as stated:

1. The limit and the count, as for a plain start (`ProcedureResumeLimitReached` with nothing
   sent, then a cancel check, then the resume record), before anything is sent. A checkpoint
   resume counts under the same stage and limit (ADR-335 item 6).
2. The identity (`restart::check_procedure_identity`, ADR-261, ADR-263): the ECU's VIN is read
   through the program's VIN source, the only request sent before the run, with a cancel check
   before and after. A well-formed VIN equal to the job's takes the per-vehicle lock; another
   well-formed VIN is `JobError::IdentityMismatch`, journaled first and terminal (ADR-286); a VIN
   that cannot be established (no answer, a negative response, a malformed value, a worker
   failure) is `OnSiteInterventionRequired(ProcedureIdentityNotEstablished)`. The count stays, and
   the job can be resumed again within the limit (ADR-290).
3. The run: a run start with the restored state is committed first (ADR-274), then the VM goes on
   from that state with a step budget of its own (ADR-287). The run is journaled as a first run
   is (requests, checkpoints, a declared failure, a stop), and the job ends as that run would. The
   checkpoint's unsafe requests are not sent again; the continuation holds only primitives that
   are safe to repeat and runs in whatever session the ECU is in (ADR-335 item 8). Before any of
   this, as for every restart, a journal another run holds ends the job (`InUse`), a recorded
   failure, identity abort or stop ends it in its own error, and a target VIN or intended
   software version that differs from the journal's is `OnSiteInterventionRequired`
   (`TargetVinDiffers`, `IntendedVersionDiffers`), all with nothing sent; the job's own content (`JobContentDiffers`) and the artifact's hash are compared there too (below).

## Restart entry

`agent::resume_program_journaled` takes the same arguments as `run_program_journaled`,
guards included, for a job that ran before (ADR-255), and returns the guards with its result.
It opens the job's journal (`Journal::open`, with its writer lock) before it opens the worker
link; a journal another run holds, or, with nothing held, one that records a declared failure, an
identity abort, a run's stop or the run's completion, or on which a cleanup pass has begun, ends
the job there.
Once the link is open and the policy allows the program, and before anything is sent to the ECU,
it classifies the journal.

| Decision | What the runner does |
|---|---|
| `CleanUp` | runs the cleanup pass alone ("Controls and routines a run holds" below) |
| `Completed` | ends completed with the journaled final VM state, read before the worker link is opened; nothing is sent |
| `GivenBack` | a cleanup pass gave everything back and there is no verdict: ends as that pass did, read before the worker link is opened; nothing is sent |
| plain start | on an existing journal, checks the plain stage's resume count against `JobLimits::max_procedure_resumes` (`ProcedureResumeLimitReached`), takes a cancel check, commits the resume record, then runs the program from its start on the same journal; its step count starts at `restart::next_steps`, after the journal's last record, and the identity is read again. A program whose journal is missing (a plain start only for a program that sends nothing it could not repeat, ADR-335 item 1) runs without one |
| `Failed` | ends in `JobError::ProcedureFailed` with the record's position, code and detail, read under the journal's lock before the worker link is opened; nothing is sent to the ECU and no resume is counted (ADR-280) |
| `Aborted` | ends in `JobError::IdentityMismatch` with the journaled `IdentityKind`, read under the journal's lock before the worker link is opened and before the target VIN and intended version are compared; nothing is sent to the ECU and no resume is counted (ADR-286) |
| `Stopped` | ends in the error the stopped run returned, `JobError::StepLimit` with the recorded step count, `JobError::Vm` with the recorded position and error, or `JobError::ControlRefused` or `JobError::ControlTimeLimit` with the recorded position and data identifier, read under the journal's lock before the worker link is opened; nothing is sent to the ECU and no resume is counted, so a plain start does not send the pre-erase requests again and a restart does not redo the transfer (ADR-288) |
| `OnSiteInterventionRequired` | ends in `JobError::OnSiteInterventionRequired` with the classification's reason; nothing is sent |
| `ResumeFromCheckpoint` | counts the resume, reads and checks the VIN (taking the vehicle lock), commits a run start with the restored state and goes on from the checkpoint, ending as a first run would; the steps are those of "A plain procedure" above |
| `Restart` | runs `restart::check_before_ecu`, then the gates of `restart::check_gates` (which promote the guards to the per-vehicle lock once the VIN matches, ADR-263), then the teardown of `restart::teardown` (ADR-264), then the default-session confirmation of `restart::confirm_default_session` (ADR-265). An ECU that cannot be confirmed ends the job in `JobError::OnSiteInterventionRequired(DefaultSessionNotConfirmed)`. Then `restart::check_identity` (step 3a) reads the VIN and the hardware identity again: a different one ends the job in `IdentityMismatch` (journaled first, ADR-286), one that cannot be established in `OnSiteInterventionRequired(IdentityNotEstablished)`, and a matching VIN promotes the guards again (the lock's fallback when step 2 could not read it). Then `restart::check_state` (step 3b-2) reads the software version and decides between redoing the transfer and the read-back verification (`restart::check_state` below): a version nobody wrote ends the job in `OnSiteInterventionRequired(UnexpectedSoftwareVersion)`, one that cannot be established in `OnSiteInterventionRequired(SoftwareVersionNotEstablished)`. When the state check decides to redo the transfer, `restart::check_reentry` (step 4a) checks every declared precondition again through its default-session source: one that does not hold ends the job in `OnSiteInterventionRequired(PreconditionNotMet)`. When step 4a passes, the program's steps from the plan's entry boundary up to, not including, its erase run again from `RestartPoint::entry_state` (step 4b-2, ADR-273; `replay to the erase` below), and then `restart::check_before_erase` (step 4b-3) checks every declared precondition once more through its programming-session source: one that does not hold ends the job in `OnSiteInterventionRequired(PreconditionNotMetBeforeErase)` with no erase sent. After that check the same VM goes on from the erase as a first run does (step 4c, ADR-276; `redo from the erase` below), and the job ends as that first run would. When the state check decides the read-back verification, the program goes on after the plan instead (`continuation after the read-back verification` below), and the job ends as a first run would; the gates' reads, at most one ECUReset, the F186 reads, step 3a's two reads, step 3b-2's version reads, step 4a's precondition reads, the replayed steps, step 4b-3's precondition reads and then the redone transfer and the rest of the program, or after a verification the program's steps after the plan, reach the ECU |

The on-site endings that the `Restart` row reaches after `check_before_ecu` has committed the
resume count end that run, not the job for good: they are not journaled (ADR-290), and a later
resume of the job tries again, counting another
resume and running the gates again, until the count reaches the plan's `max_resumes`, which ends
the next resume in `ResumeLimitReached` with nothing sent.

`check_before_ecu` is the part of ADR-229 item 2 step 1 that an agent without a server makes:

1. The resume limit. A stage whose count in the journal has reached the plan's `max_resumes`
   ends in `ResumeLimitReached`.
2. The supply voltage, when the program declares a voltage range. It is read from the VCI as
   `RuntimeInput::SupplyVoltageMillivolts`, whatever sources the program declares, since this
   step uses no ECU service. A reading outside the range, or none, ends in `SupplyVoltage`.
3. The resume count, incremented and committed with no attempt key.

A failed check counts no resume, and a cancel stops it before the voltage read, right after it
(whatever the read gave) and before the commit. Each crash during a recovery therefore consumes one attempt, and repeated crashes stop
at the limit. A second resume of a job whose journal another run holds ends in
`JobError::Journal(JournalError::InUse)` before the classification, with nothing sent; the
journal's lock is taken before the worker link is opened, so this holds also when the worker or
the VCI cannot be reached. The start
deadline (a server's job instruction carries it) and a server reservation are not part of this
entry.

Before the classification, a resume whose `JournalSetup::vin` differs from the target VIN the
journal recorded at the first run (none included) ends in
`OnSiteInterventionRequired(TargetVinDiffers)`, with nothing sent and no resume counted
(ADR-261).

The same holds for `JournalSetup::intended_software_version`, the raw bytes of the ECU's
software-version field as the job's artifact records them and its instruction names them
(ADR-534): a resume whose value differs from the one the journal recorded at the
first run (none included, on either side) ends in
`OnSiteInterventionRequired(IntendedVersionDiffers)`, checked right after the VIN and before the
classification, with nothing sent and no resume counted (ADR-268). Both records belong to the
journal's creation prefix: the target VIN only first, the intended version only first or right
after the VIN, each at most once; a file that breaks this is corrupt. An empty intended
version is refused, since it would match an ECU that answers with an empty field. Like the VIN record, the
version record is appended without a format version change.

The job's own content is compared the same way (ADR-485): `Journal::create` always writes
`Record::JobContent` as the last record of the creation prefix, after the VIN, the intended
version and the artifact hash, once. It holds the SHA-256 of the job document's bytes, or, for a
job that is a program only, of the program's postcard encoding; the kind is compared with the
hash, so a document never matches a program. `JournalState::job_content` holds it, not
`RecoveryFacts`, so the summary a handover sends carries no hash. A resume compares it with the
content of the job it is given right after the VIN and the intended version and before the
classification, and a journal with no such record (one written before it existed, or one whose
last frame was torn), one of the other kind or one with another hash ends in
`OnSiteInterventionRequired(JobContentDiffers)`, with nothing sent, no resume counted and no
supply voltage read, whatever the classification would say or the artifact is. A journal that
holds only its creation prefix is refused too. Reports and logs name the reason, never the hash.
A resume that finds no journal at all is judged as a plain start from the given program (the
table above), which the record cannot help, and a restart handed over from another device has no
journal to compare with. An older agent reads the appended record as a corrupt journal
(`UnreadableJournal`), and every journal in flight when this agent is installed is refused on its
restart, as is a program-only job's journal after an upgrade that changes the program's
encoding.

The flash artifact is compared the same way (ADR-344): `Journal::create` takes the hash of the
job's artifact and writes `Record::ArtifactSha256` in the creation prefix after the VIN and the
intended version, once. A resume compares `RecoveryFacts::artifact_sha256` with the hash of the
artifact it is given, right after the intended version and the classification, with nothing sent
and no resume counted. It applies only where the classification would go on (a plain start, a
checkpoint resume or a restart): an on-site decision of the classification stands, so another
artifact never turns it into a refusal. Two hashes, or a hash on one side only, differ; two absent
hashes (a job without an artifact) do not. A journal written before the record exists holds none. A
difference ends in `JobError::ArtifactDiffersFromJournal` while the journal has not reached a flash
plan (`restart::reached_flash_plan`: no transfer-start marker, and the last step and the newest
request intent outside every plan's range), and in `OnSiteInterventionRequired(ArtifactDiffers)`
once it has. An older agent reads the appended record as a corrupt journal (`UnreadableJournal`).
The job check runs first on a resume as on a first run, so a program that reads blocks and is given
no artifact, or one too short for a segment, ends in `NoArtifact` or `SegmentOutsideArtifact` with
the journal untouched, and a resume given the job's own artifact can still go on.

`check_gates` is ADR-229 item 2 step 2 before the teardown (ADR-261). It reads only, and stops
at the first gate that does not hold:

1. The VIN, through the program's VIN source, against the VIN the job names (the journal's
   target VIN). A well-formed VIN (17 characters, each a digit or an upper-case letter other
   than I, O and Q) other than the job's ends the job in `JobError::IdentityMismatch`, journaled
   first (ADR-286). No
   answer, a negative response, text that is not a well-formed VIN, or a job that names no
   well-formed VIN (which reads nothing) gives `PassiveOnly(VinNotEstablished)`.

   A VIN that matches promotes the job's guards to the per-vehicle lock at once (design 8.2.5,
   8.8; ADR-263): before the hardware identity read, so no ECU request lies between the match
   and the lock. The job waits while another job holds that vehicle, retrying at the job's
   `wait_poll`; the guard slot is not locked during the wait (the guards are taken out of it and
   put back, also on a panic), and a cancel ends the job in `JobError::Cancelled` with the guards
   back without the vehicle. Any other failure of the lock (`GuardError` other than a cancel)
   ends it in `JobError::VehicleLock`, with only ReadDataByIdentifier requests sent so far, and
   an empty slot in `JobError::GuardsMissing`. A VIN that is not established or differs takes no
   lock. The lock stays in the guards, which come back with the result
   (`JobGuards::holds_vehicle`); guards that already hold the job's vehicle go on at once.
2. The ECU's hardware part number, against the bytes the journal recorded before the erase. A
   different one gives `PassiveOnly(HardwareIdentityDiffers)`, one that cannot be read (or no
   recorded value) `PassiveOnly(HardwareIdentityNotEstablished)`. It aborts only in the later
   check in the default session.
3. Each declared safety precondition (voltage, external supply, ignition, engine, vehicle
   speed), from its default-session source and, when that gives no value, from a different
   programming-session source, since the ECU's session is not known yet. A value outside the
   declared range, or none (no source, an unmapped one, no answer), gives
   `PassiveOnly(Precondition(kind))`.

When all hold the decision is `ResetAllowed`: the gates do not rule a reset out, and the
teardown still applies the journal's exclusions (none after RequestTransferExit was journaled,
none on the completed path). A failure to use the worker during a read counts
as a read that gave no value. Neither the error nor the log carries a VIN. A cancel stops the
gates before and after each read.

`restart::teardown` is step 2b-1 (ADR-264), run on the gates' decision. In this order:

1. The journal's exclusions. Post-transfer steps journaled complete for the interrupted pass
   (the completed path, `restart::completed_pass_interrupted`, the rule the state check applies,
   ADR-269 item 2) give `Teardown::CompletedPath`: no reset and no wait, since the
   default-session confirmation of step 2b-2 comes first (ADR-265). A RequestTransferExit intent
   without the completion gives `Teardown::Passive(TransferExitJournaled)`. A completion left
   by an earlier pass is neither: when the program stepped back into the plan, or a redone
   transfer's replay (ADR-273) journaled a step before a crash, that pass's RequestTransferExit
   was answered and its post-transfer steps finished, so the gate decides. A replay that
   crashed with only its run start committed changes no fact, so the earlier pass still counts
   as the interrupted one there; the confirmation and its passive retry cover an ECU the replay
   left in its programming session.
2. A `PassiveOnly` gate gives `Teardown::Passive(Gate(reason))`.
3. Otherwise one ECUReset (hardReset, positive response required) is sent. A positive response
   gives `Teardown::Reset`, with no wait: the ECU's startup time and the confirmation belong to
   step 2b-2 (ADR-265). A negative response gives `Passive(ResetRefused { nrc })`; a failed or unanswered
   request, a final response-pending code, or any other answer gives
   `Passive(ResetOutcomeUnknown)`.

A passive teardown sends nothing further (when it follows a refused or unknown ECUReset, that
reset was the last request; the teardown's link is new, so no session control has started the
worker's tester present on it and there is none to stop) and
waits the flash session's `session_timeout_millis + teardown_margin_millis`, in steps of the
job's `wait_poll`; a cancel during the wait ends the job in `JobError::Cancelled`.

`restart::confirm_default_session` is step 2b-2 (ADR-265), run on the teardown's outcome. One
attempt waits the flash session's `ecu_startup_millis` (sending nothing, in steps of
`wait_poll`, a cancel ending the job in `Cancelled`), then reads DID F186 every `wait_poll`
until the ECU confirms its default session or `confirmation_window_millis` (counted from the
end of the startup wait) has passed; at least one read is made, and a cancel is checked before
every wait step and every read. Only a positive response with the value `01` confirms; a
negative response, no answer, another session value or any other answer is a failed read,
retried while the window lasts. When an attempt fails:

- after `Teardown::Reset` or `Teardown::CompletedPath`, where no passive teardown has run, the
  agent runs the passive teardown (the same wait as above) and makes one more attempt, startup
  wait included; if that confirms, the result is `Confirmation { after_passive_retry: true }`;
- after `Teardown::Passive`, where the wait has run already, the failure is final at once.

A failure is `JobError::OnSiteInterventionRequired(DefaultSessionNotConfirmed { flash_session,
teardown })`: someone on site must check the ECU. The F186 reads put no VIN in a
log message or a result.

`restart::check_identity` is step 3a (ADR-229 item 2 step 3), run after a confirmation. It
reads in the default session and sends nothing but ReadDataByIdentifier through the declared
sources, with a cancel check at the start and around each read:

- the VIN, required again even when step 2 matched it. A well-formed VIN equal to the journal's
  target VIN promotes the guards to the per-vehicle lock again (`JobGuards::take_vehicle`
  returns at once when they hold that vehicle, so step 2's promotion is not repeated in
  effect). When step 2 could not read the VIN, this promotion is the fallback that takes the
  lock, after the passive teardown. A well-formed VIN that differs ends the job in
  `JobError::IdentityMismatch { identity: Vin }`, journaled first (ADR-286). Anything else (no target VIN or no declared
  source, no answer, a negative response, a value that is not a well-formed VIN, a worker
  failure) ends it in `OnSiteInterventionRequired(IdentityNotEstablished { flash_session,
  identity: Vin, teardown })`, where `teardown` is step 2b-1's outcome, so the technician
  knows whether an ECUReset was sent;
- the hardware identity, only after the VIN matched: the raw field bytes must equal the
  journal's. Different bytes end the job in `IdentityMismatch { identity: HardwarePartNumber }`
  (journaled first, ADR-286),
  and anything else (no recorded value or source, no answer, a negative response, a worker
  failure) in `IdentityNotEstablished { identity: HardwarePartNumber, teardown }`.

The reads put no VIN in a log message or a result.

`restart::check_state` is step 3b-2 (ADR-229 item 2 step 3, ADR-268 item 5), run after step 3a.
It reads the software version through `identity.software_version` as raw field bytes, at most
`1 + version_read_retries` times (the plan's value), pausing for the job's poll interval between an
inconclusive read and the next (none before the first read or after the last; the pause is
cancel-checked and sends nothing), and checks for a cancel at the start and around each read. The bytes are compared with the journal's facts, in this
order:

| Read | Journal | Result |
|---|---|---|
| a version equal to the intended one | post-transfer steps complete for the interrupted pass | `StateCheck::ReadBackVerification` |
| a version equal to the intended one | not complete for the interrupted pass | `StateCheck::RedoTransfer` |
| a version equal to the pre-erase one (and not the intended one) | any | `StateCheck::RedoTransfer` |
| any other decoded version | any | `OnSiteInterventionRequired(UnexpectedSoftwareVersion)`, conclusive, not retried |
| a negative response with the plan's declared `no_application` code | any | `StateCheck::RedoTransfer`, conclusive |
| no answer, another negative response, a field that does not decode, a worker failure | any | read again; after the last read `OnSiteInterventionRequired(SoftwareVersionNotEstablished)` |

"Complete for the interrupted pass" means the completion is journaled and the interruption point
is no later than the completed pass's last post-transfer step (the test the classifier applies): a
program that stepped back into the plan's entry after the completion and crashed in the later pass
is redone, not read back (ADR-269).

A program that declares no software-version source ends in `SoftwareVersionNotEstablished`
without a read. When the intended version equals the pre-erase one, only the journal's record of
the completed post-transfer steps tells a finished job from an unstarted one. A job that names no
intended version never reaches `ReadBackVerification`: the pre-erase version is redone and any
other decoded one is unexpected. Both reasons carry the step 2b-1 teardown. The step sends only
ReadDataByIdentifier requests, so nothing changes the ECU, and a completed path sends no
ECUReset in the whole restart.

`restart::check_reentry` is step 4a (ADR-229 item 2 step 4, design 8.9), run only when the state
check decided `StateCheck::RedoTransfer` and before anything of step 4 is replayed, since the
conditions may have changed while the agent was down. It checks every declared precondition in
the order voltage, external supply, ignition, engine, vehicle speed, and stops at the first that
does not hold. The ECU was confirmed in its default session, so each is read through its
`default_session` source only, never through the `programming_session` one (that source is for
step 4b-3's second check before the erase, `restart::check_before_erase` below); the gates of step 2, which do not know the ECU's
session, fall back to it, and step 4a does not. A value outside the declared range, a reading
that is not a value, a source the table does not map and a worker failure end the job in
`OnSiteInterventionRequired(PreconditionNotMet { flash_session, precondition, teardown })`, with
the first failed precondition and the step 2b-1 teardown. The software-version match of design
8.9.1 is not checked here, since step 3b-2's rules replace it during a restart, and neither are
the VIN and the hardware identity, which step 3a established. A cancel stops it at the start and
around each read. It sends only ReadDataByIdentifier requests through declared sources and reads
runtime inputs. A restart that goes to the read-back verification does not run it. Each read is
made once, as in the gates and step 3a; only step 3b-2's version read is retried. `WorkerHost`
reports every runtime input but the supply voltage as not established (the `inputs` module), so
with it a program that declares the external supply, ignition, engine or vehicle speed through a
runtime input ends a redone transfer's restart in `PreconditionNotMet`.

Replay to the erase (step 4b-2, ADR-273): after step 4a passed, the runner runs the program from
`RestartPoint::entry_state` (`Vm::resume`), with the journaling of a first run, up to the plan's
`erase_pc`, and stops when execution arrives there, before the journal's `arrive` and before the
instruction. Steps before the entry are not run again; the steps from the entry to the erase
(programming session, security access, setup routines) are sent in order, and nothing at or after
the erase, so no transfer-start marker is committed. The replay first commits a run start carrying
the entry state (ADR-274), so a crash during it restarts from the same entry state even when the
journal's newest state was a completed pass's end state.
It shares the step loop with a run from instruction 0 (`run_vm`) and ends as a first run does on a
failed step, a wait nobody answers, the step limit or a cancel.

`restart::check_before_erase` is step 4b-3 (ADR-229 item 2 step 4, ADR-245 item 6), run when the
replay stopped at the erase. It checks every declared precondition (supply voltage, external
supply, ignition, engine, vehicle speed; the VIN and the hardware identity are not preconditions
and are not read) in the order of step 4a and stops at the first that does not hold, reading each
through its `programming_session` source only. That source must be usable in the programming
session (ADR-229 item 2 step 4), which the plan's replayed steps normally enter. The agent tracks
no session: when the steps from the entry re-enter no programming session, the ECU is still in its
default session here, and a source that answers only in the programming session fails the check,
with nothing erased.
A missing source (which `Program::validate` refuses for a restartable plan), a value outside the
declared range, a reading that is not a value, a source the table does not map and a worker
failure all mean not met. Each read is made once; a cancel stops it at the start and around each
read. A failure ends the job in `OnSiteInterventionRequired(PreconditionNotMetBeforeErase {
flash_session, precondition, teardown })`, a reason apart from step 4a's `PreconditionNotMet`: it
tells the technician that the plan's steps from its entry were replayed (which normally puts the
ECU in its programming session) and that no erase was sent. `teardown` is the step 2b-1 outcome, from before
the replay.

### Redo from the erase

When step 4b-3 passes, the replay's VM stands at the erase, with nothing at it journaled or sent,
and the same VM goes on from there as a first run does (step 4c, ADR-276), with the replay's
journaling:

- its arrival at the erase commits a new transfer-start marker before the erase is sent. In the
  journal that starts a new attempt: the earlier attempt's RequestTransferExit marker and
  post-transfer progress go with it, so an interruption of the redo takes the ordinary restart
  order (for example, an ECUReset is no longer ruled out by the earlier exit marker);
- the erase, the RequestDownload, the blocks, RequestTransferExit, the post-transfer steps and the
  rest of the program then run and are journaled as on a first run, and the job ends as that run
  would;
- the agent tracks no session and does not judge the erase's answer, on a redo or on a first
  run (ADR-276 item 3). A plan whose steps from its entry to its erase enter no programming
  session sends the erase in the default session the restart confirmed, and the job goes on as
  the procedure handles the answer. No block is sent without a positive RequestDownload: an ECU
  that refuses the download without a successful erase, as `sim-ecu` does, ends a procedure that
  ignores a refused erase at the first block with nothing written, while one that accepts the
  download is written, as on a first run. A lost answer to the erase ends the job at the erase.
  Either way the transfer-start marker is
  already committed, so a further restart takes the restart order for that new attempt, within
  the resume limit, which the new marker does not reset;
- the step limit applies to each run (ADR-287): the restart's step count continues after the
  journal's last record for the journal's ordering, but the limit counts only the restart's own
  steps, the replay and the redo together, so a redo has the budget a first run has. A restart
  the limit stops journals the stop and is not resumed again (ADR-288).

The restart order up to the erase is `runner::restart_order`; `resume_on` continues from where it
stopped. In test builds `OnSiteReason::StoppedBeforeErase` reports a restart that the tests
stopped before the erase, with the teardown's outcome, the confirmation and the state check; a
job never ends in it.

A worker killed during a run is started again by the run, tested end to end in
`j2534-0404-service` (`tests/agent_worker_crash.rs`, ADR-394): a `Safe` read finishes on a new
worker, with `worker_exit`, `worker_restart` and the new connection in the communication log and
the guards unmarked; an `Unsafe` one ends on site with the dead worker reaped at the run's end.

The restart order is tested end to end against `sim-ecu` in `j2534-0404-service`
(`tests/agent_restart_end_to_end.rs`): the agent runs as a child process that is killed after a
block of the transfer was journaled, and `resume_program_journaled` resumes the job from the same
journal directory, both within the ECU's session timer and after it ran out. A third test kills
only the worker at the same point: the run fails on the lost worker and marks its guards
unconfirmed (ADR-258); once the worker is reaped the mark is cleared with `JobGuards::worker_gone`,
and the next run resumes on those guards with a new worker and takes the same restart order. Two
more interrupt the run at the same point without killing anything: the ECU loses power
(`sim_ecu::Fault::PowerLoss`) or the VCI is unplugged (`disconnect_vci`, ADR-238). The next
block's transfer gets no answer, or finds the link offline because the worker met the lost device,
and the run ends there, keeping its guards and its journal; after the disconnect the run's close of
its lost link is confirmed by the module disconnect, retried once (ADR-393), so the guards are given
back unmarked. The next run, once power is back or on a new worker that finds
the VCI plugged in again, takes the same restart order and completes. When the VCI is still
unplugged at the next run, its worker cannot open the device (`ERR_DEVICE_NOT_CONNECTED`), so the
run ends in `JobError::Link` before its link opens: nothing is sent, no resume is counted, the
journal is unchanged and the guards are given back still held; the run after it, with the VCI
back, completes the job. Another interrupts the run in the wait after that block: the ECU drops
one answer to the worker's tester-present, so the run ends there in `HostError::SessionLost`
(ADR-420 item 8), keeping its guards and its journal, and the next run takes the same restart
order and completes. Three more tests kill the
agent after RequestTransferExit was sent: before its response was recorded, after it but before the
post-transfer step ran, and after the post-transfer step was sent but before its response was
recorded. The restart's teardown is passive (no ECUReset), and it redoes
the transfer, so RequestTransferExit and the post-transfer steps run again in order. Four more
cover the teardown's other paths, each completing the job: an ECUReset the ECU refuses or whose
response is lost (passive teardown, `ResetRefused` and `ResetOutcomeUnknown`), a VIN the gate
cannot read (passive teardown, `Gate`), and an ECU that acknowledges the reset and then stays
silent past the confirmation window (confirmed after the passive retry). Three more kill the agent
after the post-transfer steps were journaled complete, so the teardown takes the completed path (no
reset, no wait), and make the confirmation's first F186 read fail by each of its triggers: the
programming session still active, a refused read, an unanswered one. Each is confirmed after the
passive retry and completes the job. These restarts redo the transfer: the test job declares no
software version to write, so the state check cannot tell the download took. One more runs a job
that declares the version `sim-ecu` installs at the plan's own closing ECUReset and kills the agent
after the plan: the restart finds that version with the post-transfer steps journaled complete,
which is the read-back verification, sends no erase, transfer or reset, and goes on after the plan
from the VM state journaled at its end. The
tests check the restart's requests in order against `sim-vci`'s request trace (`NGR_SIM_VCI_TRACE`)
and that the restart power-cycled the ECU exactly once (not at all when it sends no ECUReset). The
kill-and-restart harness is `tests/common/restart.rs`.

### Continuation after the read-back verification

When `restart::check_state` decides `ReadBackVerification`, the match is the verification
(ADR-271 item 1) and the program goes on after the plan (`runner::continue_after_plan`, ADR-271
items 3 to 5): no erase and no ECUReset are sent for the verified plan. Before anything else is
sent:

- `restart::unsafe_continuation` looks at two kinds of diagnostic primitive; sections may
  overlap, and every section that covers a primitive counts:
  - one outside all of the program's plan ranges (`entry_pc` up to, not including,
    `post_transfer_end_pc`), statically over the whole program. The journal records no step
    there, so it may have reached the ECU before the interruption. It must lie in a section,
    and every section over it must be `Safe` and none marked `RecoveryRequired`, since the
    journal cannot rule out that the interruption was there;
  - one in the window of the plan that begins at the verified plan's end: from its entry up to
    its erase or its recovery-required point, whichever comes first. A crash with its request in
    flight, before that plan's first journaled step, leaves the same journal as a crash at the
    verified plan's end, so the continuation sends it again; from the recovery-required point
    on, the first request gets an intent before it is sent. For a plan that allows a restart that is the
    replay of ADR-273 item 5, and only an `Unsafe` section refuses (`Program::validate` already
    excludes one). For a plan that does not, the window is checked like the primitives outside
    the plans. A plan reached after that one is not looked at: its predecessor's erase journals
    a transfer first, so an interruption there restarts that plan.

  The first primitive that fails ends the job in
  `OnSiteInterventionRequired(UnsafeContinuation { flash_session, pc, teardown, confirmed })`.
  A cancel that arrived before these checks ends the job in `Cancelled` instead.
- `restart::plan_end_state` gives the VM state at the plan's end. None, a stale one (an entry
  state or a run start recorded after it) or one that fails `Vm::check_state` ends the job in
  `OnSiteInterventionRequired(MissingPlanEndState { flash_session, teardown, confirmed })`. This
  covers a redo whose replay committed only its run start before a crash, after an earlier pass
  had completed: the facts still report the completed pass, but the job is not resumed from a
  state older than the journal's newest.

Both reasons tell the technician that the image is verified. Otherwise the VM resumes from the end
state, with its step count after the journal's last record, and runs to the program's end with a
first run's journaling: a later plan journals as on a first run, and a step that fails, a cancel or
the step limit (counted from the continuation's first step, ADR-287) end the job as on a first run. The continuation commits no run start (ADR-274 item
4), since a run start that is not at the entry would leave a later redo without its entry state.

## The VCI shell

`agent::vci_shell` is the shell a job runs its VCI in (design 8.8.1, ADR-397, ADR-511 item 9).
`run_on_vci(shell, writes, cancel, job)` takes the per-VCI lock (and the reprogramming slot for
a job that `writes`), launches the worker of the VCI's API (`launch_worker`), runs `job` with
the worker's `RelaunchingWorker`, the VCI's facts and the guards, stops the worker and releases
the guards. It returns the job's result, how its communication log ended and how the worker
ended (`WorkerEnd`); it prints nothing, so `ngr-agent run` and `ngr-agent identify` report the
log's path and the worker's end on stderr, and the intake logs them in the operational log.

- The wait for the locks takes a cancel flag (`Arc<AtomicBool>`). A flag set while it waits ends
  it with `VciShellError::Cancelled`, with no worker launched. The commands pass a flag that is
  never set.
- `VciLookup::find(name)` gives the `VciRoute` (API, worker directory, lock directory) of the
  VCI an instruction names; tests replace it. `RegisteredVcis`, the agent's lookup, asks the
  registration definitions the workers resolve names with: a J2534 registration definition
  (the registry key on Windows) or a D-PDU API root file entry (`launch::registered_api`). Its
  API is the one whose definitions name the VCI. A name no definition holds is
  `VciShellError::UnknownVci`, and one that both APIs' definitions name is
  `VciShellError::AmbiguousVci`; the library file is not checked until the worker launches, which
  fails as `VciShellError::Launch`. `RegisteredVcis::with_locks(locks)` gives it the `workers`
  directory next to the executable, which is only read, and the lock directory
  `vci_shell::resolve_lock_dir(mode, installed, owners)` returned, as a `LockDir`: the one function
  `connect`, `run` and `identify` all resolve it with, and the only way to a `LockDir` that must
  already exist (ADR-532, "Lock directory" under "Job guards"). A `LockDir` made from a plain
  path (`From<PathBuf>`: the default directory, a debug `--locks`, tests) is made by the guards
  when it is missing.
- A run's first step: `run_program_journaled` and `run_identification` take an optional
  `runner::FirstStep`, a `FnOnce` the job thread calls once, after the run's checks and before
  its first instruction or request. A run refused before that point never calls it, and the
  hook must not wait (a channel send).
- `identification::PlanSource` gives the bytes of the plan an offline kit's plan hash names
  (`offline_kit::judge`); `NoPlans` has none. A job's plan does not come from it: the intake reads
  it through `intake::Objects::read_plan` (ADR-600).

## Job guards

The `guards` module holds a job's exclusive locks on the device (design 8.8, 8.8.1; ADR-256,
ADR-257, ADR-262): the per-VCI lock, the device's single reprogramming slot and the per-vehicle
lock. Each is an OS lock (`File::try_lock`) on a file in the device's lock directory: `vci-{hex
name}.lock`, `reprogramming.lock` and `vehicle-{k:03x}.lock`. The OS releases a lock when its
process dies, so a crashed run never blocks the next one, and the files are never deleted.

- `JobGuards::take(GuardSetup { dir, vci }, poll, cancelled)` takes the per-VCI lock, then the
  slot, for a job that writes (`Job::writes`). It waits while another job holds either,
  retrying every `poll`, and stops on a cancel (`GuardError::Cancelled`).
- `JobGuards::take_vci_only(...)` takes the per-VCI lock alone, for a job that only reads, so
  reads on other VCIs go on while a job reprograms. `JobGuards::holds_slot` tells the two
  apart.
- `JobGuards::take_vehicle(vin, poll, cancelled)` takes the per-vehicle lock, on guards with or
  without the slot, for a well-formed VIN only (`GuardError::InvalidVin`). The restart and an identification job that
  established a VIN (ADR-399) take it so, through `runner::promote_to_vehicle`. The file is one of
  4096 buckets: `k` is the first two bytes of SHA-256 over the VIN, read big-endian, masked to
  their low 12 bits (a digest starting `84 b1` gives `vehicle-4b1.lock`). Before it opens its
  bucket, the call lists the lock directory and, when fewer than 4096 bucket files are present,
  creates every missing one in bucket order (on Unix each made readable by everyone whatever
  the umask before it is hard-linked to its name, then a best-effort directory sync whose
  failure is only logged), so whether files
  are created depends only on the directory's state, never on the VIN, and neither a file's name
  nor the directory's content reveals a VIN (ADR-262). Two vehicles in one bucket exclude each
  other, which delays a job about once in 4096 concurrent pairs. Taking the vehicle the guards
  already hold returns at once; another VIN is refused (`GuardError::OtherVehicleHeld`), as are
  guards marked `link_unconfirmed`. `JobGuards::holds_vehicle` tells whether they hold one.
- Every lock file must be a regular file. It is opened without following a symbolic link and
  without blocking, and a symbolic link, FIFO, device or (on Windows) reparse point at its path
  fails the take (`GuardError::NotAFile`, or `GuardError::NotAVehicleFile` for a bucket file,
  which names no path so that no bucket appears in an error, or an I/O error) instead of being
  followed or hanging (ADR-262 item 6).
- Locks are always taken in the order VCI, then slot, then vehicle, and held until the
  `JobGuards` is dropped.

Every entry point (`run_program`, `run_program_journaled`, `resume_program_journaled`) takes
the guards by value and returns them with the run's result (`JobRun`), so two runs can never use one set
at once. A program that writes and that this build allows (a debug build, on the simulator),
run on guards without the slot, ends in `JobError::NoReprogrammingSlot` before anything opens;
a release build refuses every writing program first (`JobError::Refused`). A new run after an agent crash or a loss of the
device's power takes them with `JobGuards::take` before it calls the runner, so a duplicate
resume of the same job waits there without opening a link. A dropped future releases them only
once the job thread has ended. A cancel (a dropped future) is taken only at an interruptible point
(design 5.6, 8.10.1, ADR-330): one that comes inside an uninterruptible or a recovery-required
section is held, the section runs to its end, and the job stops before the first instruction
outside every such section that is not a `Ret`, so a procedure that ends first finishes. The
start of a run from the program's first instruction (a new run, or a plain start on an existing
journal) is an interruptible point even when `main` is itself such a section, until the pass there
is recorded as entered (ADR-607), so a cancel that came in before the first step ends the job as
cancelled with nothing sent; a checkpoint resume and
a restart's replay keep the rule above (ADR-337). The
job thread, with its guards and link, may therefore run on for as long as the section takes,
waits included, and the worker must not be handed to another job meanwhile. A job that survives a worker crash, a VCI disconnect or a loss
of the vehicle's supply alone gets them back, still held, and passes them to its next run. A
VCI name has 1 to `MAX_VCI_NAME` (100) bytes.

**Lock directory** (ADR-532). `run`, `identify` and `connect` resolve it with one function,
`vci_shell::resolve_lock_dir`, so the jobs on one PC exclude each other (design 8.8). With a
`lock_dir` in the installation file, that directory is used. It must already exist as a directory:
otherwise the command ends before any lock or connection with the fixed message "the installation
file's lock_dir is not an existing directory; the installer creates it" (exit status 1, as for any
fault of the installation file; `connect` lists it with them, and resolves it after the registration
state is open, "The order" under `connect`), and the agent never makes the directory: the
resolved `LockDir` says the directory must exist, so a job that finds it removed later ends with
"the lock directory ... is not an existing directory" (`GuardError::MissingDir`, which the guards
return for such a take) instead of making it again. The directory must also be owned by a system owner (root; SYSTEM,
BUILTIN\Administrators or TrustedInstaller on Windows), and it, every directory above it and each
link on the way must pass design 7.2's container rule, as those above the installation file do
(`ngr_library_resolver::check_shared_directory_with`, ADR-535): no regular user may remove or
replace what is in it (sticky on Unix; on Windows add-file and add-subdirectory rights only, no
null DACL). Otherwise the command ends the same way, with the fixed message "the installation
file's lock_dir is not owned by the system, or it or a directory above it can be changed by a
regular user"; the findings, which name paths, go only to the operational log's `external` field.
The owners are the installation's (`installation::trusted_owners`): a debug build with the
installation file's location override also trusts its own user. The check runs when the directory
is resolved, not on each take. Without a `lock_dir`, the default is `locks` in the state directory of the mode
(ADR-511 item 12), the account's own, made private to the account when missing, so agents of
one mode on a device share it and a device-mode service and a user-mode run do not. A debug
build's `--locks` replaces either for `run` and `identify`. A device whose agents run as several
users names a directory shared by all of them in `lock_dir`, prepared by the installation: writable
by all of them, with the sticky bit (or an equivalent ACL, on Windows the installer's add-only ACL for the
Users group, ADR-550) so that no user can delete another's lock files (ADR-257), readable by every agent user (the per-vehicle lock lists it) and, on Unix,
supporting hard links, with which the guards create their files (ADR-262). Each of
them must be able to create files in it, list it (the per-vehicle lock counts its bucket files,
ADR-262) and read the lock files there (lock files are opened read-only), and every one of them
is listed in the installation file's `lock_owners`, since each trusts the others' lock files only
then.

**Lock file owners (ADR-540).** Each lock file (the VCI's, the reprogramming slot's, a vehicle
bucket's) is checked for its owner right after it is opened and before it is locked, in every lock
directory: it must belong to a system owner, to the account the agent runs as, or to an account
the installation file lists in `lock_owners` (a uid on Unix, a SID on Windows). A file of any
other owner fails the take with "the lock file ... is owned by ..., an account the installation
does not trust" (`GuardError::UntrustedOwner`; for a vehicle file `UntrustedVehicleOwner`, without
its name); the log's text leaves out the path and the owner, which go to the `external` field.
The guards neither wait for nor delete such a file: an administrator removes it. Agents of one
device that run as different accounts therefore need each other listed.

A run whose link close fails or panics, or whose open fails partway and cannot close what it had
opened, gives its guards back marked (`JobGuards::link_unconfirmed`), whatever the job's own
result (ADR-258). Marked guards refuse another run (`JobError::LinkUnconfirmed`), and dropping
them keeps their locks until the process exits. The caller stops the worker that held the link
(`WorkerProcess::stop`, which returns `Ok` only once the child is reaped) and then calls
`JobGuards::worker_gone`, before the guards serve another run or are released. The runner closes
the link exactly once on every path after it opened, a panic included. An agent killed without
running its exit path still frees its locks while its orphaned worker tears the link down on
stdin EOF; the next open of a device still held usually fails. On Unix the guards refuse a
directory that group or others may write unless it has the sticky bit and those users may also
read it (`GuardError::UnsafeDir`, or `GuardError::UnlistableDir` for a sticky directory they
cannot read): another user could otherwise delete a lock file a job holds, and a second job
would lock the new file at the same path. A directory the guards create is writable by its owner
only. `ngr-agent run` takes the guards from the lock directory and `--vci` before it runs the program,
and holds them until the run ends.

## Restart inputs

The `inputs` module supplies what an interrupted-write restart reads (design 8.2.5, 8.9;
ADR-229, ADR-245 item 2). `resolve_source` reads one `diag_ir::Source` and gives a `Reading`:
an integer, a text, `CannotBeEstablished` or `CannotBeDecoded`. The last two are readings, not
errors; a check treats them as failed. A failure to reach or use the worker (a transport
failure, a refused RPC or a request the policy refuses) stays a `HostError`, which fails the
check as well.

- Runtime inputs (`RuntimeInputs`, implemented by `WorkerHost`, which is also the sender, so
  `resolve_source(source, &table, &mut host)` takes one value): the supply voltage is read
  through the worker's IoCtl RPC. The host looks up the id of `PDU_IOCTL_READ_VBATT` by name
  (`GetObjectId`, IOCTL object type) on first use and keeps it. When the J2534 worker does not
  know the name, the VCI offers no voltage and the input reads "cannot be established"; a
  D-PDU worker reports an unknown name as an internal error, which stays a `HostError`.
  The worker interface has no defined source for external supply, ignition, engine running or
  vehicle speed: raw pin voltages and analog inputs carry no agreed meaning for them, and
  `sim-vci` simulates only the battery voltage (ADR-238). So they read "cannot be established". `FixedInputs` holds fixed readings for tests.
- Service fields: `ServiceSources` is a table from `(service_id, field_id)` (every source is on
  the primary target, and a source off it is refused before it is sent, ADR-410) to the request
  (SID first), the offset after the response SID, the length and the encoding (unsigned
  big-endian integer, or printable ASCII). A job with a document gets its table from the
  document (`ServiceSources::from_variant`, ADR-345): one entry per distinct
  `EcuService` source the program names (identity and precondition sources), each read from the
  declared service, with the request encoded as the runtime encodes it. The table reads the
  field's raw bytes: a conversion the field declares is not applied, since a precondition range
  and an identity check compare the value as read. `check_job` builds it, so
  a source the document does not declare, or declares as anything but a single-identifier
  ReadDataByIdentifier whose positive response echoes the identifier and ends in one
  fixed-length, byte-aligned ASCII or big-endian unsigned field, ends the job in
  `JobError::Sources` before anything is sent (terminated and variable-length fields are not
  read). So does a field whose kind does not fit the role that reads it: the VIN must be 17
  bytes of ASCII, a precondition source an unsigned integer, and the hardware part number and
  software version either; a source shared by two roles must fit both. The runner then uses that
  table, on a first run and a resume alike, in place of
  `JournalSetup::sources`; a job without a document keeps the caller's table (hand-built
  programs and tests). A table accepts only single-identifier ReadDataByIdentifier entries
  (request `[0x22, hi, lo]`, offset 2): other services do not echo
  their request in a form the table can check, and a request for several identifiers lets the
  ECU leave some out. Building a table also refuses a duplicate id pair. The response must be
  exactly the positive SID, the echoed identifier and the field. A source missing from the
  table, a negative, short or long response, a wrong echo, or a field that does not fit its
  encoding reads as "cannot be decoded". ASCII text keeps surrounding spaces as they are; a
  field of only spaces, or with any byte outside 0x20 to 0x7E, cannot be decoded.

A program's `ReadInput` (what `diag.precondition` lowers to for a runtime-input source,
ADR-338) reaches the same inputs through `DiagHost::runtime_input`, which `WorkerHost`
implements with `RuntimeInputs::read`. Only an integer reading is a value. `CannotBeEstablished`,
`CannotBeDecoded` and a text reading are `HostError::InputNotEstablished(input)`, and so a host
error of the job: the runner records no stop for it (it is not a `VmError`, ADR-288), the VM state
stays at the instruction, and the job can be resumed on a VCI that can read the input. A worker failure while reading
(a D-PDU worker's internal error for an unknown name among them) is the worker's own `HostError`,
a host error of the job in the same way. The
restart's own checks read the same sources and still treat any non-integer reading as not met.

## The identification plan

The `identification` module (design 8.8.2, ADR-327, ADR-395) loads and checks the plan of an
identification job, derives its endpoints, sends its functional presence requests, reads the VIN
and reads the ECU definitions (`run_identification`, ADR-396, ADR-399, ADR-401). `ngr-agent identify` runs it; the server does not yet.

- `load_plan(plan_bytes, supplied, instruction)` decodes the plan (`diag_ir::plan::IdentificationPlan`, a
  postcard struct with its own schema version; a chosen-definition plan holds one candidate and
  an every-ECU plan none) and takes the documents it names from `supplied`,
  each given with the hash it is named by. A missing document, a document whose bytes hash to
  something else and a document that does not load refuse the plan. With a verified instruction (`Some`), it must be an identification instruction (`PlanRefused::InstructionNotIdentify` otherwise) and the plan's SHA-256 must equal its plan hash (ADR-461 item 13): an instruction with no plan hash (`PlanRefused::InstructionNamesNoPlan`) or a different hash (`PlanRefused::PlanHashMismatch`) refuses the plan here, before any link, worker or communication log exists. `ngr-agent identify` passes `None`.
- `check_plan` refuses a plan that names, in a variant pattern or a rule source, a service that
  is not declared or not in the read-only set of the variant's layer (a variant with no protocol
  or layer judges nothing read-only), or a field the response lacks; a VIN rule's source that is
  not a 17-byte ASCII field ending a single-identifier read, as the ADR-345 table reads it
  (`PlanRefused::VinSource`, through `diag_ir::sources::vin_source_field`, which
  `ServiceSources::from_variant` uses for the VIN role too); one resource at two baud
  rates; a functional identifier wider than 11 bits or equal to a physical identifier of the bus;
  and declared links of one presence group (bus and functional identifier) that differ in a
  ComParam other than the listed timings (ADR-395 item 6), which are not compared; and a pattern
  service whose identification request cannot be built without values
  (`PlanRefused::IdentificationRequest`, through `diag_ir::identify::identification_requests`); and
  a field rule's source the job cannot judge (`PlanRefused::FieldSource`, ADR-403): its request
  needs values (`identification_request_of`), its field is one a variant pattern could not
  compare (`ExpectedKind::of_field`, ADR-306 item 5), its `expected` could never match
  (`ExpectedKind::never_matches`: empty, over eight bytes for an integer, a number outside what
  the field's fixed width holds, longer than a fixed-length bytes or text field can be, text that
  is not UTF-8), or the sources of one component on one request cannot decode to one value
  (different kinds, a text and bytes, or one data kind at two fixed lengths). `diag_ir::plan::validate` (so `load_plan`) also refuses a field rule whose source is a
  document of a definition no entry of its candidate lists.
  A declared link that ADR-324 refuses is reported, not
  refused. `load_plan` also refuses the structural errors listed in ADR-395 item 3.
- `CheckedPlan::report` derives the `IdentificationReport`: the plan's selection (candidates, a definition chosen by
  hand, or every ECU; only the first narrows), the candidate ids, the remaining candidates (all of
  them, no drop and an empty read order until the ECU phase has run), one entry per
  endpoint (bus, request and response identifier) with the documents on it, the presence groups
  (bus and functional identifier) with the group's largest value of each listed timing (P2 among them), the buses that have no group, the
  documents whose link is refused, an empty presence section, and the VIN reads with every source
  `NotRead` (`LinkRefused` for a source whose document's link ADR-324 refuses) and every VIN rule
  unevaluated, the ECU reads with every declaration `NotRead` (`LinkRefused` for a refused
  document) and every entry `NotRead`; the rule fields with every source `NotRead` (`LinkRefused`
  for a refused document), no value established and every rule `Unevaluated`, and no component
  value.
- `run_identification(source, plan, limits, guards, comm_log, vci, cancel)` sends one functional
  presence request (`3E 00`) per presence group, one link at a time, under the per-VCI lock
  (`JobGuards::take_vci_only`), and fills the report's presence section: the answers as bus,
  response identifier and bytes (an answer on a pair marks every endpoint with it,
  `IdentificationReport::answered`; presence drops nothing), the number of presence links opened,
  the refused tables and `presence_interrupted`. Then it reads the VIN (below). The report
  serializes to JSON.
  - The link is functional (`LinkConfig::functional`): `CP_RequestAddrMode` 2, `CP_CanFuncReqId`,
    one unique-response entry per pair of a receive table of every declared pair on the bus, and
    a send-receive ceiling of one `CP_P2Max` window per pair. The host's `presence` collects
    every result within the window (`num_receive_cycles` -2) and is the only path that sends
    TesterPresent (`policy::check_presence_request`, exactly `3E 00`).
  - A table the worker answered with a refusal at `SetUniqueRespIdTable` or
    `ConnectComLogicalLink` is halved in declaration order, each half with a link and a request
    of its own; a single pair still refused fails the job. A timeout or a lost path is never a
    refusal.
  - A lost VCI (also while the link opens), a worker that exited or an event stream that failed
    reopens the link within the run's bounds (`JobLimits::reopen_poll`, `vci_return_wait`,
    `max_link_reopens`) and sends the request again within `max_primitive_repeats`, logged with
    the origin `repeat`; lost events send it again on the same link. The answers heard before
    count, and bounds that run out set `presence_interrupted`. A worker that exited between two
    links is logged (`worker_exit`, `worker_restart`) and the next link opens on a new one
    (ADR-394), as is one found exited after a link failed to open and to close again. Before each link opens the run checks for a cancel and for guards marked by a
    link that did not close (ADR-258); a table refusal whose link did not close is not halved.
  - Only response identifiers of the link's receive table mark presence; the exchange entry
    lists every result.
  - The VIN phase (ADR-399) runs after the last presence link is closed, unless the presence
    phase was interrupted (then `vin_interrupted` is set when some read would have opened a link,
    every source stays `NotRead` and a source whose link is refused stays `LinkRefused`),
    and only when a candidate (a definition chosen by hand is the only one) declares a VIN rule.
    The sources group into reads: one endpoint, equal ComParams other than the timings
    (`raise_timings` gives the read's link the largest timings of its sources' links) and one
    request, in the order the plan first names them. A read opens its link (`open_part`, the
    open, settle and reopen step the presence parts use), sends the request once with the origin
    `identification` and again within `max_primitive_repeats` with the origin `repeat`
    (`repeat_within_bounds`, the loop the presence part uses; a receive error sends it again, and
    the reopens count over the whole run), decodes the one response with every declaration of
    the read (`inputs::field_bytes_of`, noted as the log's `identity` events) and closes the
    link. Each source is `Decoded`, `NotWellFormed`, `Undecodable`, `Negative` (not sent again),
    `NoUsableAnswer` (none, the link's error event for the request, a receive error or lost events,
    after the repeats), `LinkRefused` (the document's declared link ADR-324 refuses, known before
    any link opens), `WorkerRefused` (the worker refused the link when the read was made, a
    refused connect or another failure to open that left nothing open; the other reads decide)
    or `NotRead`.
  - A read is accepted when every declaration gives one well-formed VIN. `vin` is set when a
    read was accepted, every accepted read gave the same VIN (`vins_seen` lists each distinct
    one) and the phase was not interrupted; bounds that run out in a read leave it and the later
    reads `NotRead` and set `vin_interrupted`, with no VIN and no lock. `vin_reads` holds each
    read (endpoint, request in hex, the sources' outcomes, the accepted VIN) and `vin_rules` each
    candidate's VIN rule as `Matched`, `NotMatched` or `Unevaluated`; the ECU phase's first
    `narrow` drops a candidate of a plan that narrows per component (ADR-402).
  - An established VIN takes the per-vehicle lock on the job's guards (`promote_to_vehicle`,
    `JobGuards::take_vehicle`, which allows guards without the slot) once no link is open,
    waiting for a job that holds the vehicle until it lets go or the cancel, which ends the run
    in `JobError::Cancelled`; `vehicle_lock_held` says it is held, and the caller's guards
    release it. Before the promotion the run settles the worker as every open does
    (`settle_before_open`): a worker that exited during the last close is found and the guards'
    mark cleared; guards still marked take no lock, and the report comes back with the VIN and
    `vehicle_lock_held` false (ADR-258) when no ECU read remains to open, else the run ends in
    `JobError::LinkUnconfirmed` as the first ECU link would open (ADR-401). The VIN is in the report and the communication log only, never in the
    operational log. `IdentificationReport` holds the VINs as `journal::Vin`, whose `Debug`
    hides them.
  - The ECU phase (ADR-401) runs after the promotion, with the vehicle's lock held when a VIN
    was established, unless the presence or VIN phase was interrupted (then
    `ecu_reads_interrupted` is set when some read would have opened a link and every declaration
    stays `NotRead`). `check_plan` derives the reads before any link opens: one `EcuReadPlan` per
    definition and endpoint, in plan order (the order they stay in the report, `ecu_reads`), whose variants are grouped by the ComParams other
    than the timings into `LinkGroup`s (`raise_timings` gives the group's link the largest
    timings), each holding its distinct identification requests
    (`diag_ir::identify::identification_requests`) with the (document, service) declarations that
    share the bytes (each flagged `pattern` when a variant pattern names it; `group_rule_fields` adds
    a field rule's source as a declaration with `pattern` false when no pattern names its
    service, so its request is sent with the group's and opens nothing of its own). The documents whose link ADR-324 refuses form a read with `endpoint` null and
    a group with no link, and make their definition inconclusive at every endpoint. A group
    opens its link (`open_part`), sends each request once with the origin `identification`
    (`repeat_within_bounds`, as the VIN read does), decodes the one response with every
    declaration (`inputs::negative_code`, then `diag_ir::identify::decode_identification_answer`),
    closes the link, and each variant is judged with `diag_ir::decode::variant_matches`, so every
    match is reported. A declaration is `Decoded` (the fields), `Undecodable`, `Negative` (not
    sent again), `NoUsableAnswer`, `LinkRefused`, `WorkerRefused`, `NotRead` or `NotInPlay` (no
    remaining candidate named the definition when the phase ended, so it was not read); bounds that run
    out leave the read and the rest `NotRead` and set `ecu_reads_interrupted`. A read is
    `conclusive` when it has a pattern declaration, all pattern declarations `Decoded`, and its
    definition has no refused variant (no negative response is definitive yet; a rule-only
    declaration counts for nothing, a definition with no pattern a field rule names is read and
    never conclusive), and `answered` when any declaration got a response. `evaluate_entries` then sets each entry's state from the reads of its alternatives
    (every entry stays `NotRead` when the phase was interrupted, and an entry with an
    alternative that had no physical read, all `NotRead` or `WorkerRefused`, is `NotRead`, an
    alternative with no pattern declaration is left out, and an entry with none left is `NotRead`; a
    refused-link alternative is an inconclusive read):
    `Identified` (one alternative with a matching variant), `Ambiguous` (two or more),
    `UnrecognizedVariant` (the answered endpoints, every read there conclusive),
    `AnsweredNotIdentified` (an answered endpoint with an inconclusive read), `NotAnswering` or
    `NotFitted` (requests sent, nothing answered) or `NotRead` (none sent). The JSON uses serde's
    default names; field values are the agent's `FieldValue`, with bytes and hashes as lowercase
    hex.
  - The rule fields (ADR-403). `group_rule_fields` gives each field rule's source a place in the
    read of its document's definition: one `RuleFieldPlan` per definition, endpoint, link group,
    request and component, holding the deduplicated sources. After the groups of a read are
    judged, `evaluate_rule_fields` gives each source an outcome from its declaration
    (`RuleSourceOutcome`: `Decoded` with the field's value, `Undecodable`, `Negative`,
    `NoUsableAnswer`, `LinkRefused`, `WorkerRefused`, `NotRead`, `NotInPlay`), establishes the
    component's value when every source decoded and all gave one value, and sets each rule on
    the field `Matched` or `NotMatched` by `diag_ir::decode::expected_matches` (ADR-306), else
    `Unevaluated`. `contradictions` drops a candidate with rules on an established field none of
    which matched (`Contradiction::FieldRules`, naming the field); `outcome_sets` adds, per rule
    field of the definition at an endpoint, one list of alternatives from `rule_classes` (a class
    per distinct value the remaining candidates' rules expect, built by `expected_value`, and the
    value no rule matches), so an unevaluated field is not an outcome at any endpoint.
    `mark_unread` sets `NotInPlay` on the sources of definitions not in play. The report's
    `rule_fields` is in plan order; `component_values` lists the distinct values the matched VIN
    rules and field rules give, VIN rules first:

    ```json
    "rule_fields": [{ "definition": "D2", "endpoint": { "bus": {}, "tx_id": 2017, "rx_id": 2025 },
      "group": 0, "request": "22f189", "component": "ModelYear",
      "sources": [{ "document": "<hex>", "service": 2, "field": 1,
                    "outcome": { "Decoded": { "Text": "SW123" } } }],
      "established": { "Text": "SW123" },
      "rules": [{ "candidate": "c1", "value": "2021", "document": "<hex>", "service": 2,
                  "field": 1, "expected": "535731", "outcome": "Matched" }] }],
    "component_values": [{ "component": "ModelYear", "value": "2021" }]
    ```

    `group` is the link group's index within the read (two groups can read one request), and the
    `FieldRules` contradiction carries it too. `component_values` holds the values of the rules of
    the candidates that remain. `endpoint` is null for a refused link, `established` null when a source failed or the values
    differ, and each declaration in `ecu_reads` carries `pattern`.
  - The loop of the ECU phase (ADR-402; `ecu_phase`) is: `narrow` recomputes the remaining
    candidates from the facts (`facts_of`: a read with a match identifies its definition at its
    endpoint, a conclusive one without a match rules it out) and the VIN rules, with the one
    function `contradictions`; `next_definition` picks among the definitions in play and not yet
    tried (`in_play`: every definition of a plan that does not narrow, else one a remaining
    candidate lists) the one with the smallest worst case over its conclusive outcomes
    (`outcome_sets`), then the most candidates naming it, then the most endpoints that answered
    presence, then the lowest identifier; `read_definition_at` reads the definition's planned
    reads (the former loop body, the only caller of `ecu_read_group`); the loop ends when nothing
    in play is untried. `mark_unread` then sets `NotInPlay` on the declarations of the definitions
    no remaining candidate names. Only a plan of candidates drops; the report's `remaining`,
    `dropped` (each with its `Contradiction`, `UnlistedDefinition` with the identified definition,
    the endpoint and the definitions ruled out there, or `VinRules` with the component, and
    `after`, the definition whose read completed it, null for the VIN) and `read_order` (each
    definition with its `worst_case`) are the result. The worst case is the remaining count for
    every definition without a rule field that can be conclusive at every endpoint (one with a
    refused variant can score lower). An interruption narrows once more, from the
    matches of the part read, before it ends the phase. An interrupted phase keeps `remaining` and
    `dropped` and leaves every entry `NotRead`; the entries of dropped candidates are judged from
    the same reads.

The bus is the link's protocol short name and bus type with its baud rate (ADR-319); two
spellings of UDS on CAN that ADR-324 item 2 accepts are one bus.

## The worker client

The runner, the host and the link set-up call the worker through the trait `agent::client::WorkerApi`
(ADR-334): one method per RPC they use (`CancelComPrimitive` among them, which the host sends
for a primitive it stopped waiting for, and `GetTimestamp`, its reading of the VCI's clock at
its deadline), with the generated gRPC client's signatures, and
`held_module()`. `ngr-agent` uses `worker_host::client::WorkerClient`, which implements the trait by
delegating, so a production call is unchanged. A client that holds the worker's module itself
(`held_module()` is `Some`) is used by the hardware harness's guarded client
(`ngr_hw_checks::guard::GuardedClient`, design 13.5): the link set-up then neither lists, connects
nor disconnects the module, a failed open never disconnects it, and its owner closes it. The default
(`None`) is the production behaviour: the job opens and closes the worker's only module.

The shell a job runs in (`vci_shell`, ADR-397) takes the job's locks and then asks a worker supply
(`vci_shell::WorkerSupply`, ADR-515) for the worker. The agent's supply, `LaunchedWorkers`,
launches the worker build for the VCI's API and owns its process, which the shell stops when the
job ends. The intake and the control-channel session are generic over the supply, and
`connect::run` uses `LaunchedWorkers` with the registration definitions' lookup. With the
`harness-worker` cargo feature, which only `ngr-hw-checks` turns on, `connect::run_with` runs the
same session with a supply, a VCI lookup and a capabilities report the caller gives, and `vci_shell::Supplied::not_owned`
builds a worker the supply keeps: the hardware harness hands every job its guarded client that
way (design 13.5 "Guarded VCI access"), and `Supplied::with_margins` the VCI's margins its profile
gives, which the job then takes instead of the defaults. The shell stops no such worker (`WorkerEnd::NotOwned`);
a job that confirmed its link closed releases its locks, and one that did not keeps them until
the agent exits (ADR-258). An agent built without the feature has neither function.

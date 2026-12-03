# ADR-521: The Agent Reports Its Capabilities on Each Connection, and the Server Delivers Only What They Allow

**Date:** 2026-12-03
**Status:** Accepted
**Affects:** design 9.5, 5.3; `api/asyncapi.yaml` (`capabilities`); `api/openapi.yaml` (`Capabilities`); `crates/shared-proto` (`control`, the earlier `Capabilities` types); `crates/agent` (`control`, a new capabilities module); `crates/server` (`job_queue`, `hub`, `control`), `crates/server/docs/ngr-server.md`; `db/migrations/`, `db/README.md`

## Context

Design 9.5 makes the agent's capabilities the contract that keeps the server from delivering a job the agent cannot run. Nothing implements it yet. `shared-proto` has a `Capabilities` type that nothing sends, as a variant of the in-process `EventBody`. `api/asyncapi.yaml` says reporting capabilities is later work. The delivery queue (ADR-476) puts a job on any connection its agent has, so a job for a VCI the agent does not have, or whose library it cannot load, fails only once the agent tries to launch the worker.

The maintainer chose the design on 2026-11-27 and 2026-12-03 from a summary of these options:

- whether a worker's availability is judged by launching it or from its files;
- which of 9.5's categories the first version fills;
- what the server does with a job the report does not allow;
- whether the server delivers before the first report.

## Decision

1. **A control message of its own, not an outbox event.** The agent sends `capabilities` on the control channel session (ADR-471). It is not numbered, not stored in the outbox and not acknowledged. Only the latest report means anything, and the agent sends a fresh one on every connection (item 3), so a lost report needs no resend. The earlier `Capabilities` types in `shared-proto` and the `EventBody::Capabilities` variant are removed. The wire types live in `shared_proto::control` with the other control messages.
2. **What the first version reports.** Its fields follow `Capabilities` in `api/openapi.yaml`, which this decision brings in line with the message:
   - `agentVersion`: the agent's package version. `protocolVersion`: the control channel's version, 1 for `ngr-control.v1`.
   - `platform`: `os` (`windows` or `linux`), `nativeArch` (the host's architecture, not the build's), `emulated` (the agent build runs under emulation, 7.1.2), and `mode` (`user` or `device`).
   - `workers`: one entry for each worker service (`j2534_0404`, `iso22900`) and each ABI the agent build can run (design 7.3 "Bundled workers"). `available` and, when not, a `reason`. Availability is judged from files and the worker is not launched. It is available when the worker binary is a regular file in the `workers` directory and, for a 32-bit ABI on a 64-bit Linux host, the ABI's program loader exists. The reasons are `workerMissing` and `runtimeMissing`.
   - `vcis`: one entry for each VCI the registration sources the agent's lookup reads name (the J2534 definitions or registry views, and the D-PDU API root file, design 7.1.1, as `RegisteredVcis` reads them). Each entry has:
     - `vciId`, its name;
     - `standard`, `j2534_0404` or `iso22900`;
     - `abi`, read from the library's header;
     - `abiInterpretation` (7.1.2);
     - `loadable`, and a `reason` when it is false or when user mode would load it despite a finding;
     - for a library that carries a trusted signature, `signer` with its `subject` and `sha256` thumbprint (ADR-278 item 3).

     Each library is judged by `ngr-library-resolver`'s `check_library` under the mode's policy, the same pre-load check the worker runs (7.2 "One resolver, checked where the library is loaded"). A VCI is loadable when its library resolves, its header names an ABI, the worker for that ABI is available, and the check passes. In user mode a check with only findings also counts, because user mode warns and loads. The reasons are `unresolved`, `ambiguous` (named by both APIs), `unknownAbi`, `workerUnavailable`, `writable`, `invalidSignature` and `unreadable`.
   - `irSchemaVersions`: the IR schema versions the agent runs, today the one `IR_SCHEMA_VERSION`.

   Extension schema versions, direct monitoring, offline execution, held state and `signatureVerifier` stay out of the first version. They come with the milestones that build them, and the server reads an absent field as "none".
3. **When it is sent.** The agent sends the report right after `hello` on every connection, before it handles anything else, and again on that connection whenever the report changes. The agent rebuilds it at each job end and every 5 minutes, and sends it only when it differs from the last one sent on the connection. Building it reads files and runs the pre-load check, so it runs on a blocking task, and the connection does not wait for a rebuild to handle other messages.
4. **The message's bounds.** A report lists at most 64 VCIs and 16 workers, and each string is at most 256 bytes. An agent with more VCIs sends the first 64 by `vciId` and logs one warning on each connection. The server treats a report out of these bounds as it treats any out-of-range value: the connection closes with 1002 (ADR-466).
5. **The server keeps the latest report.** The hub holds the report of each live connection, and it is gone when the connection ends. The server also stores the latest report on the agent's row (`agents.capabilities`, with the new `capabilities_at`) for operators and later routes. The stored report is never used to deliver.
6. **The delivery queue delivers only what the report allows.** A job is put on a connection only when all of these hold:
   - that connection has sent a report;
   - the report lists the job's `vciId` as loadable;
   - the report's `irSchemaVersions` holds the schema version of each of the job's IR documents.

   A job that fails the check is held, not failed. It stays `received`, with no delivery attempt counted, and the queue checks it again on each pass. It is delivered once a report allows it, and otherwise it expires at its start deadline (ADR-487). `POST /v1/jobs` does not check the report, since the agent may be disconnected or not yet have reported. An agent from before this decision sends no report and receives no job. That is in line with 9.5's compatibility policy before the first release.

## Consequences

- **The rollout comes in steps.** This decision lands with the message's types and its description. The agent's report and the server's store and delivery check follow in their own changes. Until the agent's change lands, the agent sends no report, and until the server's change lands, the server drops one and delivers as before.
- **A job for a VCI the agent cannot load waits until its deadline instead of failing at once.** The operator sees it `received` and then `expired`. A route or a job's detail that shows why delivery waits is later work. Until then the server logs it once per job and connection.
- **The report runs the pre-load check for every VCI at each connection, at each job end and every 5 minutes.** On Windows that includes a signature verification for each signed library. It runs off the connection's task and checks a few files per VCI, so its cost is small next to a job.
- **Loadability is a judgement, not a guarantee.** The library can change between the report and the launch, and a worker that is present may still fail to start. The launch still runs its own checks and fails the job as before. The report only keeps the server from delivering what is already known not to run.
- **The server needs no report from a disconnected agent.** A held job of such an agent waits for its next connection's report, and the expiry task bounds it as before.

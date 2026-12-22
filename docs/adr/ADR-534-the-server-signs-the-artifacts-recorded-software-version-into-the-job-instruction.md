# ADR-534: The Server Signs the Artifact's Recorded Software Version into the Job Instruction

**Date:** 2026-12-12
**Status:** Accepted (its layout version 2 replaced by version 3, which adds the kind actuatorTest, ADR-560)
**Affects:** `shared-proto` (`instruction.rs`), `server` (`jobs.rs`, migration 0020), `agent`
(`intake.rs`), `api/openapi.yaml`, `api/asyncapi.yaml`, `db/README.md`, design 11.1 and 11.2;
details ADR-268's consequence on the instruction's form; replaces ADR-461 items 2 and 4's body
version 1

## Context

ADR-268 lets a write job name the software version its image installs: the journal records it at
the job's first run, a resume that names another value ends in on-site intervention, and the
restart's state check needs it to recognise its own image and reach read-back verification. It
left the form in which the server's instruction carries the version to the server-side work.

The agent's intake built the journal setup with no version, because the signed instruction had
no field for one. A write job taken from the control channel therefore journaled none, and a
resume of such a job could not tell the intended image from the version read before the erase.

ADR-268 places the version with the image, not with the procedure: one procedure writes many
images. The server's record of an image is the `artifacts` row, which had no field for it.

## Decision

1. **The artifact record holds the version.** Migration 0020 adds `artifacts.software_version`,
   nullable `bytea` of 1 to 1024 bytes: the raw bytes the ECU answers for its software-version
   field. The ingestion of design 11.2 fills it from the vendor manifest or from the
   administrator's declaration; until that ingestion exists, nothing in the server writes it.
2. **Raw bytes, as the journal compares them.** The value is the field's bytes, in the form
   ADR-268 item 4 records and compares bytewise, so the agent passes it to the journal unchanged
   and needs no encoding rule. Text with an encoding was rejected for that reason.
3. **The signed instruction carries it.** `JobInstruction` gains `intended_software_version`, an
   optional byte string after `artifact_hash`, and the layout version becomes 2, in place of
   ADR-461's body version 1 (items 2 and 4), whose other fields keep their order. The crate's rule
   that anything the agent acts on is a new layout version applies: the agent reads only version
   2 and answers a version 1 payload with `commandRejected` and the reason
   `unsupportedVersion`. Decoding refuses a version without an artifact hash, an empty one and
   one over 1024 bytes.
4. **Job creation copies it, and refuses a named artifact without one.** `POST /v1/jobs` reads
   the named artifact's row in the read that judges its presence, writes the row's version into
   the instruction, and answers 422 with the code `ARTIFACT_VERSION_NOT_RECORDED` when the row
   has none, after `ARTIFACT_NOT_STORED` and before the instruction key; nothing is written and
   the idempotency key stays unbound. A job that names no artifact needs no version and its
   instruction names none: a `writeSettings` job without an image keeps working as before.
5. **The intake passes it to the journal.** The agent's intake sets
   `JournalSetup::intended_software_version` from the verified instruction, so the first run of a
   job taken from the control channel records it and a resume compares it as ADR-268 item 3
   decides.

## Consequences

- An agent built before this change refuses every instruction a server built after it signs, and
  the reverse; server and agent are updated together.
- Until the artifact ingestion of design 11.2 exists, a job that names an artifact can be created
  only for a row whose version was written by hand or by a test, since nothing else writes the
  column.
- A job without an artifact still journals no version. If such a job writes, a resume can never
  reach read-back verification, as ADR-268 item 5 already decides for a job that names none.
- The server decodes the instructions it stored when an agent begins an upload, downloads an
  object or an operator requests a communication log. A `jobs` row signed before this change
  holds a version 1 instruction, which no longer decodes, so those routes answer such a job with
  500. No migration rewrites the rows: their signatures cover the old bytes.
- Only job creation pairs an artifact with its version. Decoding refuses a version without an
  artifact, but accepts an artifact without a version, so the agent does not check the pairing
  itself.
- Job creation reads the artifact's row without a lock, as ADR-501 does, so a version that changes
  while a request is being judged could be judged differently by a concurrent replay of the same
  key. A recorded version is therefore written once and never changed or cleared; the ingestion
  route that writes it keeps that rule.
- A job held across this change keeps its version 1 instruction in the agent's ledger. Its
  resume refuses the recorded instruction and ends with the code `instructionNoLongerVerifies`,
  by the journal's standing (ADR-513).

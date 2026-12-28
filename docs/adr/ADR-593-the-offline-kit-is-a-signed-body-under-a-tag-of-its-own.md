# ADR-593: The Offline Kit Is a Signed Body Under a Tag of Its Own

**Date:** 2026-12-28
**Status:** Accepted
**Affects:** design 5.7.2, 11.1; details ADR-523 items 1 to 4; `crates/shared-proto` (`offline_kit`), `crates/shared-crypto` (`offline_kit`), `crates/agent` (`offline_kit`, `instruction`, `policy`, `identification`)

## Context

ADR-523 lets the server give an agent a signed kit of read-only procedures for offline use. It leaves open how the kit is signed and encoded, what bounds it has, in what order the agent checks it, and what a refusal covers. The instruction key already signs job instructions and on-site approval tokens (ADR-461, ADR-559), so a blob made for one of those purposes must not be accepted as a kit, or a kit as one of them.

## Decision

1. **Envelope and tag.** A kit travels in the job instruction's envelope (format byte 1), signed with the instruction key under the domain tag `nekoguruma offline kit`. A job instruction, an approval token and a kit never verify as one another.
2. **Body and bounds.** The body is `OfflineKit`, postcard in declaration order with version 1 first: kit ID (canonical UUID), agent ID, operator ID, issue time, expiry, run limit, optional identification plan hash, document hashes. The payload is at most 64 KiB, a string 1 to 1024 bytes, the expiry after the issue time and at most 24 hours after it, the run limit 1 to 100, the hashes strictly ascending (ADR-454), and the kit names a plan or at least one document. A value over a bound refuses the kit. It is never cut down to the bound, so the server and the agent cannot disagree on what a signed kit allows.
3. **Gate order.** The agent opens a kit in the job instruction gate's order and with its five coarse reasons (`Malformed`, `UnsupportedVersion`, `UnknownKey`, `BadSignature`, `NotForThisAgent`). The mapping from an envelope error to a reason is one function for both gates.
4. **Refusal set.** An opened kit is judged against the registration record and its own contents: the preset takes no kit (`shared`, or no preset at all); the operator is not the owner, byte for byte; a document or the plan is not served or does not hash to its name; a document does not load, a procedure fails the runner's job check under `Permission::ReadOnly` or its document declares no usable link, or the plan fails the identification checks; a document the plan names carries a procedure and is not among the kit's document hashes, since only the procedures of those hashes run from a kit and only they are judged as procedures; a procedure holds an HMI or record instruction; a procedure is marked an actuator test (ADR-558, ADR-576). The preset rule is stated for kits in its own match, apart from the operator policy of delivered jobs, which lets any operator use a `shared` agent. The HMI, record and actuator rules are the kit's alone, since a delivered job may do all three.
5. **Refused whole.** The checks run in this order: the preset, the operator, each procedure in the order of its hash, then the plan; the documents a plan names are read by the plan's own hashes and need not be among the kit's document hashes unless they carry a procedure. The first failing check refuses the kit. No part of a kit is accepted without the rest. The judgement keeps no state.
6. **Logging.** A refusal is one warning. A kit that does not open is logged with the reason, the envelope's length, the offered key fingerprint for an unknown key and the cause, and no field of the kit other than its version and length. A judged refusal is logged with the kit ID, a code and the cause's class (for a document that does not load, a link refusal or a job check, the error's own log text and its `external` part), and no operator, owner, time or digest.

## Consequences

- A new field of the kit is a new body version, which an agent of an earlier version refuses as `UnsupportedVersion`.
- A procedure that the read-only list does not cover refuses every other procedure of the same kit, so the server must build kits from procedures that pass.
- The server is to sign a kit through `OfflineKit::encode` and `shared_crypto::offline_kit::seal`, so both sides apply one set of bounds and one tag.
- The judgement covers neither expiry nor the run count, which need stored state.

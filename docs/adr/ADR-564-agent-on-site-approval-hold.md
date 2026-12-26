# ADR-564: The Agent Holds a Job for On-Site Approval Before It Looks Up the VCI, and Records the Decision Before It Reports It

**Date:** 2026-12-23
**Status:** Accepted (Decision item 3 amended by ADR-568: a cancel also queues a waiting job; the Consequence that an interrupted actuator test is resumed replaced by ADR-576; detailed by ADR-578 and ADR-579)
**Affects:** design 5.1, 5.3, 5.6, 6.3, 6.7, 11.1; `api/asyncapi.yaml`; `crates/shared-proto` (`ConfirmationLevel`, `JobInstruction` layout version 4), `crates/server` (`jobs`), `crates/agent` (`intake`, the on-site decisions file, `control`, `deadline`, `connect`), `crates/ngr-oplog` (`utc_seconds`), `crates/agent/docs/`; amends ADR-559 item 4, ADR-560 items 1 and 4, ADR-511 item 2 and ADR-513 items 3 and 14; details ADR-559 and ADR-562

## Context

ADR-559 has the agent hold a job until a person at the vehicle approves or refuses it, and ADR-562 gives the token and the event. Neither says where in the intake's checks the job is held, in what order a decision is judged, how the agent learns a job's confirmation level, or how a held job ends. ADR-560 item 4 has the agent refuse every actuator test until it can hold one.

## Decision

1. **The instruction carries the level.** Body version 4 is version 3 with `confirmationLevel` (`notifyOnly`, `gracePeriod`, `onSiteApproval`, `twoPerson`) after the kind. The server parses the job's level once, and the row's column and the signed field are that value. The agent reads only version 4: version 3 is `unsupportedVersion`, and an unknown level is `malformed`.
2. **Which jobs wait.** A job needs on-site approval when its level is `onSiteApproval` or its kind is `actuatorTest`, so that an actuator test waits whatever its level says (ADR-558). A `twoPerson` job is refused at the instruction's shape as `instructionRejected`, since the agent has no step that takes a second person's approval.
3. **The hold is the last step before the VCI.** The start deadline, the shape, the fetch, the documents and the policy come first, then the hold, then the VCI, its locks, its worker and the run. A job with no decision leaves the queue for a waiting set, with nothing reported, and the jobs behind it are served. A decision or the start deadline queues it again as a held job, so it passes ADR-513's checks of a held job once more. A later generation of the job drops the waiting one with no event.
4. **How a decision is judged.** In this order: the token's envelope opens under the trusted instruction key; its body reads; `ApprovalToken::check` for this agent, the job decided, the registered owner on the presets where only the owner may approve, and the time; then, under the waiting set's lock, the job waits and its start deadline has not passed. The time, for the token and the deadline alike, is the later of the device clock and the issue-time mark (ADR-486): a token is refused at or after its expiry with no skew allowance, one issued later than that time is not refused for it, and a token raises no mark. The job keeps its place in the waiting set while its decision is written, where neither another decision nor the deadline takes it. The first decision of a job and generation stands.
5. **Recorded before reported.** The decision is written and synced to a file of its own, `<agent-id>.on-site-decisions.v1`, not to the job's journal as ADR-559 item 4 has it, before its `onSiteDecision` event is appended to the outbox, and a second record says the event is there. A decision the outbox did not take stands and the job goes on; its event is owed, and is appended at the next start and while the agent is idle. A write that fails closes the file to further writes; the agent opens it again while idle and at its next decision or start, and a decision found there stands: its job goes on by it and its event is owed.
6. **Endings.** A refused job ends `cancelled`, decided at the head of the held-job checks. A job nobody decides ends `expired` at its start deadline. A job that has begun and holds no record of its approval is not held: it ends by its journal's standing with `internal`.
7. **Waiting is no attempt.** A dequeue of a held job records its resume attempt like any other (ADR-513 item 14), so a job whose dequeue keeps ending the agent is still bounded. Only a dequeue that puts the job in the waiting set takes its attempt back, with a further record, so restarts never end a job nobody has decided.

Rejected:

- **Blocking the serving task while a job waits.** One job would stop every other job until a person came or its deadline passed.
- **Holding before the fetch or the checks.** A person would approve a job the agent then refuses.
- **The decisions in the received-jobs ledger.** Its records have one fixed form, and a second kind of record needs a new format version and a migration.
- **Reporting before recording.** A crash between the two would leave the server with an approval the agent does not hold.
- **No attempt record for a job that has no decision.** A dequeue that ended the agent before the wait would never be bounded.
- **Ending a refused job as `failed`.** Nothing failed: a person cancelled the job.

## Consequences

- A device whose clock has stopped and that has verified no later issue time expires neither the wait nor a token. The server stops issuing tokens at the job's start deadline, but a token issued before that stays usable on such a device.
- Stored `jobs` rows signed with version 3 no longer decode, with ADR-560's consequences for the upload, download and log routes and for jobs an agent holds across the change.
- A crash between the append of the event and the record that it is there appends the event again. The server keeps the first approval time.
- An approved actuator test that is interrupted after it began is resumed like any other job (ADR-513), though ADR-558 item 5 says it is not run again by itself. This decision adds no rule for it.
- A job waiting when its deadline passes is ended only between two jobs, since one task ends jobs.
- A decision reaches the agent only through a caller of `JobIntake::decide`, such as the listener of ADR-559 item 2; without one a job that waits ends `expired`.
- A decision is taken only while its job waits, but its event can reach the server after the job has ended (a report owed past the start deadline). The server then writes the audit row and stamps the job's approval time as for any reported approval, since it does not judge the job's state (ADR-562): the event says what a person decided while the job waited.

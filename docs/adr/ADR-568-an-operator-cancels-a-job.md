# ADR-568: An Operator Cancels a Job Through the Server, and the Agent's Report Ends a Delivered One

**Date:** 2026-12-24
**Status:** Accepted (Decision items 1, 3 and 9 amended by ADR-569: permission, repeats, reopened jobs and live-run cancels; item 9 amended by ADR-576: a begun actuator test that is served again does not end `cancelled`; item 9 and the Consequence on a later run start amended by ADR-592: a run start does not hide the last completed step's state the cancel judges; item 9's positional reading replaced by section records where a journal holds any, and extended to `expired` and to the agent's own `failed`, by ADR-607; item 9 and the Consequence on a cancel after a flash plan amended by ADR-609: a rewrite journaled as complete ends `cancelled` where no section pass is open; item 9's rule for a job a restart interrupted in a section superseded by ADR-610, and items 7 and 8 amended: the cancel is held until the section is left)
**Affects:** design 5.3, 5.6; `api/asyncapi.yaml` (`CancelCommand`), `api/openapi.yaml`
(`POST /v1/jobs/{jobId}/cancel`); `crates/agent` (`intake`, `control`, `job_report`),
`crates/server`; amends ADR-461, ADR-475, ADR-511, ADR-513 and ADR-564; relies on ADR-330,
ADR-337, ADR-504, ADR-567

## Context

Design 5.6 lets a user cancel a job, held through a section that may not be interrupted. The
control channel has a `cancelCommand`, but the server sends none and the agent did nothing with
one. It was open who may cancel, what the server does with a job its agent is not connected for,
whether the command is signed like a job command (11.1), and how a job ends from each place the
agent holds it.

## Decision

### The server

1. **Who may cancel.** `POST /v1/jobs/{jobId}/cancel` takes the permission that creating a job
   takes: the Operator (`worker`) role and a place on the agent's allowed-user list. The caller
   need not be the job's creator. A caller who may not read the job (ADR-567) gets 404, a
   finished job gets 409, and an accepted request and a repeat of it get 202.
2. **A job not yet delivered** is ended `cancelled` by the server itself, in the delivery queue's
   transaction, so that it is never sent.
3. **A delivered job** is ended only by its agent's report. The server records the request,
   shows the job as `cancelRequested`, sends `cancelCommand`, and sends it again after a
   reconnect and periodically until the job ends, as it does for a communication-log request
   (5.2, ADR-508).
4. **Audit.** The audit record of a cancel is written in the transaction that records or applies
   it.
5. **The command is not signed** with the instruction key. It rests on the control channel as
   the profile protects it. On the standard profile that is WSS (design 5.3). On the local
   profile there is no TLS: the agent dials `ws://127.0.0.1:<port>`, only the server's 101
   carries its proof (ADR-504), and the server holds its listener's address unshared (ADR-504
   item 5). A party that can sit between the agent and a running server, such as an
   administrator of the device who redirects loopback or debugs a process, could write a
   `cancelCommand` after a forwarded 101. ADR-504 item 5 records that gap for every control
   frame, and the standard profile's WSS closes it. A cancel causes no write to the vehicle and
   the agent holds it through a section that may not be interrupted, so it carries no write
   authority: the most a forged one does is stop a job where it may be stopped.

### The agent

6. A `cancelCommand` for a job the agent holds (in the received-jobs ledger, with no end in the
   outcome record) is noted for that job and ownership generation, in memory only, until the job
   ends or a later generation of it is taken. Any other is ignored; a repeat only makes the agent
   look again for the job where it waits. The server's re-sending replaces persistence: a
   restarted agent learns of the cancel again.
7. **A job that has not begun ends `cancelled` with nothing sent**, wherever it is: queued (it is
   served ahead of the queued jobs that are not cancelled), being fetched or waiting for the
   server, waiting for on-site approval (it leaves the waiting set, and from the moment the
   cancel is noted a decision is refused), waiting for its locks or its worker, at its first
   step, or waiting to be served again (the wait ends). `received` is still the first event
   reported: a job whose `received` was not appended is served as a held job, which appends it
   first. A cancel outranks a start deadline that has passed, and the bound on attempts without
   progress (ADR-513 item 14). Any other refusal at the dequeue of a held job (an envelope that
   no longer verifies, an operator that is not allowed) still ends it with its own state. One
   wait is not ended: that of a job whose cancel was noted before the job was last left open.
   What left it open would meet it again at once, so it is served again after the delay, not in
   a loop.
8. **A running job** gets the run's cancel flag, which the runner takes at its next
   interruptible point and holds through a section that is not one (ADR-330, ADR-337, ADR-340).
   A run that ends as it would anyway, `completed` included, reports that end. No time bound
   applies, unlike the bound of an agent stop.
9. **A cancelled job is not resumed.** ADR-475 leaves a cancelled run open while its journal is
   one a resume would go on from; for an operator's cancel the job ends `cancelled` instead. If
   that journal had reached a flash plan (ADR-344: a transfer-start marker, or its last
   completed step or newest request intent inside a plan's range) it ends `needsOnSiteRecovery`,
   since what is left may be an interrupted transfer. That the program declares a flash plan is
   not enough. A decided or on-site standing of the journal gives its own end, as for any other
   run. A begun job the agent has not resumed yet (after a restart) is judged the same way, with
   nothing sent; where only the program can read its journal, the job is prepared first. One
   difference, as an interim rule: such a job ends `needsOnSiteRecovery`, flash plan or not,
   where it was interrupted inside an uninterruptible or a recovery-required section, so that a
   half-done section is never reported as cancelled. The journal's newest record places the
   interruption: the instruction after a completed step whose VM state is recorded, else the
   primitive of a step or of a request written ahead. A run start places none, since the start of
   a run is an interruptible point (ADR-337). The same holds for a resume that the cancel ends
   before its first step. A clean journal that holds a completed step's state therefore needs the
   program too, and its job's start deadline is judged once the program has loaded.
10. **A stop of the agent wins**, whichever of the two came first: nothing terminal is reported
    or recorded but `completed` (ADR-511 item 6), the job stays held, and the server sends the
    cancel again.

## Consequences

- Ending an interrupted section's job `needsOnSiteRecovery` is interim. The intended behaviour
  is to resume the job, finish the section and then cancel at the next interruptible point
  (ADR-330), which needs a change to the runner: every resume path takes the cancel before it
  reaches the section. Until then such a job needs a look at the vehicle.
- A section entered after the journal's newest record, with a request sent and nothing recorded
  yet (one that is safe to repeat gets no marker), is not seen: such a job ends `cancelled`. So
  does one whose later resume wrote its run start and recorded nothing more, since the run start
  is then the journal's newest state and hides the completed step's before it.
- A queued job's `cancelled` is reported when the agent's one serving task is free, so it can
  lag behind the request by the length of the running job.
- After an agent restart, a held job can start before the server's re-sent cancel arrives. The
  cancel then applies to the running job as item 8 says.
- A job cancelled with its journal resumable, after it reached a flash plan, asks for someone at
  the vehicle even where the transfer is complete. The restart's checks still read the cancel
  flag inside a flash plan (ADR-330 item 4).
- Whoever controls the control channel, or the server, can stop jobs, and on the local profile
  so can a party that can sit between the agent and the server (item 5). It cannot make the
  agent write anything by doing so.

## Alternatives rejected

- **Signing the cancel** with the instruction key, as a job command is. It would protect only
  against stopping a job, which the holder of the channel can also do by dropping it before a
  start deadline, and it needs a signed body, a version and replay rules.
- **Refusing a cancel while the agent is offline.** The operator would have to watch for the
  agent to return, and a queued job could start in between. The request is recorded and sent
  again instead.
- **Letting only the creator cancel**, or anyone who may read the job. The creator may not be
  there when a job has to stop, and reading is allowed to people with no role to act on a
  vehicle.

# ADR-568: An Operator Cancels a Job Through the Server, and the Agent's Report Ends a Delivered One

**Date:** 2026-12-24
**Status:** Accepted
**Affects:** design 5.3, 5.6; `api/asyncapi.yaml` (`CancelCommand`), `api/openapi.yaml`
(`POST /v1/jobs/{jobId}/cancel`); `crates/agent` (`intake`, `control`, `job_report`),
`crates/server`; relies on ADR-330, ADR-337, ADR-461, ADR-475, ADR-511, ADR-513, ADR-564,
ADR-567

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
5. **The command is not signed** with the instruction key. It rests on the authenticated control
   channel (TLS and the session token). A cancel causes no write to the vehicle and the agent
   holds it through a section that may not be interrupted, so it carries no write authority: the
   most a forged one does is stop a job where it may be stopped.

### The agent

6. A `cancelCommand` for a job the agent holds (in the received-jobs ledger, with no end in the
   outcome record) is noted for that job and ownership generation, in memory only. Any other is
   ignored, and so is a repeat. The server's re-sending replaces persistence: a restarted agent
   learns of the cancel again.
7. **A job that has not begun ends `cancelled` with nothing sent**, wherever it is: queued (it is
   served ahead of the queued jobs that are not cancelled), being fetched or waiting for the
   server, waiting for on-site approval (it leaves the waiting set, so a later decision finds
   nothing), waiting for its locks or its worker, or waiting to be served again (the wait ends).
   A cancel outranks a start deadline that has passed by the time the job is served.
8. **A running job** gets the run's cancel flag, which the runner takes at its next
   interruptible point and holds through a section that is not one (ADR-330, ADR-337, ADR-340).
   A run that ends as it would anyway, `completed` included, reports that end. No time bound
   applies, unlike the bound of an agent stop.
9. **A cancelled job is not resumed.** ADR-475 leaves a cancelled run open while its journal is
   one a resume would go on from; for an operator's cancel the job ends `cancelled` instead. If
   the program declares a flash plan it ends `needsOnSiteRecovery`, since what is left may be an
   interrupted transfer. A decided or on-site standing of the journal gives its own end, as for
   any other run. A begun job the agent has not resumed yet (after a restart) is judged the same
   way, with nothing sent; where only the program can read its journal, the job is prepared
   first.
10. **A stop of the agent wins**, whichever of the two came first: nothing terminal is reported
    or recorded but `completed` (ADR-511 item 6), the job stays held, and the server sends the
    cancel again.

## Consequences

- A queued job's `cancelled` is reported when the agent's one serving task is free, so it can
  lag behind the request by the length of the running job.
- After an agent restart, a held job can start before the server's re-sent cancel arrives. The
  cancel then applies to the running job as item 8 says.
- A job with a flash plan that is cancelled with its journal resumable asks for someone at the
  vehicle even where the transfer is complete. The restart's checks still read the cancel flag
  inside a flash plan (ADR-330 item 4).
- Whoever controls the control channel, or the server, can stop jobs. It cannot make the agent
  write anything by doing so.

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

# ADR-573: The Job Screens Poll With an Idle Stop, Keep the Job ID in the URL Fragment and Show a Result as Its Values

**Date:** 2026-12-25
**Status:** Accepted (Decision item 1 revised by ADR-595: the form also creates actuator-test jobs)
**Affects:** design 9.6, 13.4; `web/` (`src/job-form.ts`, `src/job-view.ts`, `src/poller.ts`, `src/route.ts`, `src/result.ts`, `e2e/`)

## Context

The reference UI (ADR-566) has to create a job, follow it, cancel it and show its result. The
server has routes for each (ADR-477, ADR-567, ADR-568, ADR-570, ADR-571). It has no route that
lists jobs, no event stream (design 10.4), and no dataset: a result is the agent's own JSON.
Every authenticated read refreshes the operator's session (ADR-469), so a screen that reads on a
timer would keep an unattended session from ever going idle (design 6.4).

## Decision

The maintainer confirmed the design on 2026-12-25.

1. **Acquisitions only.** The form creates `acquire` jobs: an online agent, one of its VCIs, one
   stored document that is not an actuator test, and an optional VIN. There is no start-deadline
   field.
2. **Polling.** The job view reads the job every 2 seconds until the server changes it no more:
   `completed`, `failed`, `cancelled`, `preconditionFailed`, `expired` with a failure code and
   `needsOnSiteRecovery` with `notHeldByAgent` are final. An `expired` without a failure code
   and any other `needsOnSiteRecovery` have ended, so they cannot be cancelled, but a later
   report of the agent replaces them (ADR-520 items 4 and 6), so they are read on. It reads
   nothing
   while the page is hidden (Page Visibility), and nothing after 15 minutes without user input
   (pointer, key or wheel events), until the operator presses Resume or cancels the job. A page that is shown again
   resumes by itself, unless the 15 minutes have passed by then: showing a window is not proof
   that anyone is at it, but a short change of tab must not need a button press. Input after the
   limit does not restart the reads, so that the stop is visible before anything goes on.
3. **The job in the URL fragment.** `#job=<id>` shows a job. The fragment is not sent to the
   server, needs no server-side routing, and lets a reload or a bookmark find the job while
   there is no job list.
4. **The result as values.** A result that reads as a virtual machine state is shown as its
   stack, globals and locals, bytes as hexadecimal and printable ASCII, with the JSON as
   received in a collapsed `<details>`. A result of any other shape, or one holding an integer
   a JavaScript number cannot hold exactly, is shown as JSON only. The UI does not interpret the
   values (which identifier a response answers is the document's knowledge), and it puts
   everything into the page as text. To keep the page usable with a large result, it holds at
   most the first 200 values, the first 4096 bytes of each and the first 100 000 characters of
   the JSON; the download gives the whole result.
5. **One key until an answer.** While it is not known whether a creation made a job (no answer,
   a server error or an unreadable answer), every request of the form goes out under that
   creation's idempotency key, so that an edit and a second press cannot make a second job
   (ADR-477). The server refuses an edited request with 422 if the job was made, and the form
   offers to send the unanswered request again. A definitive answer to that request frees the
   key.

Alternatives rejected:

- **The event stream (`/ws/v1`).** The server does not serve it. Building it belongs to the
  job-state feed, which is separate from the change feed of acquired data (design 4.4).
- **A fixed time limit on polling**, whatever the user does. It would stop a screen someone is
  watching.
- **Path routes** (`/jobs/<id>`). The server answers the UI's files only; a path without a file
  would need a fallback rule in the server.
- **Decoding by the IR document**, showing named values. That is the dataset's work, which is not
  designed (ADR-571).

## Consequences

- A change to a job shows up to 2 seconds late, and each open job view costs a request every 2
  seconds.
- The 15-minute stop is the browser's rule: it lets the server's 30-minute idle logout run, and
  nothing on the server enforces it.
- The result view depends on the agent's run format (ADR-571) until datasets are served.
- A job's ID is kept only in the address. A user who loses it cannot find the job in the UI.

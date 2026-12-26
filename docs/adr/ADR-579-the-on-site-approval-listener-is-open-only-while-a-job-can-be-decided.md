# ADR-579: The On-Site Approval Listener Is Open Only While a Job Can Be Decided, and Answers One Route

**Date:** 2026-12-26
**Status:** Accepted
**Affects:** design 5.2, 5.7.1, 6.3, 6.8, 12, 16.3; `api/asyncapi.yaml` (`localOffline`); `crates/agent` (`intake::listener`, `connect`), `crates/ngr-server-harness` (`agent`); amends ADR-559 item 2 and details ADR-564 and ADR-578; relies on ADR-580

## Context

ADR-559 has the browser on the agent's device give on-site approval to the agent over loopback, on a listener that is open only while a job waits. ADR-564 gives the hold and `JobIntake::decide`, ADR-562 the token, ADR-580 the decision the token names, and ADR-578 the port. This decides the listener itself.

## Decision

1. **Plain HTTP on `127.0.0.1`, on the registered port** (`Record::registered_local_port`, ADR-578), never the installation file's present value.
2. **Open while a job can be decided.** The listener is bound while the waiting set holds a job that is before its start deadline and has no cancel noted, and closed when it holds none. It does not depend on the control connection, so a dropped connection does not close it. It looks every 250 ms. A request being answered when the port closes is answered. This amends ADR-559 item 2: the listener opens once the job waits for the decision, not when it is delivered.
3. **A port that cannot be bound** is warned about once for the time a job waits, and tried again every 3 seconds. The job goes on waiting.
4. **One route**, `POST /v1/jobs/{jobId}/on-site-decision`, with the body `{"token"}`: the token as the server's approval-token answer has it (base64), which names the decision, approve or refuse (ADR-580). No other field is taken. `jobId` is a canonical UUID: any other spelling of the path (upper case, percent-encoded, not a UUID) is no route, 404. The token is judged by `JobIntake::decide`, as ADR-564 item 4 has it.
5. **The request guard** is `ngr_local_guard::decide` (ADR-456) with the listener's port, the origin in the registration record as the one allowed origin and `Origin` required. A request without `Ngr-Request: 1` is 403: a page of another origin can set that header only after a preflight, which answers the allowed origin only, with `POST`, `content-type` and `ngr-request`, and no credentials. Together with the signed token this is the CSRF protection; there is no CSRF token.
6. **Answers.** 204 when the decision is taken; 409 `NOT_WAITING` when the job does not wait; 403 `TOKEN_EXPIRED` for an expired token; 403 `TOKEN_REFUSED` for any other token the agent does not accept, except one that names another agent, which is 409 `NOT_WAITING` (`ApprovalRefusal::OtherAgent`): the agents of several accounts can share one port (ADR-578), so the page's request may have reached another account's agent, and the page is to ask again until its own agent holds the port. A decision the agent cannot record, or one given while it stops, is 503 `UNAVAILABLE`, and a decision whose task failed, so that it may or may not stand, is 500. Errors are problem documents as the server's.
7. **Bounds.** A body over 8 KiB is 413. One connection carries one request; at most 16 connections are served at once, and a request's head and body each have 10 seconds to arrive. Once the body is read, `JobIntake::decide`, which syncs a file and reports the decision, has no time bound, so a hung disk holds the request's connection permit.
8. **The token is never logged.** A request is logged by job ID and status.
9. **Another program on the port is an accepted risk in M4.** While no job waits nothing holds the port, and any program on the device can take it and keep it. While the agent holds it, no other process can bind it beside the agent: tokio's bind sets no `SO_REUSEADDR` on Windows, where a same-account reuse bind of a listener so bound was refused (ADR-504). The browser then posts the token to that program, and `Origin` and `Ngr-Request` are no barrier to a program that is not a browser. The token names the decision (ADR-580), so for one job and agent the program cannot make a decision the person never chose, and it cannot forge a token or use one for another job or agent. It can withhold the token until the job expires, or delay it within its 5 minutes; deliver either of two still-valid tokens where the person changed their mind within 5 minutes; and answer the page as though it had taken the decision. A person who approved and changed their mind can cancel the job through the server, which the program cannot intercept. ADR-580's consequences give the limits of these, the ownership generation the token does not name among them. The check that does not pass through the server, which ADR-559 item 5 asks for before firmware writes, is to cover this too.

Rejected:

- **A listener open whenever the agent runs**, to keep the port from other programs. ADR-559 rejected it for the larger opening.
- **Telling the server or the page that the port is taken.** The server cannot act on it, and the page already sees a request that is refused or answered wrongly.
- **Binding only when a job is delivered and closing only on a decision.** A job can also leave the waiting set by its deadline, a cancel or a later generation.
- **Extending `ngr_local_guard` with the custom header.** The server's listeners require none.
- **`axum::serve`.** It has no limit on how long a request takes to arrive.

## Consequences

- A job that the agent has not yet put in the waiting set, because another job runs before it, has no listener: the page gets a refused connection, which it is to treat as `NOT_WAITING`, as not yet waiting.
- Where the agents of several accounts share one installation file (ADR-578), one holds the port at a time. The others' pages reach it and are answered `NOT_WAITING`, since their tokens name another agent; the pages are to ask again, and their agents bind once it lets the port go.
- A hardware check's session opens no listener, so a job that needs approval there ends `expired`.
- The server's Content-Security-Policy for the UI allows connections to its own origin only, so the page cannot reach the listener unless `connect-src` also allows that origin.

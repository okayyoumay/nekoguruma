# ADR-548: A User-Mode `connect` on Windows Stops at the End of the Session Through a Hidden Window

**Date:** 2026-12-18
**Status:** Accepted (the Consequence that the installer's login entry is separate work is done by ADR-549)
**Affects:** design 6.5, 6.7; `crates/agent` (`session_end.rs`, `connect.rs`'s `stop_signal` and `windows_stop`, `Cargo.toml`'s
`windows-sys` features, `main.rs`'s help, `docs/ngr-agent.md`), `crates/agent/src/control/tests.rs`,
`crates/agent/src/connect/tests.rs`

## Context

A `connect` outside the service control manager stops on Ctrl-C, Ctrl-Break or the console
closing, and the stop sends Close 1001 before the process exits. When the user logs off or the
machine shuts down, Windows tells console processes through the logoff and shutdown console
events, but only those that have not loaded `user32.dll`; the agent loads it through
`shell32.dll`, which it calls for the known folders. Such a process hears of the session's end
only as a window: Windows sends `WM_QUERYENDSESSION` and then `WM_ENDSESSION` to each top-level
window, and may end the process once `WM_ENDSESSION` has been answered. Without a window the agent
was ended with the session and the server saw the connection drop with no Close.

A device-mode agent runs under the service control manager (ADR-543), which reports the
pre-shutdown notification as a stop; this ADR is about every other run.

## Decision

1. **A hidden top-level window on a thread of its own.** Every `connect` outside the service
   control manager (`stop_signal` on Windows) registers a window class, makes a window of it with
   no parent and without `WS_VISIBLE`, and runs its message loop on a new thread. The window is
   top-level, not message-only, since the session-end messages are broadcast to top-level windows
   only. A window that cannot be made fails the command like a signal handler that cannot be
   installed (exit 1). No console handler for the logoff and shutdown events is added: they never
   arrive at this process.
2. **The stop starts on `WM_ENDSESSION` with wParam TRUE.** `WM_QUERYENDSESSION` is answered with
   consent and starts nothing, since another application may still cancel the logoff or shutdown
   and the session would then be closed for nothing. `WM_ENDSESSION` whose wParam is TRUE starts
   the same stop a signal causes; one whose wParam is FALSE (the end was cancelled) changes
   nothing. A close the Restart Manager asks for while the session goes on (an installer
   replacing a file the agent holds, `ENDSESSION_CLOSEAPP` in lParam) arrives the same way and is
   treated the same: the process is to end either way, and a Close is better than a cut
   connection. An agent started at login then stays down until the next login or a manual start.
3. **`WM_ENDSESSION` is held at most 4 seconds.** The window procedure returns once the stop is
   done or after 4 seconds, whichever comes first, so that Close 1001 is on the wire before
   Windows may end the process, and so that a stop that hangs does not keep Windows waiting past
   the point where it offers the user to end the application. The stop future returned by
   `stop_signal` owns the window, and the command drops it only when `run` returns, after the
   session's Close and the waits for the intake and the uploader; dropping it releases the held
   message and closes the window. Its bound is the stop's own (`STOP_BOUND` and the Close's 15
   seconds), longer than 4 seconds, so a slow stop is cut by the session's end and the server
   sees the connection drop, as before.

## Consequences

- The server sees Close 1001 at a user's logoff or a shutdown when the stop finishes within the
  4 seconds, which a live connection's Close does.
- A job the user-mode agent is serving at the end of the session is left open, as with any other
  stop.
- The core-windows job checks the window in-process. One test finds the window among the
  top-level windows, sends it the two messages, checks that neither the query nor a cancelled end
  starts a stop or is held, and sees the session it stops on the real end send Close 1001 to the
  test server while the message is held. Another passes the stop future `stop_signal` builds to
  the command's own steps and sees the message return only after they have returned. A real
  logoff is not exercised by CI.
- Starting the agent at login in user mode (the installer's login entry) is separate work; this
  decision applies to an agent started at login as much as to one started by hand.

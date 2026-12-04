# ADR-522: A Debug Agent Cuts and Slows Its Own Connections for Network-Fault Tests

**Date:** 2026-12-04
**Status:** Accepted
**Affects:** design 13.4; `crates/agent` (`control::dial`, a new `fault` module), `crates/agent/docs/ngr-agent.md`

## Context

Design 13.4 asks for tests that cut and slow the link between the agent and the server during a
job, and milestone M3 makes one an exit criterion: an acquisition job and a configuration write
job each run once across the faults, the write job is not reissued, and every event the agent
sent is stored once the link is back (design 5.3). The design named Toxiproxy or a similar
proxy between the two.

A TCP proxy cannot sit in front of the local profile. Its server answers only requests whose
Host is its own `127.0.0.1` port (design 13.3), and its answer proof rests on nothing else
listening there (ADR-504 item 5). A proxy on another port fails the Host check, and one on the
server's address would break the proof. The end-to-end reconnection test stops and restarts the
server instead (ADR-520), which covers a cut but not a slow link, and a restart is not a cut seen
while both sides keep running.

The maintainer chose among three ways in on 2026-12-04:

- faults inside the agent's transport, in debug builds only;
- a test-only listen address for the server (for example `127.0.0.2`, with a real proxy on the
  server's port), which needs a test exception to the answer proof and another route for the data
  channel;
- waiting for the standard profile, which has no Host pin, and changing the M3 exit criterion.

## Decision

1. **Where.** Every connection the agent opens to the server or to the object server goes
   through one dial (`control::dial::LoopbackPorts`, ADR-471, ADR-493 item 13): the control
   channel, the downloads and the uploads. In a debug build, that dial applies the faults of a
   file; the server, its listener and the trust boundary are unchanged. Registration, which runs
   before any job, does not go through it.
2. **How a test turns faults on.** The debug-only variable `NGR_AGENT_NET_FAULT_FILE` names a
   file the test rewrites while the agent runs, as `sim-vci` takes its control directory. A
   missing or empty file means no fault. A release build has neither the variable nor the code.
3. **What a fault does.** A line is `<port> cut`, `<port> delay <milliseconds>`, or either with
   `*` for every port, so a test can cut the control channel and leave the object server alone,
   or the other way round.
   - A cut refuses each new connection to the port and makes an open one fail its next read,
     write or flush with a reset. A connection that failed stays failed after the cut is lifted,
     as a reset connection does, so the agent's own reconnection is what restores the link.
   - A delay holds back each read and each write on a connection to the port by that long, so the
     server sees a slow peer. The longest delay for a port counts, and a cut wins over a delay.
   - Bandwidth limits and corrupted bytes are not modelled: TCP does not deliver corrupted bytes,
     and the time a transfer takes is what a delay already changes.
4. **When a change takes effect.** Each connection rereads the file at most every 20 ms, on its
   own I/O, and an operation that waits (on the peer, or out a delay) is woken every 20 ms to
   look again; each connect reads it too. A change therefore applies within about that time, on
   an idle connection as well (the control channel between heartbeats), and a delay shortened or
   lifted, or a cut written, reaches an operation that is already waiting out a delay. A delay is
   counted from when the operation began waiting, against the delay the file names now. A line the parser does not take is ignored with a warning in the agent's log.
5. **The tests.** The fault layer has unit tests of its own. The M3 tests run the real agent, the
   worker and the simulated VCI against a local server, and turn the faults on during an
   acquisition job and during a `writeSettings` job.

## Consequences

- The faults are what the agent's side of a connection sees, not what a network does between two
  hosts: a delay applies to each read and write call rather than to each packet, and a cut is
  seen by the agent at once and by the server only when its next read or write fails, or its
  idle limit passes. The server-side reactions the tests need (a closed control channel, a
  connection that goes quiet, an upload that stops part-way) all follow from that.
- A test that needs a fault on the server's side only, such as the server dropping a connection
  while the agent keeps writing, still has to make the server do it (for example by stopping
  it, as the ADR-520 test does).
- The standard profile, once it exists, can be tested through an ordinary proxy as well; this
  layer does not stand in the way.
- The tests depend on the debug build, as the other debug-only overrides of the agent do
  (`NGR_AGENT_STATE_DIR`, and `NGR_J2534_DEFINITION_DIR` of ADR-282).

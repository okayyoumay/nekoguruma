# ADR-519: The J2534 Worker Calls Its Library From One Dedicated Thread

**Date:** 2026-12-01
**Status:** Accepted
**Affects:** `crates/j2534-0404-service` (`src/service.rs`, `src/service/native.rs`, `src/service/events*.rs`, `src/service/rpc_*.rs`, `src/service/discovery.rs`), `docs/j2534-0404-architecture.md`, `crates/j2534-0404-service/docs/implementation-notes.md`; ADR-110, ADR-189, ADR-235, ADR-518

## Context

SAE J2534-1 (v04.04) clause 6.2 limits the application to one thread for its communication with
the vendor library. ADR-518 read that as a ban on concurrent calls, which the handle's `!Sync`
marker and the service's `Arc<Mutex<_>>` enforce, and left open which thread makes the calls.

The worker makes them on its tokio runtime's worker threads, wherever the awaiting task happens to
run. A native call is a blocking foreign call, and a vendor library may take as long as its device
needs. While one call is held, its runtime thread can neither run other tasks nor drive the
runtime's timers and I/O, so a held call can stall unrelated requests and timeouts of the same
worker. The service's implementation notes record a test that hung about one run in thirty for
this reason: a connect blocked in the mock held the thread that last drove the timers, and the
timer the test waited on never fired. They name the move of native calls to a dedicated thread as
the standing item.

ADR-189 met the problem for one call only. `BECOME_MASTER` can wait about two seconds, so it runs
in `spawn_blocking` and takes the `api` lock with `blocking_lock`. Every other native call stayed
inline on a runtime thread, and `spawn_blocking` does not satisfy the strict reading of clause 6.2
either, since its pool threads change from call to call.

## Decision

1. **One thread owns the library.** A named OS thread loads the library, runs every native call,
   and drops the `J2534Api0404` handle when its last sender is gone. The handle is never used on
   another thread. Because `&J2534Api0404` is not `Send` (ADR-518), a result that is `Send` cannot
   carry a reference to the handle off the thread; the compiler checks the confinement.
2. **A job-based entry point under the same fence.** `NativeApi::call(&mut self, f).await` sends
   `f: FnOnce(&J2534Api0404) -> R + Send + 'static` to the thread and returns its result. It is
   the only route to the library; there is no per-method facade. The field keeps its name and
   type shape, `api: Arc<Mutex<NativeApi>>`, and the tokio mutex stays: it is the service's fence
   and keeps the lock order of ADR-110 (`api` before `logical_links`, and `shared_channels`
   outermost). `call` takes `&mut self`, so a sequence of calls under one guard stays atomic across
   awaits. Helpers that mix native calls with state the caller holds become async over
   `&mut NativeApi`; leaf helpers with owned arguments run whole inside one job.
3. **Every native call is treated as blocking.** The calls that can run long, and what bounds them:

   | Call | Bound |
   |---|---|
   | `PassThruReadMsgs`, `PassThruWriteMsgs` | the timeout argument, which the worker passes as 0 (no wait), except in the J1850 probe, which writes and reads with a window taken from `CP_P2Max` (default 500 ms, no upper clamp, two candidates) (J2534-1 7.2.5, 7.2.6) |
   | `FIVE_BAUD_INIT`, `FAST_INIT` | the whole initialisation sequence on the bus (J2534-1 7.3.5, 7.3.6) |
   | `SET_DEVICE_CONFIG` | up to 10 seconds for the non-volatile parameters (J2534-2 18.4.2) |
   | `BECOME_MASTER` | up to 2 seconds in polling mode (J2534-2 11.3.3.2) |
   | `REQUEST_CONNECTION`, `TEARDOWN_CONNECTION`, `PROTECT_J1939_ADDR` | non-blocking by the specification; the answer arrives as an indication (J2534-2 19.3.3.2, 19.3.3.3, 16.3.3.2) |
   | `PassThruOpen`, `PassThruConnect` and the rest | no bound in the specification; one device round trip |

4. **Handlers are detached from the client.** Each gRPC method spawns its body and awaits the join
   handle, so a client that cancels (the agent's per-call deadline) cannot cut a sequence of native
   calls between a call's return and the bookkeeping that follows it. A job that is queued or
   running always runs; if its caller is gone, the result is dropped. ADR-235 item 4 already
   assumes that a worker call can finish after the caller's deadline.
5. **Panics resume in the caller.** The thread catches a panic per job, survives it, and the
   caller resumes the payload with `resume_unwind`, which is what an inline call did.
6. **`BECOME_MASTER` and shutdown.** `call` replaces `spawn_blocking` and `blocking_lock` for
   `BECOME_MASTER`; `shared_channels` is still released first. The in-flight guard of ADR-189 is
   created before the `api` lock is awaited and moves into the job, so it clears when the job ends
   or when it was never submitted. The handle has no `Drop` that closes the device, so the
   shutdown task submits "disconnect all, then close" as one job and holds its stop-signal
   receiver until the job ends. The launcher's `stop` waits, up to 3 s, until every receiver of
   the signal is dropped, because the process would otherwise exit while the native thread is
   inside `PassThruDisconnect` or `PassThruClose` and cut the close off (an inline call used to
   keep the runtime's teardown waiting for it). The bound is fixed for now and leaves room inside
   the agent's 5 s stop grace. The thread itself is still not joined: waiting for it would put
   the runtime's teardown behind a native call, the hang the GM UART test records. A call that never returns is recovered by the worker's host (its
   deadline, the stop with a grace period, then the kill), as today.

## Consequences

- A held native call no longer stalls the runtime's timers or I/O, and the worker meets clause 6.2
  in its strict reading. Each call pays one thread hand-off; timing-sensitive tests on Windows are
  the place to look for its cost.
- A native call still holds the `api` lock for its duration, and the lock still serialises every
  other native call, as ADR-189 accepted for `BECOME_MASTER`.
- A closure given to `call` runs on the native thread, never on the caller's thread, so it cannot
  borrow the caller's state; it takes owned or `Copy` values and returns an owned result.
- A handler's body runs as its own task, so a client's deadline no longer drops a handler in the
  middle of a multi-call sequence; the work finishes and its answer is discarded. A panic in a
  body resumes in the handler.
- Two choices are deferred as backlog items: clamping the J1850 probe's read window (and deciding
  whether any other non-zero native timeout is allowed), and releasing the outer state locks
  (`shared_channels`, `logical_links`) during long calls as `BECOME_MASTER` does.
- Two tests in `tests/grpc_mock/ffi_thread.rs` hold a connect in the mock. One checks that an
  unrelated request and a runtime timer still complete on a single-thread runtime; the other
  checks that a client that drops the held connect still gets it completed and recorded, and that
  stopping the service closes the device before the process exits, or after the 3 s
  bound at the latest.

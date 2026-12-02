# ADR-518: The j2534-0404 Wrapper Handle Is Send and Not Sync

**Date:** 2026-12-01
**Status:** Accepted (the thread that makes the calls is fixed by ADR-519)
**Affects:** `crates/j2534-0404` (`src/lib.rs`), `crates/j2534-0404-service` (`src/service/`); ADR-502, ADR-517

## Context

SAE J2534-1 (v04.04) clause 6.2 limits the application to a single thread for its communication
with the vendor DLL. A J2534 library is not assumed to accept concurrent calls.

`J2534Api0404` was `Send` and `Sync`, so safe code could share `&J2534Api0404` across threads and
call into the library from all of them. Only `j2534-0404-service` kept the calls apart, by holding
the handle in an `Arc<Mutex<_>>`; the type itself did not.

ADR-517 keeps the D-PDU API counterpart, `DPduApi`, `Sync`: ISO 22900-2:2022 clause 8.1.1 requires
an implementation to support multi-threaded operation by one client. J2534 has no such rule.

## Decision

`J2534Api0404` holds a `PhantomData<Cell<()>>` marker, which makes it `!Sync` and leaves it
`Send`. A shared handle must go through a lock, as the worker's `Arc<Mutex<_>>` does.

The type has no thread affinity. Read strictly, clause 6.2 could also pin the communication to one
particular thread; this decision reads it as forbidding concurrent calls, which the type now
enforces, and leaves which thread makes them to the caller. ADR-519 then pins the worker's calls
to one dedicated thread, which also meets the strict reading. The change is unconditional, unlike ADR-517's `serialized-calls` feature: the
worker already serialises its calls, so it needs only the reference change below, and no other
crate shares the handle.

`j2534-0404-service`'s async helpers that held the handle across an `.await` took
`&mut J2534Api0404` from the mutex guard, since a shared reference to a type that is not `Sync` is
not `Send` and their futures must be. Since ADR-519 they take `&mut NativeApi`, which sends each
call to the thread that owns the handle; helpers that do not await while holding it take
`&J2534Api0404` inside the job.

A compile-time assertion keeps the type `Send`, and two doctests on the type show that it is
`Send` and that it is not `Sync`.

## Consequences

- The compiler, not a convention, rejects code that shares one handle between threads without a
  lock.
- In `j2534-0404-service`, a helper that awaits while it holds the handle takes it by unique
  reference, which also shows in its signature that it has the library to itself.
- A caller that wants to call from several threads takes a lock around the handle; a `Mutex` makes
  `Mutex<J2534Api0404>` `Sync`.

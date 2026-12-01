# ADR-518: The j2534-0404 Wrapper Handle Is Send and Not Sync

**Date:** 2026-12-01
**Status:** Accepted
**Affects:** `crates/j2534-0404` (`src/lib.rs`), `crates/j2534-0404-service` (unchanged); ADR-502, ADR-517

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

The type has no thread affinity: clause 6.2 limits how many threads talk to the library, and the
type enforces that calls do not overlap, not which thread makes them. The change is unconditional,
unlike ADR-517's `serialized-calls` feature, because removing `Sync` here breaks no crate that
already serialises its calls.

A compile-time assertion keeps the type `Send`, and two doctests on the type show that it is
`Send` and that it is not `Sync`.

## Consequences

- The compiler, not a convention, rejects code that shares one handle between threads without a
  lock.
- `j2534-0404-service` needed no change.
- A caller that wants to call from several threads takes a lock around the handle; a `Mutex` makes
  `Mutex<J2534Api0404>` `Sync`.

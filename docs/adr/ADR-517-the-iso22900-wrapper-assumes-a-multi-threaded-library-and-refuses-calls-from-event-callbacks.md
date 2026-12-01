# ADR-517: The iso22900 Wrapper Assumes a Multi-Threaded Library and Refuses Calls From Event Callbacks

**Date:** 2026-11-30
**Status:** Accepted
**Affects:** `crates/iso22900` (`src/lib.rs`, `src/events.rs`, `src/library.rs`, `src/item/data_item.rs`, `Cargo.toml`, `tests/callback_lifecycle.rs`), `crates/iso22900-service` (unchanged), `.github/workflows/ci.yml`, `CLAUDE.md`, design 3.4 and 10.2; ADR-502

## Context

`DPduApi` is `Sync`, and `iso22900-service` and the tests call one instance from several threads,
so every call into the vendor library relies on the library accepting concurrent calls. The
`// SAFETY:` comments of the handle-only calls did not say so.

ISO 22900-2:2022 clause 8.1.1 (9.1.1 in the 2009 edition) requires an implementation to support at
least one client with asynchronous, multi-threaded operation; support for several clients is
optional. This crate is that one client: one `PDUConstruct` per loaded library, and any number of
its threads calling the library. The assumption rests on that clause alone. Annex I's cases with
several clients are vendor-specific (I.6.1) and are not relied on; the one `PDUConstruct` and
`PDUDestruct` per instance and the one callback per object that Annex I.6.2.4 shows for a process
are consistent with how this crate uses the library, not the basis for it.

Clauses 8.2.4.2 and 8.4.22.1 say the event callback runs on a thread of the D-PDU API (the
callbacks of different links may run at the same time on different library threads), and that the
only API function the application may call from inside it is `PDUGetEventItem`.

SAE J2534-1 (v04.04) clause 6.2 has the opposite rule: an application makes all its calls into the
DLL from a single thread. That is why the J2534 worker funnels its calls into one thread (design
3.4, 10.2).
The J2534 wrapper's type, unlike `DPduApi`, is `Send` and not `Sync` (ADR-518).

The wrapper did not stop a callback from calling methods that the standard forbids there. Some of
them would also hang: the callback runs under the callback registry's lock, which
`register_event_callback` and `unregister_event_callback` take. A callback could also drop the
last handle to the `DPduApi` (for example by upgrading a weak reference), which would run
`PDUDestruct`, unload the library and free the callback context on the library's own thread while
that thread still uses them.

## Decision

1. `DPduApi` stays `Send` and `Sync`. Its rustdoc states the assumption: calls from several
   threads on one instance rely on the vendor library meeting clause 8.1.1, and a library that does
   not is defective. The `// SAFETY:` comments of the calls cite that rustdoc.
2. A thread-local names the instance (the address of its callback context) whose registered
   callback the thread is running; `dispatch_event_callback` sets it for the duration of the
   callback with a drop guard that restores the earlier value. Every `DPduApi` method that calls
   the library or takes the registry lock, except `get_event_item`, returns the new
   `DPduApiError::CalledFromEventCallback` on a thread running a callback of that same instance,
   without calling the library. The rule is per instance: a callback of one instance may call
   another instance, which is another library load. `DPduApi::new` refuses nothing.
3. `Drop for DPduApi` on a thread running a callback of that instance cannot return an error and
   must not run `PDUDestruct`, unload the library or free the callback context. It logs an error
   and leaves the instance constructed: the library and the context are leaked (they are held in
   `ManuallyDrop`).
4. The `serialized-calls` feature (off by default) adds a `Mutex<()>` and holds it around every
   library call, `PDUDestruct` and `PDUDestroyItem` included, so that outside event callbacks at
   most one thread is inside the library. A worker enables it with, for example, `cargo build -p
   iso22900-service --features iso22900/serialized-calls`. It does not make `DPduApi` `!Sync`:
   Cargo unifies features across a build, so a feature that removed `Sync` would break any other
   crate in the same build. A compile-time assertion keeps the type `Send + Sync` in both
   configurations. `get_event_item` and the drop of an item it returned take no lock on a thread
   running a callback of the instance: the thread holding the lock may be in a library call that
   waits for the callback, and waiting there would deadlock. Calls made from inside a callback are
   therefore not serialized with the others. Outside a callback `get_event_item` takes the lock
   like the others. The mutex guards no data, so a poisoned lock is taken as it is.
   The lock is not reentrant, so no caller-supplied code runs while it is held: a caller's
   iterator (`get_resource_status`) is consumed before the lock is taken, and a callback that a
   call replaces or removes (`register_event_callback`, `unregister_event_callback`,
   `destroy_com_logical_link`, `module_disconnect`) is dropped after the lock and the callback
   registry's lock are released, since its `Drop` may call the same instance.
5. `iso22900-service` keeps its own mutex around the `DPduApi`; its behaviour does not change.
   The new error variant reaches it only as an unexpected runtime error, and it maps to the same
   internal-error status as the other variants it has no special case for.

## Consequences

- The standard's requirement is written once, on `DPduApi`, and the default build has no extra
  cost. A vendor library that fails the requirement is switched on by building with
  `serialized-calls`; nothing detects the need at run time. CI builds and tests the feature on
  Linux and type-checks it for the worker targets.
- A callback that calls anything but `get_event_item` now gets an error instead of undefined
  behaviour or a deadlock. Dropping an item returned by `get_event_item` inside a callback calls
  `PDUDestroyItem`, which the standard does not list as permitted but which the item needs.
- A callback that drops the last handle leaks the library and its context for the life of the
  process, and the library is never destructed; the error log names the cause.
- With `serialized-calls` a slow library call blocks every other thread's calls, including those
  of other links.
- The mock offers no back door that reports concurrent calls, so the feature's test shows one
  thread kept out while another is inside the library, not a count of overlapping calls.

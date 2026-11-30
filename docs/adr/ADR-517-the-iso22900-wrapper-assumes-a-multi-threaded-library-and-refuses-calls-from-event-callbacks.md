# ADR-517: The iso22900 Wrapper Assumes a Multi-Threaded Library and Refuses Calls From Event Callbacks

**Date:** 2026-11-30
**Status:** Accepted
**Affects:** `crates/iso22900` (`src/lib.rs`, `src/events.rs`, `src/library.rs`, `src/item/data_item.rs`, `Cargo.toml`, `tests/callback_lifecycle.rs`), `crates/iso22900-service` (unchanged), design 3.4 and 10.2; ADR-502

## Context

`DPduApi` is `Sync`, and `iso22900-service` and the tests call one instance from several threads,
so every call into the vendor library relies on the library accepting concurrent calls. The
`// SAFETY:` comments of the handle-only calls did not say so.

ISO 22900-2:2022 clause 8.1.1 (9.1.1 in the 2009 edition) requires an implementation to support at
least one client with asynchronous, multi-threaded operation; support for several clients is
optional. Clauses 8.2.4.2 and 8.4.22.1 say the event callback runs on a thread of the D-PDU API (the
callbacks of different links may run at the same time on different library threads), and that the
only API function the application may call from inside it is `PDUGetEventItem`. Annex I.6.2.4
(informative) has one `PDUConstruct` and one `PDUDestruct` per loaded API instance in a process,
with one callback per object, which is how this crate uses the library.

SAE J2534-1 (v04.04) clause 6.2 has the opposite rule: the application is limited to one thread
for communication with the DLL. That is why the J2534 worker funnels its calls into one thread
(design 3.4, 10.2).

The wrapper did not stop a callback from calling methods that the standard forbids there. Some of
them would also hang: the callback runs under the callback registry's lock, which
`register_event_callback` and `unregister_event_callback` take.

## Decision

1. `DPduApi` stays `Send` and `Sync`. Its rustdoc states the assumption: calls from several
   threads on one instance rely on the vendor library meeting clause 8.1.1, and a library that does
   not is defective. The `// SAFETY:` comments of the calls cite that rustdoc.
2. A thread-local flag, set only while `dispatch_event_callback` runs a registered callback (a
   drop guard restores it), marks a thread as inside a callback. Every `DPduApi` method that calls
   the library or takes the registry lock, except `get_event_item`, returns the new
   `DPduApiError::CalledFromEventCallback` there without calling the library. `DPduApi::new`
   refuses too. `Drop` cannot return an error, so the rustdoc of `register_event_callback` says the
   callback must not drop the last handle to the `DPduApi`.
3. The `serialized-calls` feature (off by default) adds a `Mutex<()>` and holds it around every
   library call, `PDUDestruct` and `PDUDestroyItem` included, so at most one thread is inside the
   library. It does not make `DPduApi` `!Sync`: Cargo unifies features across a build, so a
   feature that removed `Sync` would break any other crate in the same build. A compile-time
   assertion keeps the type `Send + Sync` in both configurations. A thread inside a callback takes
   no lock for `get_event_item` or for dropping an item: the thread holding the lock may be in a
   library call that waits for the callback, and waiting there would deadlock. Outside a callback
   `get_event_item` takes the lock like the others. The mutex guards no data, so a poisoned lock
   is taken as it is.
4. `iso22900-service` keeps its own mutex around the `DPduApi`; its behaviour does not change.
   The new error variant reaches it only as an unexpected runtime error, and it maps to the same
   internal-error status as the other variants it has no special case for.

## Consequences

- The standard's requirement is written once, on `DPduApi`, and the default build has no extra
  cost. A vendor library that fails the requirement is switched on by building with
  `serialized-calls`; nothing detects the need at run time.
- A callback that calls anything but `get_event_item` now gets an error instead of undefined
  behaviour or a deadlock. Dropping an item returned by `get_event_item` inside a callback calls
  `PDUDestroyItem`, which the standard does not list as permitted but which the item needs.
- With `serialized-calls` a slow library call blocks every other thread's calls, including those
  of other links.
- The mock offers no back door that reports concurrent calls, so the feature's test shows one
  thread kept out while another is inside the library, not a count of overlapping calls.

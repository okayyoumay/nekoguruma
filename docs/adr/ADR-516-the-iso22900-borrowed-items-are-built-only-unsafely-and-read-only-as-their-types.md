# ADR-516: The iso22900 Borrowed Items Are Built Only Unsafely and Read Only as Their Types

**Date:** 2026-11-30
**Status:** Accepted
**Affects:** `crates/iso22900` (`src/item.rs`, `src/item/`, `src/encode.rs`, `src/lib.rs`, `src/safety.rs`), `crates/iso22900-service` (`src/service/convert.rs`), `.github/workflows/ci.yml` (`miri`); ADR-502

## Context

`crates/iso22900` wraps the D-PDU API's items (ISO 22900-2:2022 clause 10) in `Borrowed*` types:
`#[repr(transparent)]` wrappers over the library's structures, whose pointers belong to the
library until the item is destroyed, or to an `Owned*` builder of the crate. Their API was not
sound as safe Rust:

- the wrapped field was `pub`, and the wrappers' `from_raw` were safe functions, so safe code
  could build an item with arbitrary pointers, or keep a copy of a library item's structure past
  the `ApiItem` that destroys it;
- `data::<T>()` and `data_mut::<T>()` on the data, event and parameter items read the payload
  pointer as any `T` the caller named;
- the crate's `transparent_ref` and `transparent_mut` cast any type to any other;
- copying a data item of a type the crate does not know kept the library's payload pointer, which
  dangles once the library item is destroyed.

No `// SAFETY:` comment could state why these accessors are sound, which blocked the crate's
part of ADR-502's `undocumented_unsafe_blocks` stage. The maintainer chose to restrict the API
rather than make the accessors `unsafe`.

## Decision

1. **The wrapped field is `pub(crate)`.** Code outside the crate reaches an item only through the
   values the crate's functions return and the accessors of each type.
2. **A raw value becomes a `Borrowed*` item only through `unsafe fn from_raw`.** Its `# Safety`
   section requires a value the library returned, live until it is destroyed, or one an `Owned*`
   builder made, valid while that builder lives.
3. **A payload is read only as a type its item can carry.** `data::<T>()` of the data, event and
   parameter items stays generic, but `T` is bound by a sealed trait: `DataPayload` and
   `EventPayload` name the item types (`E_PDU_IT`) whose payload is a `T`, and `ParamPayload` the
   parameter data types (`E_PDU_PT`). The accessor compares the item's own type with that list at
   run time and refuses a mismatch with an error, so a payload is never read as another item
   type's structure. Only this crate implements the traits.
4. **The wrapper cast is limited to its pairs, and is `unsafe`.** `transparent_ref` takes only a
   wrapper and the one raw type it wraps, named by a trait each `#[repr(transparent)]` wrapper
   implements, with a compile-time check that the two have the same size and alignment. The layout
   is then right by construction, but the raw value must still meet the wrapper's invariant
   (item 2), so the cast is an `unsafe fn` with that condition, and each call says why its value
   meets it. A wrapper's invariant covers the entries it points to (each entry meets its own
   wrapper's invariant), so a cast of an entry cites the parent's rustdoc. There is no mutable
   counterpart, `transparent_mut`.
5. **An item of an unknown type is not copied.** Copying a data item whose type the crate does
   not know is refused, instead of keeping the library's payload pointer. A copy of an item either
   copies what its pointers reach (the data, module, resource, unique-response and parameter
   items) or does not exist (the event item has no owned copy), so no copy outlives the library
   memory behind it.
6. **Mutable access cannot replace a pointer, and none is public.** A `&mut` to a value that holds
   pointers (a payload structure, a `Borrowed*` wrapper, or a slice of them) would let safe code
   store a forged pointer or swap values between two items, so that one item ends up holding
   another's memory. Even a `&mut` to plain bytes or numbers is not safe to hand out: `from_raw`
   takes a `Copy` value, so two wrappers built from one raw value would give two `&mut` to one
   buffer. All write access to a `Borrowed*` item is therefore crate-internal (`pub(crate)`), and
   no function that nothing in the crate calls is kept: the generic `data_mut::<T>()` of the data,
   event and parameter items, their typed `*_data_mut` and scalar parameter accessors, the `*_mut`
   accessors of the entries, parameters, modules, certificates and flags, the `&mut` views of the
   bytes or numbers a buffer holds, the `set_*` setters of scalar fields, the `visit_mut` methods
   and their visitor traits are removed. The read accessors stay public. A caller that needs to
   write builds an `Owned*` item.
7. **The memory an item's pointers reach is never held in a `Box` that moves after the pointer is
   taken.** Moving a `Box` asserts unique access to its value, which, under Rust's aliasing model,
   invalidates a raw pointer taken from it before the move; the `Owned*` builders and the
   encoders move their storage into the returned value after filling in the pointers. A single
   heap value an item points to is therefore held in a crate-private cell over a one-element
   `Vec`, a C string in a `Vec<u8>` with its terminating NUL, and the library's event tag in an
   `Arc` (`Arc::as_ptr`); a pointer from `Vec::as_mut_ptr` or `Arc::as_ptr` stays valid when its
   owner moves. A pointer to an element of a shared buffer is taken with `as_mut_ptr` and an
   offset after the push, never through `last_mut` or indexing, which would borrow the whole
   buffer mutably and invalidate the pointers taken for the elements before it; the buffer's
   capacity is reserved up front, so it never reallocates. The storage types are crate-internal,
   as `ParamStorage` now is.

   Ordinary tests pass whether or not a pointer was invalidated this way, so CI's `miri` job runs
   the crate's library tests under Miri's default model (Stacked Borrows) with its symbolic
   alignment check, on main and on every pull request that changes `crates/iso22900/` or
   `crates/iso22900-sys/`. The calls into the library are outside Miri's reach; the job covers the
   Rust code that builds what they are handed.

## Consequences

- The `unsafe` code that remains in the item module rests on the invariants of items 2 to 4 and
  the storage rule of item 7,
  which a `// SAFETY:` comment can name, so the crate's `undocumented_unsafe_blocks` work can go on.
- `iso22900`'s public API changes: a caller outside the crate that built an item from a raw value
  now does so in `unsafe`, with the same obligations as the crate's own code.
- A payload type read under a new item type needs its trait's list extended in the same change;
  until it is, the accessor refuses that item.

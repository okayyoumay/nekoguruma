# ADR-516: The iso22900 Borrowed Items Are Built Only Unsafely and Read Only as Their Types

**Date:** 2026-11-30
**Status:** Accepted
**Affects:** `crates/iso22900` (`src/item.rs`, `src/item/`), `crates/iso22900-service` (`src/service/convert.rs`); ADR-502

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
3. **A payload is read only as a type its item can carry.** `data::<T>()` and `data_mut::<T>()`
   stay generic, but `T` is bound by a sealed trait: `DataPayload` and `EventPayload` name the
   item types (`E_PDU_IT`) whose payload is a `T`, and `ParamPayload` the parameter data types
   (`E_PDU_PT`). The accessor compares the item's own type with that list at run time and refuses
   a mismatch with an error, so a payload is never read as another item type's structure. Only
   this crate implements the traits.
4. **The wrapper casts are limited to their pairs, and are `unsafe`.** `transparent_ref` and
   `transparent_mut` take only a wrapper and the one raw type it wraps, named by a trait each
   `#[repr(transparent)]` wrapper implements, with a compile-time check that the two have the same
   size and alignment. The layout is then right by construction, but the raw value must still meet
   the wrapper's invariant (item 2), so the casts are `unsafe fn` with that condition, and each
   call says why its value meets it.
5. **An item of an unknown type is not copied.** Copying a data item whose type the crate does
   not know is refused, instead of keeping the library's payload pointer.
6. **Mutable access cannot replace a pointer.** A `&mut` to a value that holds pointers (a
   payload structure, a `Borrowed*` wrapper, or a slice of them) would let safe code store a
   forged pointer or swap values between two items, so that one item ends up holding another's
   memory. No public function returns one: the generic `data_mut::<T>()` of the data and event
   items, their typed `*_data_mut` accessors, the `*_mut` accessors of the entries, parameters,
   modules, certificates and flags, the `visit_mut` methods and their visitor traits are removed,
   and the parameter item's `data_mut::<T>()` is crate-private, used only by its scalar
   accessors. What stays public changes no pointer: the setters of scalar fields, the scalar
   parameter values, and `&mut` views of the bytes or numbers a buffer holds, within its length.

## Consequences

- The `unsafe` code that remains in the item module rests on the invariants of items 2 to 4,
  which a `// SAFETY:` comment can name, so the crate's `undocumented_unsafe_blocks` work can go on.
- `iso22900`'s public API changes: a caller outside the crate that built an item from a raw value
  now does so in `unsafe`, with the same obligations as the crate's own code.
- A payload type read under a new item type needs its trait's list extended in the same change;
  until it is, the accessor refuses that item.

# ADR-525: Three Cosmetic Lints Are Adopted After Stage 3

**Date:** 2026-12-05
**Status:** Accepted
**Affects:** `Cargo.toml` (`[workspace.lints]`), the crates the adopted lints fire in; ADR-502

## Context

ADR-502 adopts lints in stages and leaves open, until stage 3 is done, whether to add the
mostly cosmetic lints of the Microsoft Pragmatic Rust Guidelines' recommended set
(M-STATIC-VERIFICATION) that the workspace does not have yet. Stage 3 is done: no crate opts out
of a stage-3 lint any more. Five such lints were left: `redundant_imports`,
`clippy::clone_on_ref_ptr`, `clippy::semicolon_outside_block`, `clippy::deref_by_slicing` and
`clippy::as_pointer_underscore`.

## Decision

The maintainer chose three of the five.

1. **Adopted.**
   - `clippy::as_pointer_underscore`: a cast to `*const _` or `*mut _` names the type it points
     to, so a cast at an FFI call cannot change that type without the change showing in the code.
   - `clippy::clone_on_ref_ptr`: a reference-count clone is written `Arc::clone(&x)` or
     `Rc::clone(&x)`, so a reader can tell a cheap clone from a deep one, which the clone rule
     in `CLAUDE.md` ("Rust code") asks reviewers to judge.
   - `redundant_imports`: an import of a name already in scope (through the prelude or another
     import) is removed.
2. **Not adopted.** `clippy::semicolon_outside_block` and `clippy::deref_by_slicing` only change
   how code is written (`unsafe { f(); }` against `unsafe { f() };`, `&v[..]` against `&*v`), and
   their hit counts are large for that.
3. **Adoption.** Each adopted lint is added in a pull request of its own, staged as ADR-502
   item 5 describes: the lint goes into the workspace table at once, and a crate not yet clean
   carries a crate-level `#![expect]` until it is fixed.

## Consequences

- The local Clippy run before a pull request reports the three lints; CI still does not run
  Clippy (ADR-502 item 1).
- ADR-502's open question on the cosmetic lints is settled; adding another lint of the
  recommended set later needs a decision of its own.

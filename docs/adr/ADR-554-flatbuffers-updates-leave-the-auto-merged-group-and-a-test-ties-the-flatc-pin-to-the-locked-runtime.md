# ADR-554: `flatbuffers` Updates Leave the Auto-Merged Group, and a Test Ties the `flatc` Pin to the Locked Runtime

**Date:** 2026-12-21
**Status:** Accepted
**Affects:** `.github/dependabot.yml`, `crates/diag-ir/build.rs`, `crates/diag-ir/tests/flatc_pin.rs`, `crates/diag-ir/schema/README.md`; annotates ADR-248

## Context

The IR's FlatBuffers bindings (`crates/diag-ir/src/generated/ir_generated.rs`) are generated and
committed, and the code they contain calls the `flatbuffers` runtime crate. `schema/README.md`
therefore requires the generating `flatc` to be the runtime's own release, and the build script
pins that release (`FLATC_VERSION`) with the SHA-256 values of its release assets. Nothing
compared the pin with the runtime the workspace actually resolves, though.

`flatbuffers` was a member of Dependabot's `cargo-minor-patch` group, whose pull request merges
itself once the required checks pass (ADR-248). A Dependabot update changes only the manifest and
the root lock file, so it moved the runtime and left the pin, the hashes and the bindings behind.
When 25.12.19 moved to 26.12.11, the only failing check was `core-linux`'s `fuzz/Cargo.lock`
check, which caught the separate fuzz lock file and not the version rule; had the fuzz seeds not
depended on `diag-ir`, the update would have merged with bindings from another release.

Three ways were weighed: regenerate the bindings in CI on Dependabot's pull requests, relax the
rule to accept any `flatc` whose output compiles against the runtime, or keep the rule and make
CI enforce it. Regenerating in CI needs a job that downloads `flatc` and pushes to Dependabot's
branch with a write token, which the auto-merge workflow's trust boundary (ADR-248) keeps out. A
relaxed rule would let the bindings drift from the runtime they call without anyone choosing it.

## Decision

1. **Enforce the rule.** The build script always exports its pin to the crate's compilation
   (`NGR_FLATC_VERSION`), not only with the `flatc` feature, and the `diag-ir` integration test
   `tests/flatc_pin.rs` fails when any `flatbuffers` package in the workspace's `Cargo.lock` has
   another version. Its message names the steps an update needs: the pin and its hashes, the
   regenerated bindings and `fuzz/Cargo.lock`.
2. **`flatbuffers` leaves the auto-merged group.** It joins `p256` and `zbus` in the
   `cargo-minor-patch` group's `exclude-patterns` (ADR-459, ADR-496), so each of its updates is a
   pull request of its own that waits for the maintainer. With item 1 that pull request fails CI,
   and the `backlog-loop` replaces it with the full update (ADR-279), as for any Dependabot pull
   request whose required check fails.

## Consequences

- An update of the runtime alone can no longer merge, by itself or by hand, without the pin and
  the bindings moving with it.
- Every `flatbuffers` update, a patch release included, costs a replacement pull request that
  downloads the new `flatc`, regenerates the bindings and records the new hashes.
- The test reads the lock file, so a manifest change that is not yet locked is caught by the
  `--locked` builds, not by this test.

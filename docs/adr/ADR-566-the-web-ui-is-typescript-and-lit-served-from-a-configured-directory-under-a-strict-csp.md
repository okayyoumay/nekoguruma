# ADR-566: The Web UI Is TypeScript and Lit, Served From a Configured Directory Under a Strict CSP

**Date:** 2026-12-24
**Status:** Accepted (Decision item 7 extended by ADR-572: the server for the browser tests also runs a real agent with the simulators; Decision item 5 amended by ADR-582: the policy also allows connections to any port of `127.0.0.1`)
**Affects:** design 9.6, `web/`, `crates/server` (`[ui] dir`, `docs/ngr-server.md`), `crates/ngr-server-harness` (`ngr-e2e-server`), `.claude/rules/web-ui.md`, `.github/workflows/ci.yml` (`web-e2e`), `.github/dependabot.yml`; details ADR-490 and ADR-506

## Context

Design 9.6 splits the browser UI into a framework, screens that may not be replaced and a
replaceable reference implementation. The server serves the UI from a configured directory, or
else the bundled reference implementation. Framework users build their own business screens
against the framework, and the release ships the framework as an npm package with types
generated from `api/openapi.yaml` and `api/asyncapi.yaml` (ADR-506, `docs/release-scope.md`).
Up to now no browser code existed, and neither the framework nor a browser support target had
been chosen. ADR-490 had the code aim at Modern Web Guidance's default until a target was
named.

Several things follow from these constraints.

- **The non-replaceable screens must work inside UIs we do not write.** A framework user's UI
  may be written in any library. The screens of 9.6 that may not be replaced are shown inside
  it, so they cannot depend on the host page's library. A component model that the browser
  itself provides keeps them independent of it.
- **The server serves the UI under a CSP it is responsible for.** Design 9.6 refuses per-tenant
  bundles for this reason. The UI must therefore run with no inline script or style and no
  `eval`.
- **The npm toolchain must not become a dependency of the Rust build.**
  `cargo build` and `cargo test` must still work without it.

## Decision

1. **Framework.** The UI framework is written in TypeScript and its components are Web
   Components built with Lit.
   - Custom elements and their shadow roots are a browser standard. A UI in any library can
     embed them, so the non-replaceable screens of 9.6 are offered as custom elements.
   - Lit renders without `eval`. Its styles use constructable style sheets, which a CSP that
     forbids inline styles allows.
   - The reference implementation uses the same components.
2. **Browser support target.** The target is Baseline Widely available, which is also Modern
   Web Guidance's default.
   - Code that relies on something newer says so in its pull request and offers a fallback.
   - `.claude/rules/web-ui.md` follows this target.
3. **Source and build.** The UI lives in `web/` at the repository root. It is an npm project
   built with Vite.
   - `package-lock.json` is committed and versions are pinned exactly.
   - The build output (`web/dist`) is not committed.
   - The Rust build does not depend on npm. Tests and local runs point the server at a built
     directory.
4. **Serving.** An optional `[ui] dir` in the server's configuration names the UI directory by
   an absolute path, like the configuration's other paths.
   - The server loads the directory into memory once at startup. Serving from memory means a
     request never touches the filesystem, so no request path can reach outside the directory.
   - The server refuses to start when the directory cannot be served whole: when it is missing,
     holds a link or another non-regular entry, has no top-level `index.html`, or exceeds a
     size limit.
   - The directory must be writable only by accounts trusted with the server: whoever can write
     it can serve any script to operators at the next start. The load refuses a link even when
     one is swapped in while it reads: a file is checked on the handle it is read from, and a
     directory is checked again once it is read. A writer that swaps a directory and swaps it
     back between those checks is not detected, and on Windows neither is a directory replaced
     by another directory.
   - It answers GET and HEAD outside `/api/` from the loaded files. The server's host rules
     cover these paths as they cover the API.
   - Without `[ui]` the server serves no UI; embedding the reference UI is item 6.
5. **Response headers.** Every response of the UI handler carries:
   - a Content Security Policy that allows scripts, styles, images, fonts, connections,
     manifests and media from the server's own origin only, and allows no framing, no `<base>` and no form target
     outside the origin;
   - `X-Content-Type-Options: nosniff`;
   - `Referrer-Policy: no-referrer`.

   API responses carry `X-Content-Type-Options: nosniff` too.

   The UI calls only its own origin's API, so the operator session's Origin rule (13.3) holds
   without CORS.
6. **The bundled reference UI is embedded, as ADR-506 decides.**
   - A release builds the server with the built `web/dist` embedded behind a cargo feature, and
     the server serves it when no `[ui] dir` is configured.
   - This change does not build the embedding. It comes with the release workflow.
7. **Browser tests.** The browser end-to-end tests use Playwright with Chromium and live in
   `web/e2e/`.
   - They run against a real server: `ngr-e2e-server` of `ngr-server-harness` starts PostgreSQL,
     the pinned RustFS and `ngr-server` with the built UI, and creates one operator.
   - CI's `web-e2e` job runs them on Linux. It runs on pull requests that change `web/`,
     `crates/`, `api/`, `Cargo.lock`, `deny.toml`, `scripts/fetch-rustfs.sh` or `ci.yml`, and on
     every push to main. A pull request that changes only `web/`, documentation, `work/` or
     `.claude/` skips the Rust build jobs.
8. **npm dependencies.**
   - Dependabot updates them weekly, with the cooldown of the other ecosystems and without
     auto-merge.
   - `web-e2e` checks every package in `package-lock.json` against the licence allow-list of
     `deny.toml`, so one list governs both ecosystems.
   - `web/licence-exceptions.json` lists the exceptions, each with its reason. An exception
     covers only a development-only package whose licence string it names exactly and that the
     UI's sources (`web/src`) do not import, so it is a build tool and not part of the built UI.
     Being development-only is not enough, since Vite bundles a development dependency that the
     sources import. An import of a covered package, and an exception that no longer covers any
     package, fail the check.
   - The first exception is MPL-2.0 for `lightningcss` and its platform binaries. They are the
     CSS transformer that the current Vite requires, and they run only during the build.

The maintainer chose the framework and the target on 2026-12-24, together with where the UI
lives, the CI job, the CSP, the real object server for the browser tests and the npm dependency
checks. Their answer that the reference UI ships as a directory beside the binary conflicted
with ADR-506. Asked again, they kept ADR-506's embedding (item 6).

The maintainer also chose, on the same day, to cover `lightningcss` with an npm-only exception. The alternatives were adding MPL-2.0 to `deny.toml`, which would also allow it for crates, and holding Vite at its previous major version.

## Consequences

- A UI change needs no server rebuild when the server is configured with `[ui] dir`. A change
  to the directory's files takes effect at the next server start.
- The size limit bounds the server's memory for the UI. A UI larger than the limit must be
  served by a server of its own.
- Every browser-code dependency adds to the licence check and to Dependabot's pull requests.
- The CSP forbids inline script and style in the UI, which any UI a framework user builds must
  also observe.
- The `web-e2e` job is a new check. It counts as passed when the `changes` job skips it, like
  the build jobs.
- Until the release workflow embeds the reference UI, a server without `[ui] dir` serves no UI.

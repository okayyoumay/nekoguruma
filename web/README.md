# Web UI

The browser UI of Nekoguruma (design 9.6), built with TypeScript, [Lit](https://lit.dev/) and
Vite. It signs a local operator in and out against the server's operator API
(`api/openapi.yaml`: `/api/v1/login`, `/api/v1/logout`, `/api/v1/me`), and lists the operator's
agents (`/api/v1/agents`), on the same origin. The server serves the built `dist/` directory at
`/`.

The agent list is read when it appears and when the user presses Refresh, never on a timer, so
that an unattended screen does not keep the session alive (design 9.6).

## Commands

Node 26 or later. Run them in this directory.

| Command | What it does |
|---|---|
| `npm ci` | Install the locked dependencies |
| `npm run check` | Type-check |
| `npm run build` | Type-check, then build into `dist/` |
| `npm run licences` | Check every package's licence against the allow-list in `../deny.toml`; `licence-exceptions.json` lists the development-only packages allowed otherwise, which `src/` must not import, each with its reason (ADR-566 item 8) |
| `npm run test:licences` | Tests of the licence check |
| `npm run e2e` | Run the Playwright tests (below) |

Dependencies are pinned to exact versions.

## Content-Security-Policy

The server sends a policy that allows scripts, styles, images, fonts, connections, manifests and
media from its own origin only. The UI therefore has no inline script, no inline style (neither a `<style>` element
nor a `style` attribute) and no `data:` URL. Components style their shadow roots with Lit's
`css`, which uses constructed stylesheets; page styles are in `src/style.css`. The build settings
that keep the output this way are in `vite.config.ts`.

## Browser support

Baseline Widely available. The build targets it (`build.target` in `vite.config.ts`), and code
that relies on a newer feature has to work without it. Consult Modern Web Guidance when changing
browser code (ADR-490).

## End-to-end tests

The tests run in Chromium against a real server, which `ngr-e2e-server` sets up with a throwaway
PostgreSQL and object server, one test operator and three test agents (all offline; two list the
operator as an allowed user). You need:

- PostgreSQL's server binaries, found as for the Rust tests (`NGR_TEST_PG_BIN` or `PATH`, among
  others; see the repository's `CLAUDE.md`)
- RustFS: `export NGR_TEST_RUSTFS_BIN=$(../scripts/fetch-rustfs.sh)`
- the two server binaries, from the repository root:
  `cargo build --locked -p server --bin ngr-server -p ngr-server-harness --bin ngr-e2e-server`
- the built UI: `npm run build`
- Chromium: `npx playwright install chromium`

Then `npm run e2e`. The server listens on `127.0.0.1:18099`.

The runner's cleanup relies on SIGTERM, which Playwright does not send on Windows (it ends the
processes with `taskkill /F`), so a local run on Windows may leave PostgreSQL running. CI runs
these tests on Linux.

| Variable | Use |
|---|---|
| `NGR_E2E_BIN_DIR` | Directory of the two server binaries; default `../target/debug` |
| `NGR_E2E_CHROMIUM` | Path of a Chromium to use instead of the one Playwright downloads |
| `NGR_E2E_PASSWORD` | The test operator's password; the tests set a default |

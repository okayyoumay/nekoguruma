# Web UI

The browser UI of Nekoguruma (design 9.6), built with TypeScript, [Lit](https://lit.dev/) and Vite.
It signs a local operator in and out against the server's operator API (`api/openapi.yaml`:
`/api/v1/login`, `/api/v1/logout`, `/api/v1/me`), lists the operator's agents (`/api/v1/agents`),
creates an acquisition job or, for an operator with the role `actuatorTester`, an actuator-test job
from a stored IR document (`/api/v1/documents`, `/api/v1/jobs`), follows
or cancels it, and shows its result; a completed job's view lists the work records of its dataset
(`/api/v1/datasets/{datasetId}/records`), creates one from a stored record template for an operator
with the role `worker` (`/api/v1/record-templates`) and edits a record item with a reason
(`/api/v1/records/{recordId}/items/{itemId}`), all on the same origin. It shows whether a record
is complete and which items failed as the server answers, and, while a value is typed, the verdict
it would get (`src/judgement.ts`, the server's rule, ADR-602). While those records are shown,
it follows the change feed (`/api/v1/changes`) and reads again what another session changed, keeping
what was typed and not saved (design 9.6, ADR-598). The server serves the built
`dist/` directory at `/`.

The view of a job that has ended lists its communication logs by ownership generation
(`/api/v1/jobs/{jobId}/comm-logs`, ADR-601). An operator with the role `worker` asks for the log
(`/api/v1/comm-log-uploads/scope`, then `/api/v1/comm-log-uploads` once the shown scope is
confirmed), and the list is read again while the log is on its way, and afterwards when the
user presses Refresh logs. A stored log opens as a table
of its first 5,000 lines, read off the response stream, which is then cancelled; Download is a
plain link to the same route, so the whole log never sits in the page's memory.

While a job waits for on-site approval, its view has Approve and Refuse (`src/on-site-approval.ts`,
ADR-582): the choice gets a token from the server, which the page sends to the listener of the
agent on the same device, `http://127.0.0.1:<approvalPort>`, the one request that leaves the
server's origin.

While the server holds a job for its grace period (`graceEndsAt`, ADR-603), its view counts the
seconds left by the server's clock, beside the cancel button.

The URL fragment `#job=<id>` shows one job (`src/route.ts`), so that a reload finds it again.

The agent list is read when it appears and when the user presses Refresh, never on a timer, so
that an unattended screen does not keep the session alive (design 9.6). The job view does read
its job every 2 seconds until the server changes the job no more, but not while the page is hidden
and not after 15 minutes without user input, until Resume is pressed, a cancel is asked for or an on-site
approval is chosen (`src/poller.ts`, ADR-573, ADR-582). The communication logs are listed
under the same rules, and the work records follow the change feed under
the same rules, with a Resume updates button of their own.

## Commands

Node 26 or later. Run them in this directory.

| Command | What it does |
|---|---|
| `npm ci` | Install the locked dependencies |
| `npm run check` | Type-check |
| `npm run build` | Type-check, then build into `dist/` |
| `npm run licences` | Check every package's licence against the allow-list in `../deny.toml`; `licence-exceptions.json` lists the development-only packages allowed otherwise, which `src/` must not import, each with its reason (ADR-566 item 8) |
| `npm run test:licences` | Tests of the licence check |
| `npm run test:judgement` | Tests of `src/judgement.ts` against the cases it shares with the server, `../crates/server/tests/data/record-judgement-cases.json` (Node's test runner, which reads the TypeScript) |
| `npm run e2e` | Run the Playwright tests (below) |

Dependencies are pinned to exact versions.

## Content-Security-Policy

The server sends a policy that allows scripts, styles, images, fonts, manifests and media from its
own origin only, and connections to that origin and to `http://127.0.0.1` on any port (for the
agent's listener, ADR-582). The UI therefore has no inline script, no inline style (neither a `<style>` element
nor a `style` attribute) and no `data:` URL. Components style their shadow roots with Lit's
`css`, which uses constructed stylesheets; page styles are in `src/style.css`. The build settings
that keep the output this way are in `vite.config.ts`.

## Browser support

Baseline Widely available. The build targets it (`build.target` in `vite.config.ts`), and code
that relies on a newer feature has to work without it. Consult Modern Web Guidance when changing
browser code (ADR-490).

## End-to-end tests

The tests run in Chromium against a real server, which `ngr-e2e-server` sets up with a throwaway
PostgreSQL and object server, one test operator (roles `worker`, `actuatorTester` and `admin`; `admin` lets a test store a record template), a second operator `e2e-worker` with the role
`worker` alone, two stored acquisition documents
(`sim`, which ends once it has read the VIN and one unknown identifier, and `sim-wait`, which reads
the VIN and then waits two minutes, for a test to cancel while the agent runs it; ADR-575), an
actuator-test document `sim-actuator` with the reads of `sim`, whose job needs on-site approval
(ADR-582),
a real agent with the simulators (online, its VCI `sim-vci` a simulated J2534 device with the
fictional vehicle's ECM behind it) and three more test agents that are always offline (two list the
operator as an allowed user) (ADR-572). The tests that create jobs for the one real agent run one
at a time. A test that needs a job which is never delivered creates it for one of the offline
agents, which the server never sends it to; one that needs a job the agent is running uses
`sim-wait` and cancels it in its teardown. You need:

- PostgreSQL's server binaries, found as for the Rust tests (`NGR_TEST_PG_BIN` or `PATH`, among
  others; see the repository's `CLAUDE.md`)
- RustFS: `export NGR_TEST_RUSTFS_BIN=$(../scripts/fetch-rustfs.sh)`
- the server, the agent, the worker and the simulator, built in debug from the repository root:
  `cargo build --locked -p server --bin ngr-server -p ngr-server-harness --bin ngr-e2e-server`,
  `cargo build --locked -p agent --bin ngr-agent -p j2534-0404-service --bin j2534-0404-service`
  and `cargo build --locked -p sim-vci`
- the built UI: `npm run build`
- Chromium: `npx playwright install chromium`

Then `npm run e2e`. The server listens on `127.0.0.1:18099`.

The runner's cleanup relies on SIGTERM, which Playwright does not send on Windows (it ends the
processes with `taskkill /F`), so a local run on Windows may leave PostgreSQL running. CI runs
these tests on Linux.

| Variable | Use |
|---|---|
| `NGR_E2E_BIN_DIR` | Directory of those binaries and the simulator library; default `../target/debug` |
| `NGR_E2E_CHROMIUM` | Path of a Chromium to use instead of the one Playwright downloads |
| `NGR_E2E_PASSWORD` | The password of both test operators; the tests set a default |

# CLAUDE.md

Guidance for Claude Code sessions working in this repository. Agent usage, model allocation and
cost rules are in [.claude/README.md](.claude/README.md).

## Project

**Nekoguruma (NGR)** is diagnostic software for vehicles: a server, an agent on the device that
talks to the vehicle interface (VCI), and worker processes that load vendor J2534 / ISO 22900
D-PDU API libraries for the ABI they were built for. Start with:

- [README.md](README.md): workspace table (crate, role, design-document section)
- [docs/system-architecture.md](docs/system-architecture.md): the design document. Code and docs
  cite it by section number (e.g. "7.3")
- [docs/worker-crates.md](docs/worker-crates.md): the `iso22900*`, `j2534-0404*` and
  `vci-service-*` worker crates, target ABIs and bindings

Naming: the full lowercase name `nekoguruma` is used for paths and configuration directories;
`ngr` is the prefix for commands, binaries and new crates (e.g. `ngr-agent`).

## Guidelines

If an instruction contains a contradiction, ambiguity or missing information that changes the
outcome, ask before making changes. When a choice is reversible and the instruction leaves it
open, pick the reasonable default and say which one you picked.

After the maintainer answers a design question, do not implement from that one answer. First
write a short design summary and get it confirmed: which layer does what (design principle 6:
the agent does not branch on the worker, the workers absorb their APIs' differences), which
interfaces, design sections and ADRs change, and which further choices the answer leaves
open. Ask those choices together, not one at a time after implementing. A run that may be
unattended follows the `unattended-clarification` skill instead of waiting for the answer.

### Temporary vs. permanent files

`work/` holds temporary working material (task lists, open items, status notes, the worker-crate
backlog). Its rules are in [work/README.md](work/README.md). In short:

- Open items and "not done yet" notes go in `work/`, never in permanent documents. A `todo!()`
  placeholder or short `TODO` comment in code is fine; list the work itself in `work/`.
- Permanent files (everything outside `work/`, including this file and `.claude/`) must not name
  files inside `work/` or depend on their numbering. Naming the folder itself, or
  `work/README.md`, is fine.
- When an item in `work/` produces a lasting decision, write the decision into the permanent
  document it belongs to (usually `docs/system-architecture.md`, a crate's docs, or an ADR), then
  delete the item. A finished item is deleted, not checked off.

`scripts/check-work-refs.sh` checks the second rule. It runs in CI and as a Claude Code hook
after every file edit (`.claude/settings.json`).

### Backlog

Open items live in the backlog files in `work/`, one prioritized bullet per item (`- **P1**: ...`).
The format, the P0-P3 scale and the file list are in `work/README.md` ("Backlog format");
`scripts/check-backlog.sh` checks it in CI. Use the skills:

- `backlog`: add an item whenever work is deferred, and close it (delete it, keeping any
  residual as a new item) when it is done
- `next-task`: recommend what to pick up next
- `backlog-triage` (run on request only): clean up stale, duplicate or mis-prioritized items
- `milestone-exit`: count what is left of the current milestone per exit criterion, sweep the
  lower priorities for work it should still take and its blocked P1 items for work it cannot
  unblock, check that the exit criteria of this and later milestones cover the planned work
  and the open P2 items (`coverage`, also run weekly; ADR-464), and close it on request (the
  close starts with that sweep)
- `backlog-loop` (run on request only): work through the backlog one item and one pull request
  at a time, replacing failing Dependabot pull requests first; the next PR opens only after
  the maintainer merges the previous one, and the next item may be prepared locally meanwhile
  (ADR-382)

### Documentation sync

Update every document that describes the area you change, in the same pull request:

| Change | Document |
|---|---|
| Design, behaviour, data flow, security model | `docs/system-architecture.md` (keep its section numbers stable; code cites them) |
| Crate added, removed, renamed or re-scoped | `README.md` workspace table, and `docs/worker-crates.md` for worker crates |
| Worker gRPC interface (`crates/vci-service-interface/src/proto/service.proto`) | `docs/rpc-api-guide.md` |
| J2534 v04.04 adapter (`j2534-0404-service`) | `docs/j2534-0404-architecture.md`, `docs/j2534-2-support-plan.md` |
| Server Web API / event stream | `api/openapi.yaml`, `api/asyncapi.yaml` |
| JSON schemas | `schemas/*.schema.json` and the matching `*.example.json` |
| Database | a new file in `db/migrations/`, plus `db/README.md` |
| New domain term | `docs/glossary.md` |
| Crate scope, policy or detailed design | that crate's `crates/<crate>/docs/*.md` |
| Non-obvious design decision | a new ADR (below) |

Documentation is written in English and file names are kebab-case.

### Architecture Decision Records

ADRs live in `docs/adr/` as `ADR-{NNN}-{short-slug}.md` and follow
[docs/adr/TEMPLATE.md](docs/adr/TEMPLATE.md). Each new ADR gets a row in `docs/adr/INDEX.md`'s
main table (its Current Design cell left empty) and an entry under each part of the system it
decides for in the "Classification by Part of the System" section at the bottom of that file, under
that part's matching theme: one `- ADR-{NNN}` line per ADR, in numeric order, with any status
annotation after it in parentheses (ADR-613).

Write an ADR when a design choice is non-obvious (data structure, concurrency model, state
machine, protocol interpretation, trust boundary), when a prior ADR is revised, or when a spec
requirement drives the code in a way that would surprise a reader. Plain bug fixes and refactors
without behaviour change need none.

**Numbering:** reserve the number before writing it anywhere. Parallel sessions that compute
"max + 1" pick the same number, and the duplicate merges silently because the slugs differ. Use
the `adr-number-reservation` skill (`scripts/reserve-adr-number.sh` starts a workflow that creates
`adr-reservation/{NNN}` through the GitHub API, ADR-577).
`scripts/check-adr-index.sh` (CI) fails on duplicate numbers or `INDEX.md` drift.

**Index conflicts:** two pull requests that each add an ADR both append to the end of
`INDEX.md`'s table, and to the same theme list when they share a part and theme, so they conflict there.
This is accepted (the maintainer's decision; the index stays hand-maintained): resolve the
conflict when it appears by merging `main`, keeping both sides' lines in numeric order, and
running `scripts/check-adr-index.sh`.

When superseding an ADR, set its `**Status:**` to `Superseded by ADR-{NNN}`; for a partial
supersession, annotate instead, e.g. `Accepted (Decision item 2 superseded by ADR-{NNN})`. When
that annotation makes an accepted ADR's Status name five or more other ADRs, also fill its
Current Design cell in `INDEX.md` with where its design as it stands is described (design
sections, a crate document's section), and update that cell when a later amendment moves it
(ADR-613); `scripts/check-adr-index.sh` fails on an empty one.

Older ADRs, notes and code comments in the worker crates record their provenance (PR numbers,
review rounds, agent names). Those refer to earlier history that is not part of this repository;
read them as provenance, and do not cite such history in new text.

### Spec references and copyright

ISO 22900-2 (2009 and 2022 editions), SAE J2534-1 (v04.04), SAE J2534-2, ISO 14229-1 (2026
edition), ISO 14229-2 (2021), ISO 15765-2 (2024), ISO 22901-1 (2008) and ISO 17978-1/-2/-3
(2026) are available as converted text in the sibling `vehicle-comm-specs` repository (add it
to the session with `add_repo` if it is missing). Check which edition a finding targets before citing it.

These standards, and any other standard, are copyrighted. **Never copy their text verbatim**, at
any length, into anything this repository stores: code comments, `docs/`, ADRs, commit messages, PR or issue bodies. Cite
the clause or section number and paraphrase in your own words.

A standard's identifiers (the names it gives services, negative response codes, parameters and
the like) are terms, not text: code and docs use them as this repository already writes them,
one word in camel case per name, as `sim-ecu`'s `Nrc` variants are. Reproducing a standard's
table, or a column of one, with its punctuation and spelling is still copying.

### Generated code

Proto bindings (`crates/vci-service-interface`), FFI bindings (`crates/*-sys/src/bindings/`) and
the IR's FlatBuffers bindings (`crates/diag-ir/src/generated/`) are generated and committed. Never
hand-edit them, and never regenerate FFI bindings without asking first (slow cross builds). The
details are in `.claude/rules/generated-code.md`, which loads when you open files in those crates.

### Rust code

Lints are set once, in the root `Cargo.toml`'s `[workspace.lints]`; every crate opts in with
`[lints] workspace = true` and has no `[lints]` table of its own (ADR-502). Compiler lints fail
CI; Clippy lints are checked by the local `cargo clippy` run before a pull request.

- **Overrides**: on the narrowest item, with a reason: `#[expect(<lint>, reason = "...")]`, or
  `#[allow]` with a reason where the lint fires only on some targets, cfgs or features, and for
  generated code. The C-ABI crates (the two mocks, `sim-vci`) may hold a crate-wide override,
  with a reason, for a lint their exported C names trigger throughout (`non_snake_case`,
  `clippy::too_many_arguments`). Never lower a lint's level, or add or widen an override, to get
  a change through: fix the code, or say in the reason why the lint is wrong there. A lint
  adopted in a later stage starts with a crate-level `#![expect]` in each crate not yet clean,
  removed when the crate is fixed (ADR-502).
- **`unsafe`**: `unsafe_code` is denied. Only the FFI and C-ABI crates (`*-sys`, `iso22900`,
  `j2534-0404`, the two mocks, `sim-vci`) grant it crate-wide; elsewhere the override
  (`#[expect(unsafe_code, reason = "...")]`, or `#[allow]` when the `unsafe` exists only on some
  targets or in some builds) goes on the item or small module that makes the operating-system or
  mock-library call.
- **Clones**: do not clone to get past the borrow checker. First end the borrow sooner (copy out
  the small value you need before the mutation), borrow distinct fields separately, use
  `std::mem::take` or `std::mem::replace`, keep an index or key instead of a reference, or share
  with `Arc`, `Arc<[u8]>` or `Cow`. A clone is fine when the receiver keeps the value, when it is
  cheap (`Copy` types, `Arc`, small values), or when it is a deliberate snapshot (for example to
  release a lock early). Cloning a large buffer or collection in a loop or on a per-message path
  needs a comment saying why. Take a parameter by reference unless the function keeps it.
- **Panics**: an intentional `panic!`, `assert!`, `unreachable!` or `expect` in non-test code says
  which invariant broke and gives the values involved. A failure that external input can cause
  returns an error instead.
- **Error causes**: a mapped error keeps its cause, as a `#[source]` field or in the text
  (ADR-510). An error sent to another process carries it after its fixed text. At a trust
  boundary the answer stays as it was, and the refusing side logs the cause. An
  `#[expect(clippy::map_err_ignore, reason = "...")]` is only for a cause that cannot be kept.
- **Tests** check behaviour seen from outside or a property the code must hold, and can fail
  when it breaks. A test that restates a constant or mirrors the implementation's branches
  passes by construction and checks nothing; so does one that returns early when a precondition
  is missing (other than an `NGR_TEST_*` gate that a CI step sets, as below), asserts only behind `if let Ok` or a status check, checks a weaker bound than its
  name, or judges "waits" or "never" by sleeping a fixed time instead of observing the state.
- **Docs**: crate docs and doc comments describe how the code behaves now. How it came to be
  designed, and the alternatives rejected, go in an ADR.
- **Re-exports**: a public item is reachable by one path. When an item moves, update its users
  instead of leaving a `pub use` at the old path.
- **Dependencies**: a crate that two or more workspace crates use is declared once, in the root
  `Cargo.toml`'s `[workspace.dependencies]`, and each crate takes it with `workspace = true`,
  adding its own `features` there. A crate only one workspace crate uses may be declared in that
  crate.
- **Error types**: a new error type, and one that a change reworks, derives `thiserror::Error`;
  an error that another error causes is its `#[source]`. Existing hand-written `Error`
  implementations, `Box<dyn Error>` and `String` errors stay until a change reworks them. A
  `String` error is fine for a leaf check that has no cause to keep, such as a command-line
  argument that does not parse.

### Server, database and browser code

- **Tenants**: tenants share the database tables and there is no row-level security, so every
  query on tenant data names the session's tenant, including a lookup by a client-supplied ID,
  and a route that changes data judges the role and scope its design section names (6.8), not
  only the session.
- **Concurrency in the database**: a value the server counts or versions is updated atomically
  or under a row lock, not read and written back at READ COMMITTED; one change stays in one
  transaction; paths that lock the same rows take the locks in the same order.
- **Migrations**: a new file per change, never an edit of one already on `main`; a statement
  that rewrites or scans every row of a growing table says in the pull request why it is safe
  to run in one transaction.
- **Browser code** puts no server, URL or user text into the page as markup (`unsafeHTML`,
  `innerHTML`), and needs nothing the Content Security Policy of design 9.6 refuses (inline
  `style` attributes and scripts, `eval`, other origins).

### Path-scoped rules

Rules that matter only for part of the repository live in `.claude/rules/` and load when Claude
reads or edits a matching file: `generated-code.md`, `worker-crates.md`, `work-folder.md`,
`web-ui.md` (browser code consults Modern Web Guidance, ADR-490).
Personal, uncommitted instructions go in `CLAUDE.local.md` (gitignored).

## Building and testing

```sh
cargo check --workspace --locked
cargo test --workspace --locked
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked
scripts/check-work-refs.sh
scripts/check-adr-index.sh
scripts/check-backlog.sh
```

The workspace tests need PostgreSQL's server binaries (`initdb`, `pg_ctl`, `psql`): the server's
database tests start a throwaway cluster per test, and a missing PostgreSQL fails them. The
helper looks in `NGR_TEST_PG_BIN`, then on `PATH`, then in the highest
`/usr/lib/postgresql/<version>/bin`, then in `PGBIN` (ADR-458); CI sets `NGR_TEST_PG_BIN` from
the runner image. As root the helper runs PostgreSQL as the `postgres` account, so `TMPDIR` must
be a directory that account can enter.
The server's tests also start the pinned RustFS, its bundled object server (ADR-491): run
`scripts/fetch-rustfs.sh` (it downloads the release, checks its recorded SHA-256 and prints the
binary's path) and set `NGR_TEST_RUSTFS_BIN` to that path; CI does so in `core-linux` and
`core-windows`, and a missing binary fails the real-binary tests with one message naming the script.
`scripts/test-fetch-rustfs.sh` tests the script and runs in `repo-checks.yml`.
The agent's Linux user-mode key store has tests against a real Secret Service
(`crates/agent/tests/secret_service.rs`, ADR-496) that run only with `NGR_TEST_SECRET_SERVICE=1`
and then fail, rather than skip, without a session bus or a Secret Service. `core-linux` runs them
after the main nextest run, in a step that installs gnome-keyring and starts it unlocked inside
`dbus-run-session`; run them locally the same way (the step in `ci.yml`), never against the
keyring of your own desktop session.
The stand-in ECU's tests on a virtual CAN interface (`crates/ngr-stand-in-ecu/tests/vcan.rs`, ADR-275
item 5) run only with `NGR_TEST_VCAN=1` and then fail, rather than skip, without `vcan0` or the
`can-isotp` kernel module; `core-linux` runs them after the main nextest run, in a step that loads
`vcan` and `can-isotp` and creates `vcan0`, and locally they need the same (`sudo modprobe vcan
can-isotp`, `sudo ip link add dev vcan0 type vcan`, `sudo ip link set up vcan0`).
Five owner checks (`server`'s and `ngr-oplog`'s `*_as_root` unit tests) give a file to another
account, which needs root: they run only with `NGR_TEST_AS_ROOT` set and then fail, rather than
skip, unless run as root. `core-linux` runs them in a step of its own, the already-built test
binaries under `sudo`; locally, run the same step (in `ci.yml`).
The agent's Windows key store (ADR-507) has real-DPAPI tests that run in `core-windows` with no
variable (a debug agent selects it with `NGR_AGENT_KEY_STORE=dpapi`), and four gated tests,
`crates/agent/tests/windows_service_account.rs`, `windows_service_connect.rs`,
`windows_service_register.rs` and `windows_installer.rs`, that run only with
`NGR_TEST_WINDOWS_SERVICE_ACCOUNT=1` and then fail, rather than skip, if it cannot create a
service under `NT SERVICE\<name>` (they need an elevated account). A `core-windows` step runs them
with `--success-output immediate` to keep the facts they print; they create and delete services,
so run them locally only on a machine you can afford that on. `windows_installer.rs` also
installs at the fixed places a release agent uses (`%ProgramFiles%\nekoguruma`,
`%ProgramData%\nekoguruma`) and refuses to start where an installation exists.

CI runs the tests with [cargo-nextest](https://nexte.st/) instead. The `core-linux` job runs
`cargo nextest run --workspace --locked --profile ci`, then
the doc tests with `cargo test ... --doc`, which leaves out `sim-vci`: it is built only as a
cdylib, and cargo runs no doc tests for one. nextest runs each test in its own process, so the
`#[serial]` worker-crate integration tests run in parallel there (`.config/nextest.toml`).
`cargo test` gives the same results, only more slowly; keep `#[serial]` on tests that share
process-global state, since `cargo test` still needs it. Some of those tests are too
timing-sensitive to run beside other tests on the Windows runner, so the `core-windows` job uses
the `ci-windows` profile, which runs them alone, the restart end-to-end scenarios two at a
time and the rest four at a time, for every test
except the agent's, which run first in a separate nextest run with the `ci-windows-parallel`
profile, and the server's database tests (`server`'s `postgres` binary), which spend much of
their time waiting on the processes they start and run next, eight at a time, with the
`ci-windows-server` profile. On pull requests `core-windows` leaves out
`j2534-0404-service`, which has no Windows-specific code, except for its restart end to end
(`agent_restart_end_to_end`), which a step of its own runs, since its harness ends the agent and
its worker through a Windows job object there. Pull requests also leave out the agent's `runner::` tests on
Windows: they are most of the job's time, the runner has no Windows-specific code, and
`core-linux` runs them. main runs every test on Windows.

A change to the IR, to `diag-frontend`'s conversion or lowering, or to the example ECU changes
the IR golden files (`crates/diag-frontend/tests/golden/`, design 12.1): record an intended change
with `NGR_UPDATE_GOLDEN=1 cargo test -p diag-frontend --test golden` and review the diff.

CI (`.github/workflows/ci.yml`) also checks the worker crates for six targets and runs
`scripts/abi-roundtrip.sh`, which launches `j2534-0404-service` against `sim-vci` built in debug
for a worker target (Linux ARM under qemu-user, Windows on a Windows runner) with the ABI table's
`unsigned long` width. On pull requests the six worker targets are type-checked (`worker-check`,
`cargo check --target`) and `abi-roundtrip` launches the i686 and aarch64 builds. main launches all
four Linux targets, runs the release builds (cargo-zigbuild for Linux, llvm-mingw for the
`*-pc-windows-gnullvm` Windows targets, all on Linux), and launches the Windows debug builds that
`worker-windows` cross-compiles (`abi-roundtrip-windows`), where it also checks that the release
binaries import only DLLs that Windows itself provides (ADR-283). main also runs the agent's
tests in a release build (`agent-release`, `cargo test -p agent --release`), since ADR-247's
read-only release agent rests on code that only a release build compiles; pull requests skip it
to save a release build of the agent's dependencies, so a release-only failure shows on main.
Check it locally with `RUSTFLAGS="-D warnings" cargo test -p agent --release --locked` when you
change `cfg(not(debug_assertions))` code, or a test whose outcome depends on the build's policy (one
that asserts what a debug or a release agent allows or refuses, such as a simulator permission),
since a debug run checks only the debug policy, and say in the PR's test plan that you ran it. The `fuzz` job runs the cargo-fuzz targets in `fuzz/` (its
own workspace, on nightly; `fuzz/README.md`) for 60 seconds each against malformed IR, on main
only; check a change to the IR or to `fuzz/` locally with the commands there. The `miri` job runs
`iso22900`'s library tests under Miri (ADR-516 item 7), on main and on pull requests that change
`crates/iso22900/`, `crates/iso22900-sys/` or `ci.yml`; check such a change locally with
`MIRIFLAGS=-Zmiri-symbolic-alignment-check cargo +nightly miri test --locked -p iso22900 --lib`
(`rustup toolchain install nightly --component miri`). `core-linux` runs `iso22900`'s tests a second time with its `serialized-calls` feature (ADR-517),
and `worker-check` type-checks the feature for the six worker targets. `core-linux` checks on
every pull request that `fuzz/Cargo.lock` is current (`cargo metadata --locked`), since the fuzz
seeds depend on this workspace's crates. On pull requests that change only documentation, `work/`, `.claude/` or `web/`, the
`changes` job in `ci.yml` skips the Rust build jobs, which then count as passed required checks;
`repo-checks.yml` always runs. CodeQL (`codeql.yml`, ADR-283) skips the same changes except
`web/`. Do not run cross-target builds locally unless asked; CI covers
them. One exception: before pushing a change to `cfg(unix)`, `cfg(windows)` or other
platform-specific code, type-check the workspace for Windows, which needs no linker or wine and
catches the dead code and unused `mut` that only a Windows build sees. The TLS provider's C code
(aws-lc-rs, ADR-505) is compiled even by a check, so the pinned llvm-mingw compilers go on `PATH`
first; `scripts/fetch-llvm-mingw.sh` fetches the version CI uses, checks its SHA-256 and prints
its `bin` directory:

```sh
rustup update stable                            # once per session: CI uses the latest stable
rustup target add x86_64-pc-windows-gnullvm     # once per session, about 264 MB
PATH="$(scripts/fetch-llvm-mingw.sh):$PATH"     # once per shell; about 85 MB, 600 MB unpacked
RUSTFLAGS="-D warnings" CARGO_INCREMENTAL=0 cargo check --locked --workspace --tests \
  --target x86_64-pc-windows-gnullvm
```

It checks every crate, `j2534-0404-service` included (its bindings for the target are committed),
adds a few hundred MB to `target/`, and takes about a minute and a half once warm; say in the PR's
test plan that you ran it. `scripts/test-fetch-llvm-mingw.sh` tests the script and runs in
`repo-checks.yml`.
Release builds, linking and running tests for Windows (under wine or otherwise) stay with CI.

The real-hardware checks (design 13.5, ADR-275) are `#[ignore]`d `hw_` tests that CI never runs.
Run them by hand with a hardware profile:
`NGR_HW_PROFILE=<profile.toml> cargo nextest run --profile hardware --run-ignored=only`, after
listing what the profile permits with `cargo run -p ngr-hw-checks -- list`
(`crates/ngr-hw-checks/docs/hardware-profile.md`).

The `msrv` job checks the workspace with the Rust version in `Cargo.toml`'s `rust-version`
(`cargo check --workspace --all-targets`); every other job uses stable, except `fuzz` (nightly for cargo-fuzz; its seeds build with stable) and `miri`. On pull requests it runs
only when a `Cargo.toml`, `Cargo.lock` or `.cargo/` changes, which covers Dependabot's update pull
requests (`.github/dependabot.yml`); main runs it on every push that is not documentation-only
(the workflow's `paths-ignore`). Code that needs a newer compiler therefore shows up on main;
check it locally with `cargo +<rust-version> check --workspace --all-targets --locked` when you
use a recently stabilized language or library feature.

The `deps-audit` job of `ci.yml` checks the dependency tree with cargo-deny (ADR-509, policy in
`deny.toml`) and builds nothing: it fails on a vulnerability, an unsound or yanked crate, a
licence that is not on the allow-list and a source other than crates.io, and on an unmaintained
crate only when a workspace crate depends on it directly. It runs on pull requests that change a
`Cargo.toml`, `Cargo.lock`, `.cargo/` or `deny.toml`, and on every push to main, which also finds
an advisory published later. Run it locally with `cargo deny --locked check`, with the version
the workflow pins (`cargo install cargo-deny --version <version> --locked`, or the release
binary); it needs network access for the advisory database. A new advisory or licence fails the
job and the maintainer decides; an `ignore` in `deny.toml` carries a reason and a backlog item.

The browser UI in `web/` (TypeScript, Lit, Vite; ADR-566) is an npm project with its own
commands (`web/README.md`): `npm ci`, `npm run build`, `npm run licences` (every npm package's
licence against `deny.toml`'s allow-list) and `npm run e2e`, the Playwright tests in Chromium
against a real server that `ngr-e2e-server` (`ngr-server-harness`) starts with PostgreSQL, RustFS,
the built UI and a real debug agent with the simulators (ADR-572). The `web-e2e` job of `ci.yml`
runs them on pull requests that change `web/`, `crates/`, `api/`, `Cargo.lock`, `deny.toml`,
`scripts/fetch-rustfs.sh` or `ci.yml`, and on every push to main. The Rust build does not need
npm.

`dependabot-auto-merge.yml` turns on GitHub auto-merge (squash) for Dependabot's grouped Cargo
minor/patch pull request only, so it merges once the required checks pass (ADR-248). Dependabot's
other pull requests (Cargo updates Cargo treats as breaking, such as 0.22 to 0.23, updates of
`p256`, `zbus` and `flatbuffers`, which the group leaves out (ADR-459, ADR-496, ADR-554), GitHub Actions and the npm packages of `web/`) wait for the maintainer like
any other.

Compiler warnings fail CI: `core-linux`, `core-windows` and `worker-check` build with
`RUSTFLAGS=-D warnings`, and `core-linux` runs `cargo fmt --check`. Clippy is not run in CI
(it would add a build to every pull request); run it locally before pushing, and say in the PR's
test plan that it was clean. Silence a warning for code that
is unused only until later work lands with `#[expect(..., reason = "...")]`, not `#[allow]`, so
the attribute fails the build once the code is used and gets removed ("Rust code" above has the
rest of the lint rules).

## Pull requests

1. Work on the branch you were given; open the pull request as a draft and fill in
   `.github/pull_request_template.md`.
2. Drive CI to green. A failure is fixed at its root cause; never skip, disable or loosen a test
   to get green.
3. Run the automated review loop with the `pr-review-loop` skill: request a review from Codex,
   fix or answer every finding, and re-request until a round is clean or its fixes need no
   re-review under the skill's re-request rule (ADR-251). A PR that changes only the backlog
   files gets no automated review (same ADR). If Codex cannot review (not set up, usage limit
   reached, or a review that stalls or errors again after one re-request on the same commit,
   ADR-360), the skill switches that PR to GitHub Copilot code review for the rest of the PR
   (ADR-312); if Copilot is not available either, or the owner's Copilot
   budget is used up, it falls back to an `edge-case-hunter` pass over the whole diff and tells
   the maintainer. On any pull request, specification or code, the loop pauses after the eighth
   round with findings when more than half of the last four rounds' findings land on lines earlier
   fixes wrote, and asks the maintainer to cut the scope, rewrite or continue (ADR-349,
   ADR-381).
4. Before marking the PR ready, check that nothing deferred during the work exists only in the
   conversation: every follow-up is either done in the PR or added to the backlog (`backlog`
   skill). Items the PR finishes are closed in the same PR.
5. The maintainer (the repository owner) reviews and merges. Do not merge your own PR unless asked.
   The one exception is Dependabot's grouped Cargo minor/patch pull request, which merges itself
   ("Building and testing" above, ADR-248).

Commit messages and PR descriptions follow the same copyright rule as the code.

Both reviewers review against [.github/copilot-instructions.md](.github/copilot-instructions.md)
and the path-specific files in `.github/instructions/`, which restate the rules above as review
priorities (Codex reaches them through [AGENTS.md](AGENTS.md), which points there instead of
repeating them); a path-specific file applies only to the files its `applyTo` globs match. When a
rule in this file changes, update those files in the same pull request; the "Documentation sync"
table is copied into `.github/copilot-instructions.md`. Copilot code review also reads the skills
in `.claude/skills/` when it judges them relevant, so the repository-wide file tells it that those
skills are not review rules.

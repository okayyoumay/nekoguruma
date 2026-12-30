---
applyTo: ".github/workflows/**,.config/**,.cargo/**,scripts/**"
---

# Review guidelines: CI and scripts

Flag as P1:

- **CI cost**: the goal of CI changes here is fewer GitHub Actions minutes, not shorter
  wall-clock time. Flag a workflow change that raises total minutes: new parallel jobs or matrix
  entries, cross-target release builds on pull requests, losing the docs-only skip, or dropping
  build caching. The `msrv` job is an accepted exception, limited to main and to pull requests
  that change a manifest, the lockfile or `.cargo/`; widening its trigger is still a finding.
  So is `agent-release`, the agent's tests in a release build on main only (ADR-247's read-only
  release agent rests on code only a release build compiles); running it on pull requests is a
  finding. So is the `core-windows` step that runs `j2534-0404-service`'s `agent_restart_end_to_end`
  on pull requests (the maintainer's decision: the harness ends the worker in a Windows-specific
  way); widening it to the whole package is a finding. On pull requests `core-windows` also leaves
  out the agent's `runner::` tests, which have no Windows-specific code and run in `core-linux`;
  main runs them on Windows too. Running them on Windows on pull requests again is a finding. So
  is the `core-windows` step that runs the agent's `windows_service_account`,
  `windows_service_connect`, `windows_service_register` and `windows_installer` tests on pull
  requests (ADR-507: the only test of the key store under the virtual service account; ADR-543:
  the only run of `connect --service` under the service control manager; ADR-544: the only run of
  `identity --service` and `register --service` under it; ADR-545: the only run of the Windows
  installer script); widening it beyond those four tests is a finding. So is the `core-linux` step that loads `vcan` and
  `can-isotp` and runs the stand-in ECU's `vcan` test (ADR-275 item 5); widening it beyond that
  test binary is a finding. So is the `core-linux` step that runs `iso22900`'s tests again with its
  `serialized-calls` feature (ADR-517), and the `worker-check` line that type-checks that feature;
  dropping either is a finding. So
  is `fuzz`, the cargo-fuzz targets of
  `fuzz/` for 60 seconds each on main only (design 12.1 asks for fuzzing against malformed IR in
  CI); running it on pull requests is a finding. `miri` runs `iso22900`'s library tests under
  Miri (ADR-516 item 7) on main and on pull requests that change `crates/iso22900/`, `ci.yml` or
  `crates/iso22900-sys/`; narrowing it to main only, or dropping its symbolic alignment check, is
  a finding. So is `web-e2e`, the browser UI's licence check, build, judgement-rule
  test and Playwright tests (ADR-566, ADR-602), on main and on pull requests whose non-Markdown changes touch `web/`, `crates/`,
  `api/`, `Cargo.lock`, `deny.toml`, `scripts/fetch-rustfs.sh` or `ci.yml`; widening its trigger,
  or running it on documentation alone, is a finding. A pull request that changes only `web/`
  (and documentation) runs `web-e2e` and skips the Rust build jobs, whose required checks then
  pass as skipped: that is intended, since no Rust code or test reads `web/`.
- **Required checks**: a change that lets a required check be skipped and so pass without
  running, or that renames or removes a job the branch ruleset requires (`repo-checks`,
  `core-linux`, `core-windows`, `worker-check`, `abi-roundtrip`, `msrv`, `deps-audit`,
  `web-e2e`). `msrv` is skipped on pull requests that change no `Cargo.toml`, `Cargo.lock` or
  `.cargo/` file, `deps-audit` on those that change none of these or `deny.toml`, and `web-e2e`
  on those whose non-Markdown changes touch none of the paths its trigger names; those skips are
  intended.
- **Dependency audit**: `deps-audit` (ADR-509) runs `cargo deny --locked check` with a pinned
  cargo-deny and compiles nothing. Widening its pull request trigger beyond a manifest, the
  lockfile, `.cargo/` or `deny.toml`, building the workspace in it, adding a licence to
  `deny.toml` or an `ignore` entry without a reason (and, for an advisory, a backlog item), or
  allowing a git or other registry source is a finding.
- **Out-of-scope targets**: Windows workers target `*-pc-windows-gnullvm` only (ADR-227). An MSVC
  worker target or MSVC-only build path is P1.
- **Tests weakened**: excluding tests, adding `--skip` filters or loosening a nextest profile to
  get CI green.
- **Dependabot auto-merge**: `dependabot-auto-merge.yml` raises its token to write access for
  Dependabot's pull requests (`pull_request`, ADR-556), so any step that checks out or runs code
  from the pull request is P1, as is widening it beyond Dependabot's `cargo-minor-patch` group,
  or dropping the step that turns auto-merge off after a push by anyone other than Dependabot (other Dependabot updates and all
  human pull requests are merged by the maintainer). Removing a crate from the group's
  `exclude-patterns` in `dependabot.yml` (`p256`, `zbus` and `flatbuffers` today) is a
  trust-boundary change too, P1 unless the pull request records the decision (ADR-459, ADR-496, ADR-554,
  ADR-248).

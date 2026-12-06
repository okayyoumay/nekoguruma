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
  is the `core-windows` step that runs the agent's `windows_service_account` test on pull
  requests (ADR-507: it is the only test of the key store under the virtual service account);
  widening it beyond that one test is a finding. So is the `core-linux` step that loads `vcan` and
  `can-isotp` and runs the stand-in ECU's `vcan` test (ADR-275 item 5); widening it beyond that
  test binary is a finding. So is the `core-linux` step that runs `iso22900`'s tests again with its
  `serialized-calls` feature (ADR-517), and the `worker-check` line that type-checks that feature;
  dropping either is a finding. So
  is `fuzz`, the cargo-fuzz targets of
  `fuzz/` for 60 seconds each on main only (design 12.1 asks for fuzzing against malformed IR in
  CI); running it on pull requests is a finding. `miri` runs `iso22900`'s library tests under
  Miri (ADR-516 item 7) on main and on pull requests that change `crates/iso22900/`, `ci.yml` or
  `crates/iso22900-sys/`; narrowing it to main only, or dropping its symbolic alignment check, is
  a finding.
- **Required checks**: a change that lets a required check be skipped and so pass without
  running, or that renames or removes a job the branch ruleset requires (`repo-checks`,
  `core-linux`, `core-windows`, `worker-check`, `abi-roundtrip`, `msrv`). `msrv` is skipped on
  pull requests that change no `Cargo.toml`, `Cargo.lock` or `.cargo/` file; that skip is intended.
- **Dependency audit**: `deps-audit` (ADR-509) runs `cargo deny --locked check` with a pinned
  cargo-deny and compiles nothing. Widening its pull request trigger beyond a manifest, the
  lockfile, `.cargo/` or `deny.toml`, building the workspace in it, adding a licence to
  `deny.toml` or an `ignore` entry without a reason (and, for an advisory, a backlog item), or
  allowing a git or other registry source is a finding.
- **Snippet scan**: `snippet-scan` (ADR-526) runs `scripts/snippet-scan.sh` on pull requests
  that change a source file, the record (`docs/third-party-code.md`) or the script, with a pinned
  `scanoss` and the read-only token. Running it on pushes to main, granting it write permissions,
  switching it to the SCANOSS GitHub Action, letting it pass when the service cannot be reached,
  or narrowing what counts as a match is a finding. The marker check
  (`scripts/check-licence-markers.sh`) and its test run in `repo-checks.yml`; dropping them is a
  finding.
- **Out-of-scope targets**: Windows workers target `*-pc-windows-gnullvm` only (ADR-227). An MSVC
  worker target or MSVC-only build path is P1.
- **Tests weakened**: excluding tests, adding `--skip` filters or loosening a nextest profile to
  get CI green.
- **Dependabot auto-merge**: `dependabot-auto-merge.yml` runs on `pull_request_target` with a
  write token, so any step that checks out or runs code from the pull request is P1, as is
  widening it beyond Dependabot's `cargo-minor-patch` group, or dropping the step that turns
  auto-merge off after a push by anyone other than Dependabot (other Dependabot updates and all
  human pull requests are merged by the maintainer). Removing a crate from the group's
  `exclude-patterns` in `dependabot.yml` (`p256` and `zbus` today) is a trust-boundary change too, P1
  unless the pull request records the decision (ADR-459, ADR-496, ADR-248).

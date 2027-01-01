---
applyTo: ".github/workflows/**,.config/**,.cargo/**,scripts/**"
---

# Review guidelines: CI and scripts

Flag as P1:

- **PR wait time**: the goal of CI changes here is a shorter wait on pull requests: the time
  from a push until every required check has ended, which the longest required job of the run
  decides (ADR-611). The repository is public, so GitHub Actions minutes on the standard runners
  are not a cost; a change is not a finding only because it adds jobs or minutes. Judge the
  longest job from the pull request's own CI run, or from a recent pull request's run when the
  change adds the first run (`core-windows` is the longest today). Flag a change that lengthens
  the wait: a step added to the longest job, a new job or matrix entry expected to run longer
  than it, a job that newly runs on pull requests that skipped it (documentation-only ones
  included) and is expected to run longer than that pull request's longest job, losing the
  documentation-only skip, or dropping build caching. These steps of the longest job stay
  narrow on pull requests, and widening them is a finding: the `core-windows` step that runs
  `j2534-0404-service`'s `agent_restart_end_to_end` (the maintainer's decision: the harness ends
  the worker in a Windows-specific way), not the whole package; the `core-windows` leaving out
  of the agent's `runner::` tests, which have no Windows-specific code and run in `core-linux`
  (main runs them on Windows too); and the `core-windows` step that runs the agent's
  `windows_service_account`, `windows_service_connect`, `windows_service_register` and
  `windows_installer` tests (ADR-507: the only test of the key store under the virtual service
  account; ADR-543: the only run of `connect --service` under the service control manager;
  ADR-544: the only run of `identity --service` and `register --service` under it; ADR-545: the
  only run of the Windows installer script), not more than those four. Jobs that run on main
  only (`msrv` outside manifest, lockfile and `.cargo/` changes, `agent-release`, `fuzz`, the
  release builds) are a finding on pull requests only when they would run longer than the
  longest job.
- **Coverage kept**: dropping a check that is the only run of its kind is a finding: the
  `core-linux` step that loads `vcan` and `can-isotp` and runs the stand-in ECU's `vcan` test
  (ADR-275 item 5); the `core-linux` step that runs `iso22900`'s tests again with its
  `serialized-calls` feature (ADR-517), and the `worker-check` line that type-checks that
  feature; `agent-release`, the agent's tests in a release build (ADR-247's read-only release
  agent rests on code only a release build compiles); `fuzz`, the cargo-fuzz targets of `fuzz/`
  for 60 seconds each (design 12.1 asks for fuzzing against malformed IR in CI); `miri`, which
  runs `iso22900`'s library tests under Miri (ADR-516 item 7) on main and on pull requests that
  change `crates/iso22900/`, `ci.yml` or `crates/iso22900-sys/`, where narrowing it to main only,
  or dropping its symbolic alignment check, is a finding; and `web-e2e`, the browser UI's licence
  check, build, judgement-rule test and Playwright tests (ADR-566, ADR-602), on main and on pull
  requests whose non-Markdown changes touch `web/`, `crates/`, `api/`, `Cargo.lock`, `deny.toml`,
  `scripts/fetch-rustfs.sh` or `ci.yml`. A pull request that changes only `web/` (and
  documentation) runs `web-e2e` and skips the Rust build jobs, whose required checks then pass as
  skipped: that is intended, since no Rust code or test reads `web/`.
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

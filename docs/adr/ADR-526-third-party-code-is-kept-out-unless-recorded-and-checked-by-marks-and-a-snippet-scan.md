# ADR-526: Third-Party Code Is Kept Out Unless Recorded, and Checked by Marks and a Snippet Scan

**Date:** 2026-12-06
**Status:** Accepted
**Affects:** `CLAUDE.md` ("Third-party code", "Building and testing"), `docs/third-party-code.md`, `scripts/check-licence-markers.sh`, `scripts/test-check-licence-markers.sh`, `scripts/snippet-scan.sh`, `scripts/test-snippet-scan.sh`, `.github/workflows/repo-checks.yml`, `.github/workflows/ci.yml` (`snippet-scan`, the `changes` job's `snippets` output), `.claude/settings.json`, `.claude/agents/implementer.md`, `.claude/agents/doc-sync-checker.md`, `.github/copilot-instructions.md`, `.github/instructions/ci.instructions.md`, `.github/pull_request_template.md`

## Context

The repository is public and MIT-licensed. ADR-509 checks the licences of its dependencies, and
the spec copyright rule keeps standard text out, but nothing covered code that enters the
repository's own files from elsewhere: a function copied from a web page or another repository,
an answer from a question-and-answer site (whose content is published under a share-alike
Creative Commons licence), or code an AI assistant reproduces from its training data. Most of
the code here is written by AI sessions, so the last case is the likeliest, and it carries no
mark that a reader could see. Code under a copyleft licence, or under no licence at all, cannot
be published under MIT; permissively licensed code can, but only with its notice.

## Decision

1. **Rule.** Code written elsewhere is not copied into the repository; it is rewritten from an
   understanding of what it does. Code may be taken in on purpose only under a licence on
   `deny.toml`'s licence allow-list (the same list as for dependencies, ADR-509), keeping any
   notice the licence requires, and only with a row in `docs/third-party-code.md`. Copyleft
   licences and share-alike Creative Commons licences are never taken in, and neither is code
   whose licence is unknown. The rule applies to AI-written code as to any other: an assistant
   that recognises it is reproducing a known project's code rewrites it.
2. **Record.** `docs/third-party-code.md` holds one row per file and source, with a kind:
   `adopted` (code taken in on purpose; its licence is checked against the allow-list),
   `false-match` (a snippet-scan match on code written here, with the reason), or `mention` (a
   file that names a licence or a copy mark in prose and holds no third-party code). It is the
   only list both checks read.
3. **Marker check.** `scripts/check-licence-markers.sh` looks, case-insensitively, for the marks
   copied code tends to bring: licence notices and SPDX identifiers of copyleft and Creative
   Commons licences, copyright lines, links to question-and-answer sites and gists, and "copied
   from" style notes naming a source. It runs over every tracked file in the `repo-checks`
   workflow (it takes under a second) and on each edited file as a Claude Code `PostToolUse`
   hook, beside `check-work-refs.sh`. A file the record lists as `adopted` or `mention` is
   skipped. Generated code, lockfiles, `LICENSE` and the files that define the checks are never
   scanned. The full run also validates the record: each row names a tracked file and a known
   kind, an `adopted` row names its source and its licence is allowed (`A OR B` passes when one
   side is).
4. **Snippet scan.** `scripts/snippet-scan.sh` fingerprints source files (by extension; data,
   configuration, prose and generated code are left out) with `scanoss-py` and matches them
   against the free SCANOSS knowledge base at `api.osskb.org`, which reports whole-file and
   snippet matches with the matched component's package URL and licences. Any match fails the
   scan unless the record has an `adopted` or `false-match` row for that file naming one of the
   component's package URLs; a permissively licensed match fails too, because even a permissive
   licence asks for its notice. The `snippet-scan` job of `ci.yml` runs it on every pull request
   that changes a source file, and on those files only; a pull request that changes the record
   or the scan script scans every source file, so a change of the rules is checked against the
   whole tree. A manual run of the workflow (`workflow_dispatch`) scans every source file. Pushes
   to main do not run it: what reaches main went through a pull request.
5. **The `changes` job** gains a `snippets` output, true when `snippet-scan.sh --list` names any
   file for the pull request. Like the other jobs, `snippet-scan` runs whenever `changes` did not
   succeed, so a failed filter never turns it into a skipped, passing check.
6. **Outage.** The free service answers "at capacity" at busy times. The scan sends one request
   at a time, `scanoss-py` retries a failed request, and the script repeats a failed scan up to
   four times in all, two minutes apart. If the service is still unreachable, the scan fails and
   the job is re-run once the service is back. A run that did not scan never passes, so an outage
   cannot let a match through.
7. **Pinning and permissions.** The job installs `scanoss` from PyPI at an exact version, chosen
   at least two weeks after its release as for cargo-deny (ADR-509 item 3); its dependencies
   resolve when the job runs. The job runs `scanoss-py` directly rather than SCANOSS's GitHub
   Action, because the Action asks for write access to pull requests and checks in order to post
   comments; the job keeps the workflow's read-only token. Only fingerprints leave the runner,
   and the repository is public in any case.
8. **Required check.** `snippet-scan` is meant to be a required check of the main ruleset; adding
   it there is the maintainer's step. Before this decision no file had been scanned, so the pull
   request that introduces it scans every source file once (item 4: it changes the record and the
   script) and records or rewrites what it finds.
9. **Review.** The rule is a P0 item for the automated reviewers (`.github/copilot-instructions.md`)
   and a line of the pull request template, and the `implementer` and `doc-sync-checker` agents
   carry it, so that a copy without marks that the scan misses can still be caught by a reader.

## Rejected

- **Rules and the marker check only.** Code an AI reproduces from memory usually has no mark, so
  the likeliest case would pass.
- **A weekly scan of main instead of a scan per pull request.** It costs nothing on pull requests
  but finds a copy only after it merged. The per-pull-request scan stops it before merge for one
  to two Linux minutes per code pull request, which a public repository does not pay for.
- **SCANOSS's GitHub Action.** It needs write permissions and posts a comment per match; running
  the CLI keeps the token read-only and the output in the job log.
- **Failing only on copyleft matches.** Permissive licences also require their notice, and a
  match with an unknown licence cannot be judged either way.
- **Passing when the service is down.** It would let a copy merge on any day the free service is
  unreachable.

## Consequences

- A pull request that adds marked third-party code, or code the knowledge base recognises,
  fails before merge until the code is rewritten or recorded; a recorded row is part of the diff
  that the reviewers and the maintainer see.
- The scan depends on a free, best-effort public service. When it is down, code pull requests
  wait for it or for a re-run; the job's log says that the request failed.
- Fingerprint matching can miss a copy (heavily edited, or from code the knowledge base does not
  hold) and can match generic code. A false match costs a `false-match` row; a miss is left to
  review.
- Sessions in cloud environments whose network does not allow `api.osskb.org` cannot run the
  scan before pushing; the marker check still runs there.

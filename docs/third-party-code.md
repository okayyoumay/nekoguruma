# Third-party code

Nekoguruma is published under the MIT licence (`LICENSE`). Code written elsewhere, whether it is
copied from a web page, a question-and-answer site, another repository or a crate's source, or
reproduced from memory by an AI assistant, comes with its author's licence, and that licence
travels with the code. This file records every such piece the repository holds on purpose, and
the files that only name a licence. The rules are in `CLAUDE.md` ("Third-party code") and
ADR-526; dependencies are covered separately by `cargo deny` (ADR-509).

Two checks read this record:

- `scripts/check-licence-markers.sh` (the `repo-checks` workflow and a Claude Code hook) fails on
  a licence notice, copyright line, snippet-site link or "copied from" note in a file the record
  does not list as `adopted` or `mention`. It also checks the record itself.
- `scripts/snippet-scan.sh` (the `snippet-scan` job of `ci.yml`) matches the changed source files
  against public open-source code with SCANOSS and fails on a match the record does not list as
  `adopted` or `false-match` for that file and component.

## Kinds

| Kind | Meaning | Source column | Licence column |
|---|---|---|---|
| `adopted` | Code taken in on purpose. Its licence must be on `deny.toml`'s licence allow-list, and the file keeps any notice the licence asks for. | Where it came from: a URL, and the package URL (`pkg:...`) the snippet scan reports, if it matches | The licence, as an SPDX identifier |
| `false-match` | The snippet scan matched code that was written here, or code too generic to belong to anyone. The note says why. | The package URL the scan reported | The licence the scan reported |
| `mention` | The file names a licence or a copy mark in prose (a rule, a citation of a licence) and holds no third-party code. The marker check skips the whole file. | `-` | `-` |

A row names one file; a file with several matched components gets one row per component. Delete
a row when its file no longer holds what it records.

## Record

| Path | Source | Licence | Kind | Note |
|---|---|---|---|---|
| `CLAUDE.md` | - | - | mention | States the third-party code rule and its examples of licences. |
| `.github/copilot-instructions.md` | - | - | mention | Reviewers' P0 item on copied code names example licences and sites. |
| `docs/adr/ADR-490-consult-modern-web-guidance-for-browser-code.md` | - | - | mention | Names the licences of the external guidance it adopts as a reference; no text from it is copied. |
| `docs/adr/ADR-526-third-party-code-is-kept-out-unless-recorded-and-checked-by-marks-and-a-snippet-scan.md` | - | - | mention | The decision itself names the licences and marks it checks for. |

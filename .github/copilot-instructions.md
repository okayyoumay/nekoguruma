# Review guidelines

Nekoguruma (NGR) is vehicle diagnostic software in Rust (crates under `crates/`). Repository rules
are in `CLAUDE.md`; the design document is `docs/system-architecture.md`, cited by section number.
The repository is MIT-licensed and will be public: write review comments as if already public.
More rules for Rust, documentation, CI files, the browser UI and the server's database are in
`.github/instructions/`. The skills in
`.claude/skills/` are workflows for the sessions that write pull requests (for example
`pr-review-loop` answers your findings); they are not review rules, so do not apply them when
reviewing. The same holds for `CLAUDE.md`'s Guidelines on asking the maintainer before changing
an ambiguous instruction and on confirming a design summary after a design answer: they govern
how a writing session works, and a diff cannot show whether they were followed.

## P0

- **Copied standard text.** ISO 22900-2, SAE J2534-1/-2, ISO 14229-1, ISO 14229-2,
  ISO 15765-2, ISO 22901-1 and ISO 17978 are copyrighted, as is any other standard. Flag any
  passage that reads as copied from one of them, quoted or not, at any length, anywhere:
  comments, strings, fixtures, data files, docs, ADRs, commit messages, the PR description.
  Citations give the clause number and paraphrase. Never quote standard text in your own
  comments. A standard's identifiers (service, negative response code or parameter names) are
  terms, not text: do not flag one written as this repository already writes them (one word
  in camel case, as `sim-ecu`'s `Nrc` variants are). A table, or a column of one, reproduced with the
  standard's punctuation and spelling is still copied text.
- **Secrets or private infrastructure**: credentials, keys, tokens, internal hostnames.
- **Vehicle safety**: a write, flash or routine-control job that can run without the
  preconditions and guards of design 5.5, 5.6 and 8.9, or that bypasses the authorization and
  approval levels of section 6.
- **Access control** (design 6.8): a Web API route, server query or event that lets an operator
  read, change or delete another tenant's rows, or rows the operator's allowed-user list and
  roles do not reach. Every query on tenant data names the session's tenant (there is no
  row-level security to fall back on), a lookup by a client-supplied ID is no exception, and a
  route that changes data judges the role and scope its design section names, not only the
  session. Also flag a token or signed decision (session, approval token, instruction) that is
  accepted past its lifetime, for another job, decision or tenant, or more than once where the
  design says once.

## P1

- **Correctness**: logic errors, panics reachable from external input (gRPC, Web API, vendor
  library return values), unchecked FFI results, lost or duplicated messages, races, deadlocks,
  leaks across worker restarts.
- **Concurrency**: where the change has tasks, wakes, timers, leases, retries, reconnects,
  caches or more than one database transaction, walk through the orders the events can come in,
  not only the order the code is written in: a wake or timer acted on late, a timeout racing the
  answer, a reconnect between a send and its acknowledgement, two requests at once, a crash
  between two transactions. Report the concrete order that loses, duplicates or reorders a
  message or a row, leaves a stored value out of step with what it counts, or deadlocks, step by
  step.
- **Tests that cannot fail**, in any language (Rust, TypeScript, shell): a new or changed test
  that passes whatever the code under test does. Among them:
  - it returns early, or passes, when a precondition is missing (root, a binary, a service, a
    network) instead of failing. A gate is fine only as `CLAUDE.md` "Building and testing"
    describes it: an `NGR_TEST_*` variable that a CI step sets, after which the missing
    precondition fails the test; flag a gate no CI step sets;
  - its assertions sit behind a condition the run may not meet (`if let Ok`, `if let Some`, a
    status check, one `match` arm), or it discards the result it names;
  - it checks a bound weaker than its name (`>= 1` for "every"), a few samples where the name
    promises all, or a hand-written list a new variant can miss;
  - it judges "waits", "never" or "after" by sleeping a fixed time instead of observing the
    state, or relies on timing to decide which of two racing steps happens;
  - it restates a constant or mirrors the branches of the code under test, or is a guard test
    that never reads what it guards.
- **Documentation out of sync**: a change without the matching document update in the same
  pull request. A doc that contradicts the code, or a renumbered or removed section of
  `docs/system-architecture.md`, is P1. The mapping (the same as `CLAUDE.md`'s "Documentation
  sync" table):

  | Change | Document |
  |---|---|
  | Design, behaviour, data flow, security model | `docs/system-architecture.md` |
  | Crate added, removed, renamed or re-scoped | `README.md` workspace table, and `docs/worker-crates.md` for worker crates |
  | Worker gRPC interface (`crates/vci-service-interface/src/proto/service.proto`) | `docs/rpc-api-guide.md` |
  | J2534 v04.04 adapter (`j2534-0404-service`) | `docs/j2534-0404-architecture.md`, `docs/j2534-2-support-plan.md` |
  | Server Web API / event stream | `api/openapi.yaml`, `api/asyncapi.yaml` |
  | JSON schemas | `schemas/*.schema.json` and the matching `*.example.json` |
  | Database | a new file in `db/migrations/`, plus `db/README.md` |
  | New domain term | `docs/glossary.md` |
  | Crate scope, policy or detailed design | that crate's `crates/<crate>/docs/*.md` |
  | Non-obvious design decision | a new ADR (see the ADR rule below) |
- **ADRs**: a non-obvious decision (data structure, concurrency model, state machine, protocol
  interpretation, trust boundary) or a surprising spec-driven behaviour without an ADR; a new
  ADR without its `docs/adr/INDEX.md` row and classification entry (one line per ADR under its part and theme, in numeric order); an accepted ADR whose Status names five or more other ADRs with an empty or stale Current Design cell (ADR-613); an `INDEX.md` merge-conflict resolution that drops either side's line or breaks numeric order (such conflicts between ADR pull requests are accepted, not a finding in themselves); a duplicate ADR number; a change that
  contradicts an accepted ADR without superseding it or annotating its Status line.
- **Spec citations**, anywhere (code, docs, scripts, commit messages, the PR description): a
  standard cited without its clause or section number, or an ISO 22900-2 citation that does not
  say whether it targets the 2009 or the 2022 edition.
- **Worker-specific branching in the agent**: agent code (`crates/agent`), or a section of
  `docs/system-architecture.md` or an ADR, that makes the agent behave differently by which
  worker (J2534 or D-PDU API) or which library it drives, where the worker could absorb the
  difference behind the common worker interface (design principle 6, ADR-351). A value one API
  cannot give at all travels through the interface as an explicit absence that the agent treats
  alike for every worker; flag code that tells the workers apart instead.
- **Naming**, in any file type: a new crate, binary or command without the `ngr` prefix; a new
  path or configuration directory named after the project that does not use the full lowercase
  name `nekoguruma` (for example `ngr/` or `Nekoguruma/`); documentation not in English; a new
  documentation file, in any format, whose name is not kebab-case. Exceptions: ADRs
  (`ADR-{NNN}-{short-slug}.md`, plus `INDEX.md` and `TEMPLATE.md` in `docs/adr/`) and
  conventional upper-case files such as `README.md`.
- **Temporary-file references**: a file outside `work/` naming a specific file inside `work/`
  (the folder itself and `work/README.md` are fine). Open items belong in `work/`.
- **Windows type check missing**: a pull request that changes `cfg(unix)`, `cfg(windows)` or
  other platform-specific code whose test plan does not say the local Windows type check
  (`cargo check ... --target x86_64-pc-windows-gnullvm`, with the pinned llvm-mingw on `PATH`,
  `CLAUDE.md` "Building and testing") ran.
- **Tests weakened**: a test skipped, ignored, deleted or loosened to pass CI, or `#[serial]`
  removed from a test sharing process-global state. A real-hardware check (design 13.5, ADR-275)
  is the exception: it is a test named `hw_...`, `#[ignore]`d with a reason naming design 13.5,
  that starts with `ngr_hw_checks::begin` and has its declaration in `ngr_hw_checks::CHECKS`;
  flag an ignored test that is not such a check, or a `hw_` check that misses one of these.
- **IR golden files**: a change to the IR, to `diag-frontend`'s conversion or lowering, or to
  the example ECU whose effect on the IR, the requests or the decoded values is not recorded in
  `crates/diag-frontend/tests/golden/` (regenerated with `NGR_UPDATE_GOLDEN=1`), or a golden-file
  diff that does not match the change described.

## Do not flag

- What `cargo fmt` and `cargo clippy` report. Do flag the lint-override problems that
  `.github/instructions/rust.instructions.md` lists (a missing or false reason, a lowered level,
  a widened override), which Clippy does not judge.
- PR numbers, review rounds and agent names in older ADRs, notes and code comments, including
  the worker crates' (provenance from earlier history). Do flag new text that adds such
  references.
- `todo!()` or short `TODO` comments in code. Flag only a TODO list added to a permanent doc.

## Writing findings

- Lead with the failure scenario: the input or state, and the wrong result.
- Point at the line in the diff; cite the design section or ADR the finding rests on.
- If a finding depends on a standard you cannot read, name the standard, edition and clause
  and say the claim needs checking; do not state the requirement as fact.
- One finding per root cause. Do not repeat a finding already answered on the PR unless new
  code reintroduces it.
- Report everything you find in your first review of a pull request; do not hold findings back
  for a later round.
- On a re-review, report findings in code changed since your previous review; anywhere else,
  report P0 or P1 findings whatever severity you would give them, and any finding you rate
  Medium or higher. Only the remaining new findings, those you rate Low on code that has not
  changed since your previous review and that are not P0 or P1, are not raised; if you notice
  any, give only their number in the summary. Each re-review
  is requested on purpose and spends the owner's review allowance, so it should converge.
- On any pull request, specification or code, the writer pauses the loop after eight rounds
  with findings when more than half of the last four rounds' findings land on lines earlier
  fixes wrote, and the maintainer chooses to cut the scope, rewrite or continue (ADR-349,
  ADR-381). A review requested after a cut or a rewrite counts as a first review: report
  everything you find. After a cut, the part moved to a backlog item is out of scope; do not
  report it as missing from the pull request.
- Write in English.

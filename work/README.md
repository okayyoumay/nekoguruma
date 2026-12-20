> **TEMPORARY WORKING MATERIAL.** Everything under `work/` is consumable: task lists, open items and status notes that are worked through and then deleted. It is not part of the design or the product.

# work/

Rules for this folder:

- Files here describe the current state of the work (what is done, what is next, what is still unverified). Delete or rewrite an entry once it is done.
- Permanent files (`README.md`, `docs/`, `api/`, `db/`, `schemas/`, `crates/`, `scripts/`, `.github/`) must not reference anything in `work/`, and must not depend on its numbering (e.g. "step 3", "task 2").
- When an item here produces a lasting decision, write that decision into the permanent file it belongs to (usually `docs/system-architecture.md` or a crate/folder README), then remove the item from here.
- Every file in this folder starts with the same "TEMPORARY WORKING MATERIAL" line.

## Files

| File | Contents |
|---|---|
| `backlog.md` | Project-wide status and open items, per area |
| `worker-crates-backlog.md` | Open items and known flaky tests of the worker crates (`iso22900*`, `j2534-0404*`, `vci-service-*`), per crate |
| `development-plan.md` | Milestones with goals and exit criteria; says which milestone is current |
| `hmi-protocol-draft.md` | Draft of the agent-server HMI protocol ADR (ADR-340 items 5 and 6), deleted when that ADR is written |

Backlog files are named `*backlog.md`; only they are checked against the backlog format below.

## Backlog format

A backlog file has `##` sections per area (a crate, a folder or a topic). Worker-crate sections have `### Prioritized Backlog` and `### Known Flaky Tests` subsections; another section may end with a `### Known Flaky Tests` subsection of its own (the Server section does).

Each open item is one top-level bullet that starts with its priority:

```markdown
- **P1**: Short statement of what is missing. Where it is (`path`, design section, ADR). Done when: what a reviewer or a test can check.
```

- **Self-contained.** An item names the files, design sections and ADRs it is about. Never write "see the entry above"; items are added and deleted independently.
- **Done when.** New items say how to tell they are finished. Older items may lack it; add it when you touch the item.
- **Order.** Within a section, keep items sorted by priority (P0 first).
- **One item, one piece of work.** Split an entry that holds several independent tasks.
- **No history.** A finished item is deleted, not checked off, struck through or moved to a "resolved" list. Before deleting, write any lasting decision into the permanent document it belongs to, and keep any still-open remainder as a new item.

Priorities:

| Priority | Meaning | Examples |
|---|---|---|
| **P0** | Can cause real harm, or stops all other work. Fixed before anything else starts. | Can brick an ECU or leave a vehicle in an unsafe state; loses or corrupts write-job or journal state (design 5.5 / 5.6); breaks a trust boundary (package signatures, worker auth tokens, journal encryption; design 5.5 / 11); main is red |
| **P1** | Needed for the current milestone (named in the project-wide backlog's Status section), or a development-process item (below). | A missing piece on the milestone's path; a correctness bug the milestone exercises; a gap in a skill, agent definition or review rule |
| **P2** | Should be done, but the current milestone does not need it. | Test gaps outside the milestone path; docs; dev-only dependency advisories |
| **P3** | Nice to have. | Diagnostics, refactors, polish |

- P0 is rare. A backlog with many P0 items has no P0; re-check them against the examples.
- Judge a defect or gap by whether production reaches it (decided by the maintainer, 2026-11-11). Production is the code paths a real run takes: the agent's host, runner, identification and CLI, the workers, and the server, as their real callers drive them. An item is P1 only when production reaches it and the current milestone's outcome depends on it, or when work the milestone does next builds directly on it. An item that only an internal API called directly, a test-only state, or code with no production caller yet can reach is P2 or P3 by its effect, however close it is to a P1 item, and names the caller whose arrival would make production reach it. Write the evidence into the item: the production path that reaches it, or why none does. A residual found while fixing or reviewing an item is judged the same way on its own, not given the fixed item's priority because it is of the same kind; several such residuals of one area go into one item. This does not change P0, development-process items or `Known Flaky Tests` entries.
- Priority is how much the item matters once it can be done, not whether it can be done now. An item that waits on a decision, a vendor or another item states that with a `Blocked on:` clause (e.g. `Blocked on: design 17 P7.`) instead of being lowered to P3; `next-task` skips blocked items. The clause names what unblocks the item: a standard, data or hardware to obtain, another item, or a decision. A design choice that the available specs and ADRs leave open (several readings are defensible) is the maintainer's to make and is written as `Blocked on: the maintainer's decision on ...`; such items are collected for the maintainer rather than picked up, and a `design-advisor` analysis can be attached to help the decision. A question the specs or existing ADRs already answer is part of the item's work, not a blocker.
- An item that another item is blocked on has at least the priority of the highest item it blocks (decided by the maintainer, 2026-10-30, ADR-388): the blocked item cannot be done before it, so the blocker matters as much once it can be done. Raise the blocker when the `Blocked on:` clause is written, and judge it on its own again when the items it blocks are closed, lowered or no longer name it. Development-process items, which are P1 whatever the milestone, raise only a blocker that is itself a development-process item; a product item that one waits on keeps the priority it has on its own.
- A blocked item stays P1 only while the current milestone can unblock it (decided by the maintainer, 2026-11-01, ADR-407). P1 means needed for the current milestone, so a blocked P1 item that serves none of the milestone's exit criteria is judged by what its `Blocked on:` clause waits for: another P1 item, or a chain of them, keeps it P1; something the maintainer can supply (a decision, a purchase, hardware, data) is put to the maintainer, who either supplies it during the milestone or moves the item out; anything else (a later milestone's work, or something outside the project such as an operating-system facility or a vendor) moves it to P2, with its clause naming what unblocks it. This is a judgement of milestone membership, not a lowering because the item cannot be done now. An item that serves an exit criterion is never moved out this way: the maintainer either unblocks it or changes the exit criteria. Moving an item out re-judges the blockers that were raised only for it (ADR-388), and moves any promise of it in the milestone's scope to the section of the milestone that unblocks it in the development plan, or to the plan's open decisions when no milestone does. When a `Blocked on:` clause is removed, the item's priority is judged again against the current milestone.
- Work is tied to a milestone through that milestone's exit criteria in the development plan, written as goals that each cover a group of items, not through a tag on each item (decided by the maintainer, 2026-11-12, ADR-464). A P1 item of the current milestone names the criterion it serves in a `Milestone:` clause; items for later milestones stay P2 until their milestone becomes current. The `milestone-exit` skill's `coverage` mode, also run in the weekly re-evaluation of the plan, finds goals that no exit criterion checks and P2 work that no milestone covers, and proposes criteria for the maintainer to choose.
- When the milestone changes, re-check the P1 and P2 items against it. The `milestone-exit` skill counts what is left of a milestone, sweeps the P2/P3 items for work it should still take and its blocked P1 items for work it cannot unblock, and does this re-check when it closes the milestone; the close starts with a sweep, so no separate one is needed first.
- Every entry under a `Known Flaky Tests` section counts as **P1**, whatever the milestone (decided by the maintainer, 2026-10-04): a flaky test makes red CI ambiguous and hides real regressions. Fixing one means finding the cause and making the test deterministic (never skipping, disabling or loosening it), then deleting the entry. `next-task` ranks these entries with the P1 items.
- A development-process item counts as **P1**, whatever the milestone, unless it meets P0 (decided by the maintainer, 2026-10-08): every later task runs through the process, so a gap there costs more each time it is put off. A development-process item changes how the work itself is done rather than the product: the backlog rules and how priorities are judged, documentation and ADR conventions, `CLAUDE.md`, the agents, skills and rules in `.claude/`, the review guidelines in `.github/` and the scripts that check these rules, and work whose main effect is to shorten the pull-request CI run that every pull request waits on (added by the maintainer, 2026-10-15). Shortening only main's CI is not a development-process item. Product CI coverage (a target or test that CI does not run) and build warnings are not development-process items. Keep these items in the project-wide backlog's "Development process" section; `next-task` ranks them with the items on the milestone's path. They are not part of a milestone's exit: a milestone can close while one is open.

Sections that are not item lists are exempt from the bullet format: `Status`, `Unverified Assumptions`, `Known Flaky Tests` and anything below them. A known flaky test entry names the test, the symptom, how to confirm it in isolation, and what is known about the cause. These entries carry no priority prefix; they are all P1 (see the list above).

`scripts/check-backlog.sh` checks the header line and the priority prefix of every item; it runs in CI.

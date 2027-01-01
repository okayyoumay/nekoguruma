# ADR-613: The ADR Index Is Grouped by Part of the System and Points to the Current Design

**Date:** 2027-01-01
**Status:** Accepted
**Affects:** `docs/adr/INDEX.md`, `scripts/check-adr-index.sh`, `CLAUDE.md` ("Architecture
Decision Records"), `.github/copilot-instructions.md`, `.claude/skills/adr-number-reservation/`,
`.claude/skills/pr-review-loop/`, `.claude/agents/doc-sync-checker.md`, `.claude/agents/code-scout.md`,
`docs/worker-crates.md`

## Context

`docs/adr/INDEX.md` lists about six hundred ADRs in one table and, below it, in 29 theme
sections. The themes came from the worker crates (ADR-001 to ADR-226): twenty of them are
worker themes such as "CLL Lifecycle" or "Tester Present". The ADRs that followed, for the
agent, the server, the IR and the process, were added to the few themes that came closest, so
the sections no longer say which part of the system an ADR is about. The communication log's
ADRs sat under "Timestamps / Clock", job delivery, on-site approval and the offline kit under
"Agent Identity", and the object store and the Windows installer under "Configuration &
Deployment". A reader who wanted the server's decisions had to search the whole list.

The table has a second problem. An ADR that a later ADR amends stays `Accepted` and gains an
annotation in its Status. More than three hundred rows carry such annotations, and about forty
name five or more amending ADRs. For those rows the decision as it stands can only be rebuilt by
reading the ADR and each amendment in order, although the design document and the crate
documents already describe the current design.

## Decision

1. **Parts, then themes.** The classification section is "Classification by Part of the
   System". Its `###` headings are the parts: Worker Crates, Platform and Worker Launch, Agent,
   Server, Diagnostic IR and Frontend, Web UI, Simulators, Mocks and Hardware Checks, and
   Project-Wide. A part with several themes has `####` theme headings under it; a part with one
   theme lists its ADRs under the part heading. The worker themes stay, under Worker Crates,
   with one added for the worker crates' test harness. Every ADR from ADR-227 on that is not about a worker crate was assigned again
   to the part and theme it decides for. An ADR that decides for several parts is listed under
   each, as before.
2. **An overview before the table.** The index opens with a short section that names the parts,
   with the number of ADRs in each, what they cover and a link to each part's heading.
3. **A Current Design column.** The main table has a fifth column, "Current Design". It stays
   empty unless the row's Status is `Accepted` and names five or more other ADRs. In that case it
   says where the design as it stands now is described: design sections (written "design 5.6")
   and the section of a crate document, by file and heading, or by the item a section holds when
   no heading of its own covers it. It points to the description and
   does not restate it, so it does not go stale as the text changes. Under this rule the column
   starts with 41 rows filled, the rows that already name five or more ADRs, not the 38 counted
   when the rule was chosen.
4. **When it is filled.** The amendment that brings a row's Status to five or more named ADRs
   also fills its Current Design cell. A later amendment that moves the description updates the
   cell. A new ADR's row starts with the cell empty.
5. **Checked.** `scripts/check-adr-index.sh` accepts ADR lines under a part or a theme heading,
   checks numeric order under each, and fails when a table row does not have the five columns
   or when an accepted row that names five or more other ADRs has an empty Current Design cell.
   It cannot judge whether a cell points to the right place. The reviewers check that.

## Consequences

- The index is still maintained by hand, and parallel ADR pull requests still conflict at the
  end of the table and at the end of a shared theme (CLAUDE.md, "Index conflicts").
- The count of five is counted from the ADR numbers the Status names, so a Status that names the
  same amending ADR twice counts it once, and a superseded row never needs the column.
- A part's theme list can grow long, as the Agent's communication-log theme has with more than
  fifty ADRs. Splitting a theme later is an edit of this section alone, since no other file
  names the themes.

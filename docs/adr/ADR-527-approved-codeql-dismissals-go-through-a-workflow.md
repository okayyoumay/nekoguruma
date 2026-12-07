# ADR-527: Approved CodeQL Dismissals Go Through a Workflow, and Won't Fix Stays Manual

**Date:** 2026-12-07
**Status:** Accepted
**Affects:** `.github/workflows/codeql-alert-dismiss.yml`, `.claude/skills/codeql-alerts/SKILL.md`

## Context

The `codeql-alerts` loop reports alerts it judges false positives or test-only code with a
recommended dismissal reason, and the maintainer then dismissed each one by hand in the
Security tab. Claude sessions cannot do it themselves: the session proxy sends the Claude
GitHub App's credential on every `api.github.com` request, whatever token the session holds,
and that app has no code scanning permission. The same app can start a workflow
(`workflow_dispatch`), and a workflow's own token can be given `security-events: write`.

The repository is public, so a workflow's input is public too, and a dismissal comment says how
the maintainer judged the alert. Anyone can run CodeQL on the public code and get the same
alerts with their places, so the judgement is the only thing such a comment adds. That costs
nothing for test-only code, little for a false positive (it helps an attacker only if the
judgement is wrong), and much for "won't fix", which admits a real weakness that stays.

## Decision

1. **Dismissal by workflow, after approval.** `codeql-alert-dismiss.yml` is started by hand
   only, on `main`, with a JSON list of alert numbers, reasons and comments. It dismisses with
   its own token. Claude starts it only with alerts the maintainer approved in the project in
   answer to the report that recommended them; the approval is asked for each report, never
   assumed for a category.
2. **Comments by reason.** "False positive" and "used in tests" carry a short, non-blank comment (at most
   280 characters, GitHub's limit) saying why the alert is not a problem, and nothing that
   describes a weakness.
3. **Won't fix stays manual.** The workflow refuses "won't fix" at any severity: even with a
   fixed comment, a dismissal by a public run says that a real weakness stays. The maintainer
   dismisses those in the Security tab, and the reasoning stays in the project. ADR-246 item 3
   still holds: nothing public describes a real weakness that outside input may reach.
4. **All or nothing on input.** The workflow checks every entry (a well-formed list, a known
   reason, the comment rule, an open CodeQL alert on `main`) before it dismisses any, logs only
   alert numbers and outcomes, and then starts "CodeQL alert hand-off" so the next run sees the
   changed list.

## Alternatives considered

- **A personal token in the session environment.** Rejected: the proxy replaces the session's
  credential, so the token never reaches GitHub.
- **Dismiss "used in tests" without asking.** Rejected for now: the verdict is the session's,
  and a wrong one would hide a real alert with no one having looked at it.
- **"Won't fix" through the workflow with a fixed comment** (or only for alerts below high).
  Rejected by the maintainer: a public run that dismisses an alert as "won't fix" admits a
  known, unfixed weakness at that place, whatever the comment says.
- **A per-alert comment for every reason.** Rejected for "won't fix", which would publish the
  reasoning behind a known, unfixed weakness.

## Consequences

- The maintainer's part shrinks to answering the report; the dismissal and the next hand-off
  follow without a visit to the Security tab, except for "won't fix".
- Anyone with write access can start the workflow, as they could dismiss alerts in the Security
  tab; the workflow adds no access that write access did not already give.
- A dismissal reason chosen wrongly is undone by reopening the alert in the Security tab.

# ADR-602: The Server Judges Work-Record Values Against `pass` and Computes Completeness on Read

**Date:** 2026-12-30
**Status:** Accepted
**Affects:** design 4.3.1 and 9.6; `crates/server` (`work_records`), `db/migrations/0035_work_record_verdicts.sql`, `db/README.md`, `api/openapi.yaml`, `web/`; supersedes the part of ADR-585 item 8 that judges neither `required` nor `criteria.pass`

## Context

A record template marks items `required` and gives them `criteria.pass` (design 4.3.1). ADR-585
item 8 judged neither at a write, so a value that failed its pass was stored like any other and
nothing said whether a record was finished.

## Decision

1. **The server judges, and a failing value is accepted.** At each item write the value is judged
   against `criteria.pass` of the record's template version. All conditions stated must hold for
   `ok`, otherwise the verdict is `ng`: `min` and `max` are inclusive bounds, `equals` is JSON
   equality and `oneOf` membership by the same equality. All four compare numbers by one rule,
   the exact value as parsed: a 64-bit integer is itself, any other number the 64-bit float
   nearest to its text. The value judged is the one the database answers for it (item 3), and
   the text is the one that answer has. So `12` is `12.0`, equality is transitive, and `max: 9007199254740992`
   fails the value `9007199254740993`. A number that is no 64-bit integer carries no more
   precision than that float. A pass that states no condition is met. An item without `pass`, and an empty value, have no
   verdict. The verdict refuses nothing: `criteria.min`, `criteria.max` and `criteria.maxLength`
   stay the bounds that refuse.
2. **A condition the value's type cannot meet is not met.** `min` or `max` on a text, choice or
   boolean item gives `ng`, as does an `equals` of another type. Refusing such a template when it
   is registered was the alternative; templates already stored are never changed, so a rule for
   them is needed in any case, and one rule covers both.
3. **The verdict is stored** in a nullable column of the item and of the history row, written by
   the statement that writes the value, in the same transaction. The migration rewrites nothing.
   It is judged on the stored representation: the writing transaction first asks the database for
   the value as `jsonb` returns it. A `jsonb` number is a `numeric`, which keeps the digits of
   the text it was given, so a float sent with an exponent can read back as another number:
   `1.0000000000000001e+18` is parsed to the float 1000000000000000128 and read back as the
   integer 1000000000000000100. Judging the request's value would give such a write a verdict
   other than the one the same stored value gets on read.
4. **Empty** is `null` or a string of only Unicode white space; `false` and 0 are values. An
   `attachment` item holds no value yet, so it is always empty. Clearing a required item is
   accepted.
5. **Completeness is computed on read.** A record is complete when every required item of its
   template version has a value. The record answers `complete`, `missingRequired` and `failed`,
   each item its `verdict`, and each record of a dataset's list `complete` and `failedCount`.
   Nothing about completeness is stored.
6. **Rows without a verdict** are judged when they are read, by the same rule. Template versions
   never change, so the result is the one a write would have stored. Their history rows keep
   none.
7. **The browser shows the same rule while a value is typed** and the server's answer after a
   save. One table of cases holds the Rust and the TypeScript rule to each other.
8. **The change feed and the audit log are unchanged.** A change still names what to read again,
   and the read carries the verdicts.

Rejected:

- Filling the stored verdicts of earlier rows when the server starts: a pass over every row and
  its template, for a result that a read computes.
- Passing a value that meets any one of the conditions: a template that states two bounds means
  both.
- Putting the verdict in the change feed's payload: the feed holds no written value or anything
  derived from one (ADR-597).

## Consequences

- A required item that nobody can write keeps its record incomplete: an `attachment` item, and an
  item with `autoFill` while nothing fills it. The work that lets either hold a value decides when
  it counts.
- Reading a record now needs its template to read back; a damaged one fails the read with a 500,
  as it already failed a write.
- A list of records reads each record's items and template.
- A list of a dataset's records parses every record's template. A stored template version that a
  later, stricter parser rejects therefore fails the whole list with a 500, where it failed only
  writes before.
- JavaScript reads every number as a 64-bit float, so the browser cannot tell apart integers
  beyond that precision, in a value or in a template's condition. Its form sends no such value,
  and its hint may differ from the server's answer for such a condition; the server's answer
  counts.
- Nothing is signed off or locked: a complete record can still be edited.

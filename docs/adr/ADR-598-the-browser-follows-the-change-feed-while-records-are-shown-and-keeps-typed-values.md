# ADR-598: The Browser Follows the Change Feed While Work Records Are Shown and Keeps Typed Values

**Date:** 2026-12-29
**Status:** Accepted (item 3: `annotationDeleted` reads nothing either, ADR-599)
**Affects:** design 9.6; `web/` (`work-records.ts`, `record-item.ts`, `poller.ts`, `api.ts`,
`job-view.ts`, `on-site-approval.ts`); extends ADR-597 item 9 (the client's contract) and ADR-585 (an item write names the version it was made against); uses ADR-573's polling rules

## Context

ADR-597 gives a client a feed that says what to read again and the order in which to start
following it. It leaves open when the browser follows the feed, what it does when a read fails,
and what happens to a value the operator has typed but not saved when the item it belongs to
changes. The last decides which version a save names, and so whether another session's write can
be replaced without the operator having been asked. Following the feed also sends requests with
no action of the operator, which keeps the session alive (design 6.4).

## Decision

1. **When.** The view follows the feed only while the records of a dataset are shown, an empty
   list included. It does so under the job reads' rules (ADR-573): a read two seconds after the
   last one ended, none while the page is hidden, and none after 15 minutes without user input
   until the operator presses Resume updates or reloads the records. Closing the view ends it.
2. **Start.** The head is taken before the records are read. If that fails, the first read of the
   feed takes it and reads the records again.
3. **What is read.** Changes of other datasets are passed over. A `workRecordCreated` or
   `workRecordItemWritten` reads the named record again, or adds it when it is not shown.
   `annotationAdded` reads nothing, as the view shows no annotation. Any other kind reads the
   dataset again: its list, every record shown, and the records not shown yet. The writes of the
   view's own session are not told apart.
4. **Cursor.** It moves only after every read the changes named has succeeded, so a failed read
   is named again. One read of the feed takes at most 20 pages; the rest is taken by the next.
5. **Failures.** On 410, or on 400 for a cursor the server no longer accepts, the next read takes
   the head again and reads the dataset again. A 404 of the dataset's record list or of a record
   ends the following and says that it is gone. Any other failure, an answer the view cannot use
   included, is shown and tried again; a 404 of a record template is one of these, as templates
   are never removed. A lost session ends the following.
6. **Typed values.** A value control the operator has not changed is refilled with a newer stored
   value. One they have changed keeps what they typed; the new stored value is shown with a
   message that it changed. The save still names the version the value was typed against, so the
   server refuses it as stale, and saving again, against the version now shown, replaces the newer
   value, unless the typed value equals the stored one (ADR-585 item 7 answers it as unchanged).
   A value typed while the view's own write was under way names the version that write made.
7. **Older reads.** A read that answers an item at a lower version than the one the view holds,
   as one that began before the view's own write can, is ignored for that item.

## Consequences

- Another session's write is never replaced by a first save: the operator is refused once even
  when the message already showed the new value, unless the typed value equals the stored one
  (ADR-585 item 7 answers it as unchanged).
- Nothing is merged. A change to the same or another field made during an edit is compared by
  hand.
- A read that throws is shown with its caller's message and tried again in `poller.ts`, so this
  also holds for the job view and the on-site approval.
- A removed dataset is not announced (ADR-597 item 7), so an open view shows it until a read
  answers 404 or the records are reloaded.
- An open, visible view in use sends a request every two seconds, and ends doing so early enough
  for the server's idle logout to run. A read that finds changes sends at least two requests of
  the feed (until it is caught up) and then the reads the changes name.
- A view that shows annotations has to read them again on `annotationAdded`.

Rejected:

- Replacing what was typed with the new stored value: the operator loses input to another
  session's action.
- Naming the new version once it has been shown, so that the first save replaces it: a change that
  arrives as the operator presses Save would be replaced unseen, and carrying a typed value over
  to a newer version is a merge decision.
- Not re-reading a record that has unsaved input: its other items would stay stale.
- Following whenever a job view is open: it would send requests, and keep the session alive, for
  data that is not shown.
- Moving the cursor before the reads succeed: a change whose read failed would not be named again.

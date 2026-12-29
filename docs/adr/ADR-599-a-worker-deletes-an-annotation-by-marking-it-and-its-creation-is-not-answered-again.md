# ADR-599: A Worker Deletes an Annotation by Marking It, and Its Creation Is Not Answered Again

**Date:** 2026-12-29
**Status:** Accepted
**Affects:** design 4.3, 4.4 and 6.8; `crates/server` (`annotations`, `change_feed`, `audit`), `web/` (`work-records`, `api`), `db/README.md`, `api/openapi.yaml`, `api/asyncapi.yaml`; refines ADR-586 items 1, 4 and 7, extends ADR-597 item 5 and ADR-598 item 3

## Context

Design 6.8's role table gives the Operator role the editing of work records, and the adding and
deleting of annotations. ADR-586 left annotations with no route that changes or removes one. A
deletion has to say who may make it, what a repeat of it and of the annotation's creation answer,
and how a second session learns of it.

## Decision

1. **Route.** `DELETE /v1/datasets/{datasetId}/annotations/{annotationId}`, with no body and no
   base version: there is nothing to edit, so a deletion cannot overwrite what its sender has not
   seen.
2. **Access.** That of adding one: the dataset's read rule, then the role `worker` with no scope.
   The author is not special, as any worker who reads a dataset writes its work records. A caller
   who reads and may write gets 404 `NO_SUCH_ANNOTATION` for an ID the dataset has no annotation
   of, another dataset's annotation included.
3. **Soft delete.** `deleted_at` and `updated_at` are set and `version` is raised. The row stays
   until its dataset is removed: the ID stays taken, and a repeated creation is told from a new
   one. The retention passes' counts of removed annotations include it.
4. **Repeats.** Deleting a deleted annotation is 204 again, as removing a retention setting that
   is not there is (`api/openapi.yaml`), so that a client that lost the answer can send the request again.
   The update names `deleted_at IS NULL`, so of any number of requests one marks the row, and only
   that one writes the audit row and the change. An update that marked nothing is followed by a
   read of the row's `deleted_at`: no row is 404, a deleted one 204. A creation can commit between
   the two statements, so a row that reads as live is updated once more, in the same transaction;
   the second update either marks it or finds it deleted by another request. A row that is live
   after that is a broken invariant: 500, logged with the IDs, and nothing is written.
5. **A repeated creation** of a deleted annotation, with the same dataset, target, text and
   verdict, is 409 `ANNOTATION_DELETED`. Another dataset or content under the ID stays 422
   `ANNOTATION_ID_IN_USE`.
6. **The list** leaves deleted annotations out.
7. **Records of it.** One audit row, `annotationDeleted`, with the columns and detail of
   `annotationAdded`, and one change of the kind `annotationDeleted` with `annotationId`, both in
   the update's transaction. The change is appended last, as every writer's is (ADR-597 item 2).
8. **The browser.** The work-record view reads nothing on `annotationDeleted`, as on
   `annotationAdded` (ADR-598 item 3): it shows no annotation.

## Consequences

- A deleted annotation's target, text and verdict stay stored until the dataset is removed. No
  route reads or restores them.
- A client that does not know `annotationDeleted` reads the dataset again (ADR-597 item 5).
- A view that shows annotations has to read them again on `annotationDeleted` too.

Rejected:

- Deleting the row: a repeated creation would make the annotation again, and nothing would say
  that a second deletion had a first.
- 404 for a second deletion: a client that lost the first answer could not tell success from a
  wrong ID.
- 200 with the stored annotation for a repeated creation: it tells the sender that an annotation
  the list leaves out is there.
- Deletion by the author only: a wrong annotation of an absent operator would stay.

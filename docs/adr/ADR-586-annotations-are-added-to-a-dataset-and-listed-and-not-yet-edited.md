# ADR-586: Annotations Are Added to a Dataset and Listed, and Not Yet Edited

**Date:** 2026-12-27
**Status:** Accepted (item 1: the change feed is built by ADR-597, and annotations are deleted, using the columns, by ADR-599; items 4 and 7 refined by ADR-599 for deleted annotations)
**Affects:** design 4.3 and 6.8; `crates/server` (`annotations`, `work_records`, `audit`), `db/migrations/0028_annotations.sql`, `db/README.md`, `api/openapi.yaml`; refines ADR-584 item 6 for annotations

## Context

Design 4.3 overlays annotations on acquired data as independent records, and ADR-584 has them go
with their dataset and be written under item 6. It leaves open the routes, what an annotation
holds, what its target is and whether one can be changed.

## Decision

1. **Two routes.** `POST` and `GET /v1/datasets/{datasetId}/annotations` add an annotation and
   list a dataset's. No route edits or deletes one; the columns `version`, `updated_at` and
   `deleted_at` stay unused until editing, merge and the change feed are built.
2. **The target is free text** of 1 to 256 Unicode scalar values: a DTC, a freeze frame, a PID, a
   procedure result or a range, as the writer names it. It is one line, with no control character
   (line feed, carriage return and tab included), and is not white space alone. The server does not
   check it against the dataset.
3. **Content.** `text`, 1 to 4000 scalar values, and `verdict` (`ok`, `needsCheck`, `ng`) are each
   optional, and at least one of them is given. A `text` of white space alone is refused as an
   empty one is, so it never counts as that one, and a verdict beside it does not save it. `text`
   holds no control character other than line feed, carriage return and tab.
4. **Access, ID and repeats** are those of a work record (ADR-585 items 4 and 5). The read rule
   is the dataset's, so only a `procedure` dataset is annotated today; adding also takes the role
   `worker` with no scope. The client's UUIDv7 is the idempotency key: the same ID with the same
   dataset, target, text and verdict answers 200 with the stored annotation, and with another it
   is 422 `ANNOTATION_ID_IN_USE`. There is no limit of one per target.
5. **The author** is the session's operator, named by ID.
6. **One audit row**, `annotationAdded`, per added annotation, with the job, agent and VIN of the
   dataset's job and no target, text or verdict.
7. **The list** is by creation time, then ID, unpaged.

## Consequences

- A wrong annotation stays until its dataset is removed; a correction is another annotation.
- Nothing can group or find annotations by what they are about until targets are typed.
- A repeat is compared with what is stored, so editing will need another way to tell a repeated
  creation from another one.

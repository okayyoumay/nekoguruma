# ADR-584: Record Templates Are Versioned Server Data; Work Records and Annotations Go With Their Dataset

**Date:** 2026-12-26
**Status:** Accepted (item 6 refined by ADR-585 and ADR-586; the change feed it defers is built by ADR-597)
**Affects:** design 4.3.1 and 6.8; `crates/server` (`record_templates`, `audit`), `db/migrations/0026_record_templates.sql`, `db/README.md`, `api/openapi.yaml`, `schemas/record-template.schema.json`; complements ADR-583 item 8

## Context

Design 4.3.1 makes record templates an extension point of their own, and the schema already had
tables for work records, their history and annotations, but nothing stored any of them. A
`procedure` dataset is removed with its job's result (ADR-583 item 8), so what happens to the
records made about it has to be decided before they can be written. Extension packages
(import signing and distribution, design 9.4 and 11.1) are not built.

## Decision

1. **Record templates have their own table, `record_templates`, not `extensions`.** A row of
   `extensions` describes a signed package in the object store, with a manifest digest, a core
   version range and a licence. A template registered by an administrator has none of these and
   is read by the server to judge values, so it is kept as text in the database. Packaging and
   signing templates as extensions is left to the work on extension packages.
2. **The server assigns versions.** A new `id` is version 1; a body that differs from the latest
   version of its `id` is one more. Earlier versions are kept and never changed, since a work
   record names the `id` and version it was made from (`work_records.template_version` becomes an
   integer). The same bytes as the latest version answer that version and write nothing, so a
   repeated request is harmless; "the same" is the SHA-256 of the body as sent, so a change of
   white space is a new version, and the bytes of an earlier version that is not the latest are a
   new version too. Stores of one `id` take turns through a transaction-scoped advisory lock.
3. **An administrator registers; every signed-in operator of the tenant reads.** Registering
   needs the role `admin` with no scope: a template applies to every vehicle model of the tenant.
   A template is form definitions and holds no vehicle data.
4. **The server judges a template as the schema does, and a little more.** Template and item IDs
   are 1 to 128 of `A-Z a-z 0-9 . _ -` starting with a letter or digit, so they are path
   segments as they are; item IDs and an item's choice values are unique; a choice item has at
   least one choice; a choice value holds no control character; a manual override names another
   item. A body is at most 64 KiB. The server also refuses what the schema would pass but its
   reader does not take: a number written with a fraction or an exponent (`1.0`, `1e3`) for an
   integer member, an integer member outside the signed 64-bit range, a number outside the range
   of a 64-bit float, a member name repeated in an object the schema describes, and arrays and
   objects nested 128 deep or more.
5. **Work records and annotations are removed with their dataset.** A work record made for a
   `procedure` dataset, and an annotation of a dataset, are to be deleted by a cascade of the
   dataset's removal, which comes with the migration of the routes that write them. They follow
   the dataset's retention (ADR-583 item 8). Where a maintenance record has a statutory
   retention period, the dataset's retention is lengthened to it; records are not detached from
   their data and kept. This decision covers only work records bound to a `procedure` dataset.
   The records design 4.3.1 ties to no procedure (intake inspection, customer complaints,
   overall findings) are not stored yet; their retention, read rule and VIN deletion are decided
   with them.
6. **How records are written** (binding on the routes that write them):
   - Writing needs the role `worker` and the job's read rule (ADR-567).
   - Record and annotation IDs are UUIDv7 made by the client, and creation is idempotent
     (design 4.4).
   - An edit names the item version it was made against; a mismatch is 409. Three-way merge comes
     later.
   - A value is validated against the record's template version when it is written.
   - Changing a numeric value that exists needs a reason (design 4.3).

## Consequences

- Templates cannot be deleted or withdrawn; a wrong one is replaced by a later version. The
  list is not paged.
- Deferred: auto-fill from acquired values, values of `attachment` items, choosing the
  model-specific template for a vehicle (`appliesTo` is stored and not read), and the change
  feed.
- A dataset's removal takes what people wrote about it, so the retention setting has to account
  for the records an operator must keep.

# ADR-585: Work Records Are Bound to a `procedure` Dataset and Written One Item at a Time

**Date:** 2026-12-27
**Status:** Accepted (item 5's locks are followed by the change-feed head row, ADR-597; item 6's `baseVersion` chosen by ADR-598 for a value typed in the browser; item 8's not judging `required` and `criteria.pass` is superseded by ADR-602)
**Affects:** design 4.3.1 and 6.8; `crates/server` (`work_records`, `datasets`, `audit`), `db/migrations/0027_work_records.sql`, `db/README.md`, `api/openapi.yaml`; refines ADR-584 item 6

## Context

ADR-584 stores record templates, says that a work record of a `procedure` dataset goes with that
dataset, and binds the routes that write records (item 6): the role `worker` and the job's read
rule, a client-made UUIDv7 ID and idempotent creation, a 409 for an edit made against a stale item
version, validation against the record's template version and a reason for a changed number. It
leaves open the routes, the binding in the database, how a repeat of a request is told from
another request, and what each refusal answers.

## Decision

1. **Routes.** `POST` and `GET /v1/datasets/{datasetId}/records` create and list a dataset's
   records, `GET /v1/records/{recordId}` reads one with its items,
   `PUT /v1/records/{recordId}/items/{itemId}` writes one item and
   `GET /v1/records/{recordId}/history` reads the edits.
2. **The binding is in the database.** A record requires its dataset (`NOT NULL`, cascade), and
   its items and history rows go with the record. It names a stored template version by a foreign
   key without a cascade, since versions are never removed. Nothing else removes a record.
3. **One record per dataset and template version.** A second one under another ID is 409
   `RECORD_EXISTS`, so two sessions that open the same form edit one record. Records of several
   templates, or of several versions of one template, are allowed. Any stored version starts a
   record, not only the latest, so that a record made before a newer version was stored can still
   be sent.
4. **The record ID is the idempotency key.** The same ID with the same dataset, template ID and
   version answers 200 with the record as it is now, to any operator who may create records of the
   dataset; with another of the three it is 422 `RECORD_ID_IN_USE`, judged before item 3.
   Creation writes no item row.
5. **Access.** Reading takes the dataset's read rule (ADR-583 item 7) and no role; writing also
   takes `worker` with no scope, since a dataset carries no model or OEM to judge a scope with.
   Whoever may not read gets the 404 of a job that does not exist. The read rule and the role are
   judged before the body is read, and again in the writing transaction, so that a removal of the
   dataset is either seen (404) or waits and takes the record. Creation locks the job's row
   (`FOR SHARE`, ADR-604 item 5) and then the dataset row (`FOR KEY SHARE`); an item write locks the record row (`FOR UPDATE`) and takes no lock on the
   dataset, since a removal locks the dataset before its cascade reaches the record, and a dataset
   lock taken after the record lock could deadlock with it.
6. **One item per request.** `baseVersion` is the item's version, 0 for an item with no row.
   One request is one operation and one history row, the item is the unit of conflict, and a
   refusal names its item without a further problem shape.
7. **An equal value is unchanged, whatever `baseVersion` says.** A write of the stored value
   (numbers by value, strings exactly, `null` for no row or a cleared one) answers 200 and writes
   nothing. A lost answer can then be retried without an operation ID. Any other value against a
   version that is not the item's is 409; this refines ADR-584 item 6.
8. **Clearing and judging.** `value: null` clears an item. `required` and `criteria.pass` are not
   judged at a write: one belongs to completing a record, the other to judgement. An item whose
   definition declares `autoFill`, and a row whose origin is `autoFilled`, refuse a manual write,
   and so does an `attachment` item. A value is judged against the record's template version
   before the stored state is looked at.
9. **A reason** is required where a numeric item that holds a value gets another or is cleared;
   one sent where none is needed is kept.
10. **Audit and history.** A creation writes one `workRecordCreated` audit row in its
    transaction, with the job, agent and VIN of the dataset's job and no value. An item write
    writes a history row and no audit row. The history's key is the record, the item and the
    item version the edit made.
11. **Operators are named by ID only** in the documents of records and history.

## Consequences

- The history goes with the dataset, and nothing else then says that a record was edited.
- A procedure's record input (ADR-340 item 5) stores a record while the job runs, before the job
  has a `procedure` dataset. This binding does not cover it; it is decided with the HMI work.
- Records bound to no dataset are not stored (ADR-584 item 5).
- A display name for another operator needs a decision of its own.

# ADR-600: An Identification Plan Is a Kind of Stored Document and Reaches Its Job's Agent by the Download Route

**Date:** 2026-12-29
**Status:** Accepted
**Affects:** design 8.2.6, 8.8.2, 14.3; `crates/server` (`documents`, `downloads`, `jobs`, `problem`), `crates/agent` (`fetch`, `intake`, `connect`, `identification`), `db/migrations/0034_identification_plan_documents.sql`, `db/README.md`, `api/openapi.yaml`, `web/src/api.ts`, `crates/server/docs/ngr-server.md`, `crates/agent/docs/ngr-agent.md`; extends ADR-497 item 2, ADR-500 and ADR-570; amends ADR-501 and ADR-511 item 10

## Context

An identification job's signed instruction names its plan by SHA-256 (`plan_hash`), and the plan
names the documents of the ECU definitions by SHA-256 (ADR-395, ADR-461 item 13). The store route
took only ECU documents (ADR-500), the download route served only a job's document hashes and
artifact (ADR-497), and the agent's intake had no source of plans (ADR-511 item 10). The
maintainer decided that a plan is a kind of `ir_documents` row, stored through the document store
route and served through the download route to the agent of an identification job that names it.

## Decision

1. **The request says which kind it stores.** `PUT /api/v1/documents/{sha256}?kind=
   identificationPlan` (role `worker`, no scope) reads the body with
   `IdentificationPlan::decode`; a refusal is 400 `INVALID_IR_DOCUMENT` and its cause is logged.
   No `kind`, or `kind=ecuDocument`, is the ECU document store of ADR-500. The query holds at most
   one `kind` and nothing else, else 400.
2. **A plan is stored only after its documents.** Every document the plan names
   (`IdentificationPlan::document_hashes`; `decode` holds rule sources to the same set) must be a
   row of the kind `ecuDocument` of the same tenant, else 409 `PLAN_DOCUMENTS_MISSING` whose
   `missing` member lists the first 100 absent hashes in the plan's order and whose `missingCount`
   member gives the total, so the answer does not grow with the plan. The check comes before the object
   store is called and needs no lock: a row never changes its kind and nothing deletes one.
3. **A digest has one kind.** A store of a digest the tenant holds as the same kind is 200 with no
   further check, as before. As the other kind it is 409 `DOCUMENT_KIND_CONFLICT`: answering 200
   would report a plan stored that the download route would never serve as one.
4. **The row and the plan's documents.** Migration 0034 adds `ir_documents.kind`
   (`ecuDocument` by default), lets `variant_name` and `source_format` be NULL, ties the
   ECU columns to the kind by a CHECK, and adds `identification_plan_documents` (tenant, plan
   digest, document digest; both digests reference `ir_documents`), written in the transaction
   that inserts the plan's row. A plan's `schema_version` is the plan format's. The migration is
   safe in one transaction: the new column has a constant default, so PostgreSQL 11 and later
   changes only the catalogue; the CHECK's scan is of a table with one row per stored document.
5. **A job names no plan as a document.** Job creation (ADR-501) counts only `ecuDocument` rows
   for `irDigests`.
6. **The download route has a kind `plan`.** For a stored instruction of the kind identification
   with a plan hash, `plan` is served for that digest only, and `document` for a digest among the
   instruction's document hashes or among `identification_plan_documents` of the tenant and the
   plan hash. Every other request is the one 404 (ADR-497). Each read names the tenant.
7. **The list shows the kind.** Each entry of `GET /api/v1/documents` has `kind`, an optional
   `kind=` query filters by it, and the members that describe an ECU document are null for a
   plan. A plan sorts as the empty variant name. The job form asks for ECU documents only.
8. **The agent fetches the plan as it fetches a document.** The fetcher has a kind `plan`, cached
   under `objects/plans/`. For an identification instruction `fetch_all` fetches the plan, whose
   bytes must hash to the signed plan hash, then each document the plan lists, whose bytes must
   hash to the listed hash; those hashes count as named only within that call. The intake reads
   both through its object source (`read_plan`), with the waits and refusals of a document, and
   `load_plan` verifies them again against the instruction. `identification::PlanSource` remains
   for the offline kit, which names a plan without a job.

### Alternatives rejected

- **Telling the kind from the body.** Both formats are binary; a body that failed as one kind
  would be tried as the other, and the refusal could not say what was wrong with it.
- **Decoding the plan in the download route.** It would read the object from the store on every
  request, and the route does no object-store I/O (ADR-497).
- **Putting the plan's documents in the instruction's document hashes at job creation.** The
  signature over the plan hash already covers them (ADR-395), and the instruction is bounded at
  64 KiB.
- **A separate table or route for plans.** The maintainer decided for a kind of document.

## Consequences

- No job of the kind identification is created by the Web API, so the agent's side runs only
  on instructions made by tests.
- Nothing deletes a document or a plan. A retention or deletion rule for them has to delete the
  plan's `identification_plan_documents` rows first.
- The store's refusal log may name an identifier or a document hash of the refused plan. The
  logged cause is cut at 512 characters and marked as truncated.
- The `documentStored` audit row's detail also holds the row's kind (extends ADR-500 item 12).

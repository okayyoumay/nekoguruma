# ADR-570: Listing a Tenant's IR Documents

**Date:** 2026-12-25
**Status:** Accepted (entries gain `kind`, a `kind` filter, and plans are listed, ADR-600)
**Affects:** design 6.8, 8.2.6; `api/openapi.yaml` (`GET /v1/documents`); `crates/server` (`documents`, `lib`), `crates/server/docs/ngr-server.md`; extends ADR-500

## Context

A job names its IR documents by SHA-256 (ADR-454) and job creation refuses a digest the tenant
has not stored (ADR-501). A client that did not store a document itself has no way to learn which
digests exist, so the web UI's job form has nothing to offer. The server holds only what
`ir_documents` records: the IR has no title or description, and the row has no time or author of
the store (ADR-500 item 12 puts those in the audit log).

## Decision

The maintainer decided items 1 and 2 on 2026-12-25.

1. **Who reads it.** `GET /v1/documents`, behind the operator session, answers an operator with
   the role `worker` and no scope, for the documents of its tenant only. The list exists to pick
   documents for a job, and this is the rule for storing a document (ADR-500 item 4) and for
   creating a job. Any other operator of a session gets 403.
2. **Stored metadata only, with no migration:** the digest, variant name, part numbers, software
   versions, source format, actuator-test mark and schema version. The object's key and the bytes
   are never given. `extension_id` is left out, since it is NULL in every row the store route
   writes (ADR-500 item 6); the source digest is left out, since it does not help to tell
   documents apart to a person.
3. **403, not 404.** A 404 hides whether a named resource exists (ADR-567). This route names
   none: its existence is public in the API description, and the refusal says nothing about the
   tenant's documents.
4. **Order:** variant name, then digest, both in byte order whatever the database's collation.
   The digest is unique in a tenant, so the order is total.
5. **Keyset paging with an opaque cursor.** `limit` is 1 to 200, 50 when absent. A page that is
   not the last has `nextCursor`, the position of its last document: the unpadded base64url of
   the JSON array of its variant name and digest. The next page starts after that position, so a
   document stored meanwhile shifts nothing. The cursor is not signed: it only names a position in
   the caller's own tenant's list, which the caller could read from its start. Its values are
   held to what a row may hold, so no other value reaches the database.
6. **A strict query.** An unknown or repeated parameter, a bad `limit` and a cursor that does not
   read are 400, judged before the permission.

Alternatives rejected:

- **Offset paging.** A store between two pages would repeat a document.
- **No paging.** The number of documents of a tenant has no bound.
- **A time of the store or a title.** Each needs a new column, and the IR has no title to fill one.

## Consequences

- A document stored while a client reads the pages is missed when it sorts before the cursor;
  reading from the start shows it.
- No index covers the order, so each page sorts the tenant's rows.
- `limit` bounds the number of documents, not the size of an answer: a row may list up to 1024
  part numbers and 1024 software versions of 256 bytes each (ADR-500 item 7).

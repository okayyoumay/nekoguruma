# Data model notes

`migrations/0001_init.sql` is the initial schema.
`migrations/0002_extensions_without_vci_profile.sql` removes `vciProfile` from the extension kinds:
VCI profiles are installed on devices outside this software (design 9.3, ADR-228).
`migrations/0003_instruction_keys.sql` adds `instruction_keys`, the public half of the server's job
instruction key (design 11.1, ADR-462).
`migrations/0004_agent_mode_device.sql` renames the agent mode `machine` to `device` in
`agents.mode` (design 6.7, ADR-463); the column `machine_hint` keeps its name.
`migrations/0005_agent_registration.sql` adds `agent_registration_codes`, the nullable
`agents.owner_id` and the unique index `agents_public_key_unrevoked` (design 6.4, 6.7, ADR-463,
ADR-465).
`migrations/0006_local_users.sql` adds `operator_credentials`, the Argon2id password hashes of the
local users (design 13.3, ADR-469).
`migrations/0007_job_delivery.sql` adds the three delivery columns of `jobs` (design 5.3, 14.1,
ADR-476).
`migrations/0008_job_creation.sql` adds `jobs.request_hash`, replaces `jobs.ir_digest` with
`ir_digests`, lets `jobs.kind` be `identify` and comments `jobs.id` (design 4.4, 5.1, ADR-477).
`migrations/0009_agent_events.sql` adds `agent_events`, the agent's stored outbox events (design
5.3, 5.4, ADR-478 item 6, ADR-479).
`migrations/0010_job_procedure_code.sql` adds `jobs.procedure_code`, the procedure's own code of a
failed job (design 5.6, ADR-475, ADR-481).
`migrations/0011_default_partitions.sql` gives `change_feed` and `audit_log` a default partition, so
their first insert no longer fails for want of a partition.
`migrations/0012_confirmation_defaults.sql` adds `confirmation_defaults` and seeds it (design 6.3, ADR-488).
`migrations/0021_actuator_test.sql` adds the job kind `actuatorTest`, the role `actuatorTester`,
the kind's row of `confirmation_defaults` and `ir_documents.actuator_test` (design 5.1, 6.3, 6.8,
ADR-558).
`migrations/0022_job_cancel.sql` adds `jobs.cancel_requested_at` and `jobs.cancel_requested_by`
(set together by an operator's first accepted cancel, cleared only when a report reopens a
`needsOnSiteRecovery` job, ADR-569) and the partial index
`jobs_cancel_open`. `jobs.state` keeps the agent's report; an unfinished job with a request is
shown as `cancelRequested` (design 5.3, 5.6, ADR-568).
`migrations/0023_job_delivery_marked.sql` adds `jobs.delivery_marked_at`, the time of the latest
delivery mark, which no release clears, and backfills it from `delivery_sent_at` (ADR-569).
`migrations/0024_agent_approval_port.sql` adds `agents.approval_port`, the port of the agent's
loopback listener as its registration sent it (1 to 65535, ADR-578). It is null for an agent that
sent none, and the on-site approval token then carries the default, 8099.
`migrations/0026_record_templates.sql` adds `record_templates` and makes
`work_records.template_version` an integer (design 4.3.1, ADR-584).
`migrations/0027_work_records.sql` binds work records to their dataset and template version and
removes them with the dataset (ADR-585).
`migrations/0035_work_record_verdicts.sql` adds the verdict of a work record item and of its
history entry (ADR-602).
`migrations/0028_annotations.sql` removes annotations with their dataset (ADR-586).
`migrations/0029_retention_settings.sql` adds `retention_settings` and `jobs.retain_until` (design
4.3, ADR-587).
`migrations/0030_dataset_retention.sql` removes chunks with their dataset and adds
`jobs.dataset_removed_at` (design 4.3, ADR-588).
`migrations/0031_job_detail_retention.sql` adds `jobs.details_removed_at` and the index the
job-detail retention pass selects by, `jobs_details_due` on `(tenant_id, finished_at, id)` over
the unmarked ended jobs; it is not on `retain_until`, which a change of the setting rewrites
(design 4.3, ADR-589).
`migrations/0032_job_object_retention.sql` adds the `job_objects` state `removing`, rebuilds
`job_objects_live` without it, adds `job_objects_removing` for the sweep, and clears
`details_removed_at` on marked jobs that still have an upload row, a log request or a `procedure`
dataset (design 4.3, ADR-590). Stop every instance of an earlier build before the first instance
of this one starts. Afterwards this count is 0:

```sql
SELECT count(*) FROM jobs j WHERE details_removed_at IS NOT NULL AND (
  EXISTS (SELECT 1 FROM job_objects o
          WHERE o.tenant_id = j.tenant_id AND o.job_id = j.id AND o.state <> 'removing')
  OR EXISTS (SELECT 1 FROM comm_log_requests r WHERE r.tenant_id = j.tenant_id AND r.job_id = j.id)
  OR j.dataset_id IS NOT NULL);
```

`migrations/0033_change_feed.sql` adds `change_feed_head`, drops the sequence of
`change_feed.seq` and adds the indexes `change_feed_by_tenant` and `change_feed_by_dataset`
(design 4.4, ADR-597). It does not seed `change_feed_head`: no code wrote `change_feed` before
it.

`migrations/0036_confirmation_grace.sql` adds `confirmation_defaults.grace_seconds`, the grace
period of a `gracePeriod` level, and `jobs.deliver_after`, the time before which the queue does not
deliver a job (design 6.3, ADR-603). The job column is nullable with no default, so no row is
rewritten.

`migrations/0037_vin_deletion.sql` adds `vin_deletion_requests` and `vin_deletion_jobs`, adds
`jobs.vin_redacted_at` and makes `jobs.signed_job` nullable, with a `NOT VALID` CHECK that it is
null only beside `vin_redacted_at`, so that no stored row is scanned (design 4.3, ADR-604).

## How migrations are applied

The server embeds the files of `migrations/` when it is built (`sqlx::migrate!`; `build.rs` makes
cargo rebuild the crate when the directory changes) and applies the ones the database lacks when
it starts, before it listens (ADR-458). Nothing else applies them. sqlx records each applied
migration in the table `_sqlx_migrations` (version, description, checksum of the file's bytes,
success flag) and runs each file in one transaction.

- Names are `NNNN_snake_case.sql`: the digits before the first underscore are the version, and
  versions apply in numeric order.
- A merged file is immutable, byte for byte. The recorded checksum is compared at every start,
  and a server whose embedded file differs refuses to start; a fix is a new file.
- Line endings are LF: `.gitattributes` pins `migrations/*.sql`, since a checkout that converts
  them would change the checksum. A test fails when an embedded migration contains a carriage
  return.
- A database that holds a migration the server does not carry (a newer server migrated it)
  refuses the start of the older one, so a downgrade needs the database restored.
- Two servers starting together are safe: sqlx's advisory lock lets one apply the migrations and
  the other find nothing to do. The lock is held per session and counts how often it
  was taken, so after a failed run the server closes that connection and exits instead of
  retrying. PostgreSQL's own `lock_timeout` and `statement_timeout` bound a run to 60 seconds.

## Design decisions

**Put tenant ID in every table**
P6 (tenant and contract management) is undecided, but retrofitting tenant ID is a large migration.
It leads the composite primary keys, which also prepares for future sharding (the XL stage in 15.1).

**One instruction key per deployment (the exception to the tenant rule)**
`instruction_keys` has no tenant ID: the server's instruction key belongs to the deployment, not
to a tenant (ADR-461 Decision item 7), so it is an exception to the rule above (`tenants` itself has none either). `key_id` (the SHA-256
of the SPKI, 64 lowercase hex digits, the value of `jobs.signing_key_id`) is the primary key, and a
partial unique index allows one row with `retired_at` null, so the database decides which key is
active when two servers start together. Retired rows stay as history. The private key is not in
the database: it is an owner-only file (ADR-462).

**Registration codes are keyed by hash (another exception to the tenant rule)**
`agent_registration_codes` has the SHA-256 of the code as its primary key and no index besides:
a redemption knows only the code, so the tenant cannot lead the key. Only the hash is stored,
never the code; `tenant_id` and `owner_id` say whom the code registers for, `agent_key_id` is the
fingerprint of the agent key it is bound to, and `instruction_key_id` the server key it was issued
under. Rows stay after use, expiry or revocation as the record of the registration. The lifetime
bound (1 to 60 minutes) is not a CHECK: the issuing command owns it.

**One unrevoked agent row per key, in the whole database**
`agents_public_key_unrevoked` is a partial unique index on `agents (public_key) WHERE revoked_at IS
NULL`, so it spans tenants: registering a key in one tenant revokes its row in another (only the
key's holder can cause that). `agents.public_key` is the canonical DER SPKI of the agent key.
Migration 0005 meets databases that already hold duplicate unrevoked rows of one key: it keeps the
newest by `(registered_at, id)`, sets `revoked_at` on the others and reports the count as a
warning before it creates the index. `agents.owner_id` (the operator the agent is registered to) is
null only on rows that predate registration.

**Passwords are in their own table, without a tenant ID (another exception to the tenant rule)**
`operator_credentials` is keyed by `operator_id` alone and holds the Argon2id PHC string of a
local user's password (ADR-469). Like the registration codes it is an exception to the tenant
rule: the operator row it references already carries the tenant, and every read goes through the
operator. A login session remembers the SHA-256 of the stored string, so a new password ends the
sessions of the old one; `updated_at` is for the administrator and is compared with nothing.

**A job's ID is the server's, and its idempotency key is the client's**
The job's ID (`jobs.id`, UUIDv7) is made by the server when it creates the job; the first schema's
comment called it client-generated, and the column's comment now says the server makes it (design
4.4). The client's token for a job is `idempotency_key`, unique per tenant and kept for the row's
life. `request_hash` is the SHA-256 of the normalized request that created the job (32 bytes, a
CHECK; null for a row inserted by other means and for one whose VIN was deleted (ADR-604), which no
request replays): a request that finds its
key taken replays the stored job only for the same operator with an equal hash (ADR-477), and only
while the job's agent lists that operator (ADR-567).
`ir_digests` holds the job's IR documents as lowercase hex SHA-256, ascending and without
duplicates, the list the signed instruction's document hashes were made from; it replaces the
single `ir_digest`, which nothing wrote or read. `jobs_kind_check` also allows `identify`, a kind
the protocol has (design 16.3).

**Uploaded objects: `job_objects` (migration 0013, ADR-493 item 7)**
One row per upload of a job's `result` or `commLog` object, kept after it finishes. It names the
object (`storage_key`, unique, the key the store issued) and the multipart upload (`upload_id`,
the store's, a bearer: never answered or logged), the declared length (0 to 4 GiB; a `result`
at most 64 MiB, ADR-571) and SHA-256, the part size the upload was begun with, and a state: `open`, `completing`, `finished`, `failed` or `removing`.
The begin route writes `open` for a new row, and `failed` for an `open` row of the same agent that it replaces when the declaration changes (a conditional `UPDATE` by the row's ID, ADR-526); the others are the completion task's, each a conditional
`UPDATE` on the state it expects: `open` to `completing` before the store's completion is called,
then from `completing` to `finished` (with `finished_at`) after the read-back verified the object,
back to `open` after a part problem, or to `failed` after a mismatch or when the upload and the
object are both gone (ADR-493 items 6 and 19). A store call that fails with an error that is not a part problem or a mismatch leaves
`completing`, which a repeated request or the server's periodic pass over `completing` rows verifies again. `finished_at` is set exactly when
the state is `finished` (a CHECK). `removing` is the retention pass's (ADR-590): the row's object is to be deleted from the store, and
then the row; no reader, route or count sees such a row. A partial unique index on `(tenant_id, job_id, generation,
kind) WHERE state NOT IN ('failed','removing')` holds the idempotency of begin: two racing begins insert one row
(`ON CONFLICT ... DO NOTHING` names that index), and a `failed` row leaves the slot free for a new
begin. The foreign keys (tenant, agent, and the job through `(tenant_id, job_id)`) have no cascade:
a job, an agent or a tenant that has objects cannot be deleted under them.
A plain index on the same four columns (`job_objects_slot`, migration 0019, ADR-531) serves begin's
count of a slot's rows in every state but `removing` (ADR-590): a begin that would start a ninth upload for the job,
generation and kind (the first and every replacement, whatever became of them) is refused with
409 and writes nothing.

**The dataset of a job's result (migration 0025, ADR-583)**
`datasets.kind` also allows `procedure`, the final state of a completed procedure run, with a
partial unique index on `(tenant_id, job_id)` for that kind only (the same job can have
datasets of other kinds). Such a dataset has one chunk, `seq` 0, of the format `vmstate/1`, whose
`storage_key`, `digest` and `size_bytes` are those of the job's `result` row in `job_objects`: two
rows name one object. Whatever removes the `result` object removes the dataset too, clears
`jobs.dataset_id` and sets `jobs.dataset_removed_at`; the retention pass removes a dataset on its
own date and leaves the object (below).
`job_objects.verdict` (`ok`, `malformed` or `unknownSchemaVersion`) is written with `finished` on a
`result` the server judged; it is empty on every other row (a CHECK). A job never has both
`dataset_id` and `dataset_error` (a CHECK). `jobs.dataset_id` is set, or
`jobs.dataset_error` to `malformed` or `unknownSchemaVersion`, by whichever of the job's
`completed` end and the result's `finished` write commits second, each under the job's row lock.
Both stay empty for every other job.

**Retention settings and dates (migration 0029, ADR-587)**
`retention_settings` holds a tenant's period for a record kind, in months (1 to 1200); the only
kind is `jobResult`, and a tenant without a row keeps its records without a date.
`jobs.retain_until` is the UTC date of `finished_at` plus those months (a month end is clamped),
null for an open job; every transaction that writes `finished_at` writes it, and a `procedure`
dataset copies it to `datasets.retain_until`. A change of the setting recomputes both in its own
transaction, and rows that ended before the migration get a date only then. A transaction that
writes `finished_at` takes the shared advisory lock `retentionSetting/<tenant>` in a statement of
its own before it locks a job's row or reads the setting, and a change takes the exclusive one
(ADR-587 items 4 and 5).

**Removal of expired datasets (migration 0030, ADR-588)**
`dataset_chunks` references its dataset with `ON DELETE CASCADE`, as `work_records` and
`annotations` do, so deleting a `datasets` row leaves nothing under it (its change-feed rows are
deleted by the server, below). The server removes the
datasets whose `retain_until` is before the UTC date, hourly and at most 1000 per transaction, and
in that transaction clears `jobs.dataset_id` and sets `jobs.dataset_removed_at`, which a CHECK
keeps from a row with `dataset_id` or `dataset_error`; the ingest makes no dataset for such a job.
The job's row, `job_objects`, `comm_log_requests`, `agent_events` and every `audit_log` row stay,
those of jobs that wrote to the vehicle included.

**Removal of a job's failure detail and events (migration 0031, ADR-589)**
A second hourly pass takes at most 1000 jobs per transaction whose `retain_until` is before the
UTC date and whose `details_removed_at` is NULL. It deletes their `agent_events` rows by
`(tenant_id, job_id)`, sets `failure_detail` to NULL and sets `details_removed_at`, which a CHECK
allows only on a row with `finished_at` set and `failure_detail` NULL. The three statements of the
event store that open or end an ended job again (the move, the reopen and the end) set it back to
NULL; nothing else clears it, and the recomputation of dates leaves it. Every other event (no
`job_id`, a `job_id` with no row of the tenant, or a marked job) goes once the UTC date of its
`received_at` plus the tenant's `jobResult` months has passed, in transactions of at most 1000
rows of its own. No deletion changes `agent_event_cursor`. The job's row and its other columns
and every `audit_log` row stay.

**Removal of a job's objects, log requests and dataset (migration 0032, ADR-590)**
The same job batch moves the jobs' `job_objects` rows to `removing` (`finished` and `failed` rows,
with `finished_at` and `verdict` cleared, and `open` rows begun more than 24 hours ago), deletes
their `comm_log_requests` rows and removes their `procedure` datasets as the dataset pass does. A
job with a younger `open` row or a `completing` row is left unmarked for a later pass. After the
commit the pass deletes each `removing` row's object from the store and then the row. The mark
`details_removed_at` therefore means that everything the pass removes of the job is gone or
`removing`. A begin, and both log-request writes, lock the job's row `FOR SHARE` and refuse a
marked job.

**Requests for a communication log: `comm_log_requests` (migration 0016, ADR-508)**
One row per job and ownership generation: an operator's request for the job's communication log,
with the agent the job belongs to, the operator who asked (`requested_by`) and a state:
`requested`, then `accepted` (the agent has queued the log), `refused` (the agent cannot send one:
`refusal` is `unknownJob`, `noLog`, `busy` or `tooLarge`, set exactly when the state is `refused`,
a CHECK) or `expired` (nobody answered in time, which stops the server's delivery of the request
and nothing else). `sent_at` and `answered_at` hold the last send of the command and the answer's
application: the server's communication-log task stamps `sent_at` when the connection's queue
took the command (only while the state is `requested`), sets `expired` on a `requested` row more
than 24 hours old, and applies an agent's answer (`accepted`, or `refused` with `refusal`, and
`answered_at`) only to that agent's row while its state is `requested` and `sent_at` is set (a
row written or renewed and not yet sent has no command to answer). "Stored" is not a state: a stored log is the job's `job_objects` row of kind
`commLog`, which begin writes only for a job and generation with a row for the calling agent in a state
other than `refused`. The primary key is `(tenant_id, job_id, generation)`; the
foreign keys (the job through `(tenant_id, job_id)`, the agent, the operator) have no cascade; a
partial index on `(tenant_id, agent_id) WHERE state = 'requested'` serves the delivery's scan.
The agent is the job's own (a composite foreign key to `jobs (tenant_id, id, agent_id)`, for which
the migration adds a unique constraint on `jobs`); `answered_at` is set exactly when the state is
`accepted` or `refused` (a CHECK). A new request for a job and generation whose row is `refused`
or `expired` updates the row in place: the state returns to `requested`, `refusal`, `sent_at` and
`answered_at` are cleared and `requested_by` and `requested_at` are the new request's; a
`requested` or `accepted` row is left as it is, as is the row of a job whose `commLog` object is
`finished`. The Web API (`POST /api/v1/comm-log-uploads`, ADR-508) writes the rows, in one
transaction for all the named jobs and in job-ID order, with one `commLogUploadRequested` audit
row per job inserted or renewed. A job's log has no period of
its own: it is the job's `commLog` object beside its `result`, and goes with the job's objects.

**Content-addressed objects: `ir_documents` and `artifacts` (migration 0014, ADR-497)**
The download route finds a job's IR document or artifact here, by tenant and digest, and signs a
GET URL for the row's `storage_key`. Migration 0014 makes each `digest` 64 lowercase hex digits,
bare (the form of the signed instruction and of `jobs.artifact_digest`; the `sha256:` prefix the
0001 comment showed was never written, and the column comments are set again), and each
`storage_key` 36 characters and unique within its table (a key unique across `ir_documents`, `artifacts` and `job_objects` is the writer's to keep). A row exists only for an
object the store read back and found to match its digest. The document store route writes
`ir_documents` (migration 0015, ADR-500); nothing writes `artifacts` yet (tests seed it), and the
download route only reads both.

**Identification plans: `ir_documents.kind` and `identification_plan_documents` (migration 0034, ADR-600)**
`ir_documents` holds ECU documents and identification plans, told apart by `kind`
(`ecuDocument`, the default, or `identificationPlan`). A CHECK holds a plan's `variant_name`,
`source_format`, `source_digest` and `extension_id` NULL, its lists empty and `actuator_test`
false, and requires an ECU document's variant name and source format; a plan's `schema_version`
is the plan format's. `identification_plan_documents` (tenant, plan digest, document digest) has
one row per document a stored plan names, written with the plan's row. The download route reads it
to serve those documents to the plan's job. Job creation counts only `ecuDocument` rows. A rule
that deletes documents must delete these rows first.

**Artifacts: `artifacts.software_version` (migration 0020, ADR-534)**
The software version an artifact's image installs, as the raw bytes the ECU answers for its
software-version field (1 to 1024 bytes; ADR-268 compares them bytewise). Job creation copies it
into the signed instruction of a job that names the artifact, and refuses that job (422,
`ARTIFACT_VERSION_NOT_RECORDED`) while the column is NULL. The ingestion of design 11.2, which is
not built yet, fills it from the vendor manifest or the administrator's declaration.

**Offline-kit marks: `ir_documents.offline_kit` (migration 0038, ADR-612)**
`offline_kit` is true for a document the tenant's offline kits carry (design 5.7.2), false by
default, set and cleared by an administrator's requests. The partial unique index
`ir_documents_one_offline_kit_plan` on (`tenant_id`), over marked identification plans, keeps a
tenant to one marked plan; changes of one tenant's marks take the advisory lock
`offlineKitMark/<tenant>` for their transaction. The mark is a column and not a table of its own,
since it says one thing of one row, the index holds the one-plan rule without a second copy of the
kind, and who set it and when is in `audit_log`.

**Issued offline kits: `offline_kits` (migration 0039, ADR-612, ADR-615)**
One row per kit the server issued, keyed by the kit ID: the tenant, the agent and the operator it
was issued to, the times of issue and expiry, the run limit, the identification plan's digest
(NULL for a kit with none) and the digests of the documents the kit lists. The download route
reads it to tell what a kit names; the documents of the plan come from
`identification_plan_documents`. The digests are an array, since a kit is written once and read as
a whole. The array takes no NULL and only digests of 64 lowercase hex digits, with no foreign key
for its elements. The plan's foreign key is to (`tenant_id`, `digest`, `kind`) of `ir_documents`,
for which the migration adds the unique constraint `ir_documents_digest_kind`, and `plan_kind` is
fixed to `identificationPlan`, so a kit cannot name another kind of document as its plan.

**IR documents: `ir_documents.extension_id` is nullable (migration 0015, ADR-500)**
The document store route writes a row from the bytes of a document alone, and a document carries
no ID of an extension package, so `extension_id` may be NULL; a placeholder would look like a real
package's ID. A row stored by the route has it NULL and the other metadata columns filled from the
document (schema version, variant name, part numbers, software versions, source format, source
digest). The route inserts with `ON CONFLICT (tenant_id, digest) DO NOTHING`, so a second store of
a tenant's digest writes nothing, and only when the key is in neither `artifacts` nor
`job_objects`: the unique constraint of migration 0014 covers a key within one table, and this
guard is the one-directional check across the three (the upload route's insert does not look at
`ir_documents`). An insert writes a `documentStored` row of `audit_log` in the same transaction;
`ir_documents` records no importer.

**IR documents: `ir_documents.actuator_test` (migration 0021, ADR-558)**
Whether the document's procedure program declares itself an actuator test, read when the document
is stored. It is false for a document with no program that reads, and for the rows stored before
the column. Job creation refuses (422, `ACTUATOR_TEST_MISMATCH`) an `actuatorTest` job that names
a document without the mark, and a job of another kind that names one with it.

**Do not store raw data bodies in the DB**
`dataset_chunks` holds only object storage keys and hashes.
A `storage_key` column holds the key the object store issued (`begin()`), a lowercase version 4
UUID, the object's name in the store's bucket and not a path. A row that keeps an upload open also
keeps the upload ID `begin()` returned (a bearer of access to the upload: never logged).
`chunk_format` carries a format version. The first version, `records/1`, stores the
responses received from the vehicle with their timestamps (ADR-236); a columnar format for
longer recordings can be added later as a new version without migrating existing chunks.
`vmstate/1` is the final state of a run as JSON (ADR-583).

**Store signed instructions in jobs**
Do not re-sign on every delivery. Resends carry the same bytes, which keeps
agent-side duplicate detection (5.3) simple.

**Build queues from partial indexes**
`jobs_pending` and `jobs_open` are partial indexes. They find delivery targets and
reconciliation targets on reconnection without scanning all jobs (15.1).

**Delivery is recorded in four columns of jobs, and `state` stays the 5.6 state**
`delivery_attempts`, `delivery_sent_at` and `delivered_at` (migration 0007, ADR-476) say how often
the stored instruction was put on a connection, when the latest mark was made and when the agent
acknowledged one. `delivery_marked_at` (migration 0023, ADR-569) holds the time of the latest mark as
`delivery_sent_at` does, and no release clears it: a `reconcile` ends a cancelled job, or one of a retired key (ADR-591), that was never
acknowledged only where it is before the connection began. The retired-key sweep ends only a job
with `delivery_attempts = 0`. Rows released before the migration keep
NULL and are never ended that way. A job is `received` until the agent reports a state, whatever its delivery.
The server's queue takes a job with `FOR UPDATE SKIP LOCKED`, joined to its agent (not revoked),
takes a place for its frame on the connection, marks it, and queues the frame only after that
transaction committed (ADR-569); an instance takes only the jobs of agents
connected to it, the oldest jobs of each agent ranked within the agent and 64 in all by rank (every agent's first job before any agent's second), and two instances never hold one row at once. A commit that fails queues nothing; one that went
through though it was reported as failed leaves a mark with no frame, and the job is sent after the
lease. `delivery_sent_at`
is the time of the mark statement; the answer's writes and a release match the row against the delivery's own mark and attempt number. A mark that is not acknowledged is released when its connection is no longer
current, and a mark older than the lease (90 seconds) makes the job takeable again: delivery is
at least once, and a resend carries the same stored bytes under a new command ID.

**A job is delivered only on a connection whose capabilities report allows it**
The take reads only the jobs of the connected agents whose current connection has sent a
`capabilities` report, and of those only the jobs whose `vci_id` the report lists as loadable and
each of whose `ir_digests` has an `ir_documents` row with a `schema_version` the report lists
(ADR-521 item 6). The other jobs are not touched: they stay `received` with no attempt counted,
take no place in the pass's limits, and expire at their start deadline as before. The queue keeps
each connection's report in memory and writes the latest one to `agents.capabilities` with
`capabilities_at` (migration 0018) and `agent_version`, for operators; the stored row is never
used to deliver.

**Events are stored as the agent's exact frame text, beside a cursor**
`agent_events` (migration 0009, ADR-479) holds one row per guaranteed event, keyed by tenant,
agent and the outbox number `seq`, and `agent_event_cursor.last_seq` is the highest number stored.
Both change in one transaction that first locks the cursor row (`FOR UPDATE`), so two server
instances serve one agent in turn. `body` is the frame's text, not `jsonb`, because a repeat is
compared with it byte for byte and `jsonb` refuses the `\u0000` escape; `kind`, `job_id` (only
when the text is a canonical UUID; no foreign key) and `occurred_at_agent` (only when a strict
check passes) are read out of it. `received_at` is the database's clock. The detail an event
carries is vehicle data (design 4.3): the table is shaped for the retention pass and the VIN
deletion, with an index on `(tenant_id, job_id)` for a job's rows and one on
`(tenant_id, received_at)` for age. Removing rows never lowers the
cursor, and a repeat of a removed row is acknowledged with the cursor, not stored again.

**A job's reported state is written to its row by the transaction that stores the event**
The server applies a stored `jobState` event to the sender's own job (ADR-481): `state`,
`last_reported_at`, `delivered_at` (set once), and for an end `finished_at`, `failure_code`,
`procedure_code` (migration 0010; only for a failed job with `failure_code = 'procedure'`, 1 to 128 bytes) and
`failure_detail` (at most 1024 bytes; U+0000 replaced by U+FFFD, empty as null). These columns carry
no CHECK: the server keeps only what its rule allows, and a bound in the column would turn a bad
report into a failure of the agent's whole transaction. `failure_detail` is vehicle data (design
4.3): the retention pass nulls it and deletes the job's stored events (below, ADR-589), and the
VIN deletion of design 4.3 covers both (below, ADR-604). A job the agent reports as needsOnSiteRecovery has
`finished_at` set; a later report that reopens it clears `finished_at` and the failure columns.
An `expired` end the expiry task wrote has `expired_at_deadline` true (migration 0017, ADR-520):
a later report past `received` replaces that end, or reopens the job and takes its vehicle lock
again, and every other end clears the flag.
An end the server writes for a delivered job that the agent's `reconcile` no longer names (ADR-520
item 4) has `failure_code = 'notHeldByAgent'`, on a `failed` and on a `needsOnSiteRecovery` end
alike: that code marks the end as the server's, so no later report reopens it.
`progress_permille` is not written from events.

**`vehicle_locks`: one holder per tenant and VIN, expiry from the job kind**
`vehicle_locks` (design 8.8) holds at most one row per `(tenant_id, vin)`, the server's lock on a
vehicle. `POST /api/v1/jobs` takes it for a job that names a VIN, in the transaction that inserts
the job (ADR-480). The server sets `expires_at` to the job's start deadline plus an allowance for
the kind (the column has no default; no migration is needed):

| Kind | Allowance after the start deadline |
|---|---|
| `acquire` | 600 seconds |
| `writeSettings` | 1800 seconds |
| `actuatorTest` | 1800 seconds |

The job row keeps the same time as `run_until` (migration 0017), for a job without a VIN too: the
expiry task ends a `received` job whose delivery was acknowledged only once `run_until` has
passed, and a job that a report reopens after the expiry task ended it takes its lock again with
`run_until` as `expires_at` (ADR-520 items 5 and 6). A row whose `expires_at` has passed is
replaced by the next take for the VIN; no sweeper deletes expired rows, and a VIN deletion
deletes the VIN's row unless a job it does not target, which has not ended, holds it (ADR-604). The job's end deletes its own row, whether the server writes it (the delivery queue's ends, ADR-480, and the
expiry of a job past its start deadline, ADR-487, the cancel of a job it never sent, ADR-568, and the
end of a job a `reconcile` no longer names, ADR-520, ADR-569 and ADR-591) or the agent reports it (ADR-481); a reopened needsOnSiteRecovery job holds no row, and a reopened deadline end holds one only when no other job's unexpired row holds the VIN. A new job
kind that the route creates needs a `confirmation_defaults` row from a migration and its
`Kind::lock_secs` arm.
The columns hold no foreign keys and a stale row keeps its VIN until a take replaces it or a VIN
deletion removes it.

**VIN deletion requests (design 4.3, ADR-604)**
`vin_deletion_requests` holds a tenant's requests: who asked, a state (`pending`, `waiting`,
`completed`), the times and the counts of what was removed or redacted. `vin` is held while the
request is in progress and is null once it is `completed` (a CHECK); `vin_deletion_requests_open`
is a partial unique index on `(tenant_id, vin)`, so one request per tenant and VIN is in progress.
`vin_deletion_jobs` holds the jobs a request targets, those that named the VIN when it was made,
with `done_at` once redacted. A redacted job has `vin_redacted_at` and a null `vin`,
`request_hash`, `signed_job` and `failure_detail`; its `details_removed_at` is set as by
retention. They stay so: no later report is applied to a redacted job (ADR-604).

**`audit_log`: one row per recorded action, written by the transaction that does it**
The server writes a row inside the transaction of the action, so a rolled-back action leaves none
(ADR-484). Read the rows of a job or a tenant in the order `(recorded_at, id)`: `id` is a
`bigserial` and breaks ties between rows of one instant. `(recorded_at, id)` is not the commit
order: `recorded_at` is the transaction's start time, earlier than its commit by any lock waits, so a
reader that pages by keyset must allow for rows that commit late. Columns as the server fills them:
`tenant_id`, `operator_id`, `agent_id` and `job_id` name the job's own values (NULL where a row has no job or agent, as `documentStored`'s), except that `operator_id` of an `onSiteApproved` or `onSiteRefused` row is the one the agent reported, not the job's creator, and that of a `jobEnded` row is NULL; `vin` is the job's
VIN in clear, NULL when the job has none or once it is deleted, and is the one column a VIN deletion redacts (design
4.3); `action` is free text with no CHECK, so a new action needs no migration; `confirmation_level`
is the job's level; `on_site_approved` and `agent_reported_at` are NULL for `jobCreated`; `offline_executed` is false; `recorded_at` is the database's
`now()` (the job's `created_at` for `jobCreated`, since one transaction has one `now()`); `detail`
is JSON that never holds a VIN or a value derived from it. Nothing enforces that rows are never
deleted, and the one update of a row is a VIN deletion's nulling of `vin` (ADR-604). The actions
written today:

- `retentionJobDetailsRemoved` (the removal of a job's failure detail, events, objects, log
  requests and dataset, ADR-589 and ADR-590; one
  row per tenant and committed transaction that removed something): `operator_id`, `agent_id`,
  `job_id`, `vin` and `confirmation_level` are NULL, and `detail` has `events` (of the jobs
  taken), `eventsWithoutJob` (dated by receipt), `failureDetails` (nulled), `oldestRetainUntil`
  and `newestRetainUntil` (of the jobs taken, or the dates computed from the receipts), and no ID.
  A transaction takes jobs or receipt-dated events, never both, so one of the event counts is 0.
  A job batch also has `objects` (rows moved to `removing`), `commLogRequests`, `datasets`,
  `workRecords` and `annotations`; they are 0 in a receipt-dated batch.
- `vinDeletionRequested` (`POST /api/v1/vin-deletions`, ADR-604; one row per request made, none
  for one already in progress) and `vinDeletionCompleted` (in the transaction that completes it):
  `operator_id` is the administrator who asked, `agent_id`, `job_id`, `vin` and
  `confirmation_level` are NULL, and `detail` has `requestId` and, for the first, `jobs` (how
  many are targeted), for the second `requestedAt`, `jobsRedacted`, `eventsDeleted`,
  `failureDetailsRemoved`, `objectsRemoved`, `commLogRequestsRemoved`, `datasetsRemoved`,
  `workRecordsRemoved`, `annotationsRemoved`, `auditRowsRedacted` and `locksRemoved`.
- `jobReportAfterVinDeletion` (a stored `jobState` report other than `received` on a job whose VIN
  was deleted, which changes nothing of the job, ADR-604; one row per such report, in the
  transaction that stores it): `operator_id`, `vin` and `confirmation_level` are NULL, `agent_id`
  and `job_id` are the job's, and `detail` has `state` (the reported state) only.
- `retentionRecordsRemoved` (the removal of expired datasets, ADR-588; one row per tenant and
  committed transaction that removed something): `operator_id`, `agent_id`, `job_id`, `vin` and
  `confirmation_level` are NULL, and `detail` has `datasets`, `workRecords`, `annotations`,
  `oldestRetainUntil` and `newestRetainUntil`, and no ID. `recorded_at` is the
  `jobs.dataset_removed_at` of the jobs that transaction marked.
- `offlineKitDocumentMarked` and `offlineKitDocumentUnmarked` (`PUT` or `DELETE
  /api/v1/offline-kit/documents/{sha256}`, ADR-612; one row per request that changes a mark, in
  the mark's transaction, none for a repeat or a refusal): `tenant_id` and `operator_id` name the
  caller; `detail` has `digest`, `kind` and, for a plan that replaced another, `replaced`, the
  earlier plan's digest. The other columns are NULL.
- `retentionSettingChanged` (`PUT` or `DELETE /api/v1/retention-settings/{kind}`, ADR-587; one
  row per actual change, none for a request that leaves the setting as it is): `operator_id` is
  the administrator, `agent_id`, `job_id`, `vin` and `confirmation_level` are NULL, and `detail`
  has `kind`, `previousMonths` and `months` (null where there is no setting), `jobs` and
  `datasets` (how many rows got another `retain_until`).
- `jobEnded` (design 8.2.3; one row each time a job takes an end, in the statement that ends it:
  the report of the job's agent, the start deadline or run limit, an operator's cancel of a job
  never sent, the agent's `reconcile`, the agent's refusal of the command, a retired signing key or
  an instruction too large to send): `operator_id` is NULL, since no operator ended the job (a
  cancel has its `jobCancelRequested` row besides); `agent_id`, `job_id`, `vin` and
  `confirmation_level` are the job's, and `detail` has `state` (the end state), `failureCode` when
  the job has one and `endedByServer` (false for an end applied from the agent's report): no VIN
  and no failure detail. A report that leaves the job's end state as it is writes none, except the
  agent's `expired` after the server's own expiry, which writes a second row since the end is now
  the agent's. A job whose
  end a later report replaces or reopens (ADR-481, ADR-520 item 6) gets a row for each end, so the
  row with the highest `id` is the latest end (`recorded_at` is the
  transaction's start). `agent_reported_at` is the device's time of the report the end was
  applied from, NULL when the report has no strict date-time and for every end the server made.
  `on_site_approved` is NULL.
- `jobCancelRequested` (`POST /api/v1/jobs/{jobId}/cancel`, ADR-568; one row for the first
  accepted request of a job, in the transaction that records or applies it, none for a repeat or a
  refusal): `operator_id` is the one who cancelled; `agent_id`, `job_id`, `vin` and
  `confirmation_level` are the job's, and `detail` has `endedByServer` (whether the request's own
  transaction ended the job, as it does for one the server never sent; a job that a later
  `reconcile` ends `cancelled` keeps `false`). `on_site_approved` and `agent_reported_at`
  are NULL. A job reopened after a recovery request can be cancelled again and gets another row.
- `jobCreated` (`POST /api/v1/jobs`, one row per created job, none for a replay or a refusal):
  `detail` has `kind`, `irDigests` (the sorted unique hex digests), `artifactDigest` when the job
  has one and `signingKeyId`. It holds no request hash, idempotency key or VCI ID.
- `commLogUploadRequested` (`POST /api/v1/comm-log-uploads`, ADR-508; one row per job whose
  request was inserted or renewed, in the request's transaction, none for a job left as it is
  or a refusal): `operator_id` is the caller, `agent_id`, `job_id`, `vin` and
  `confirmation_level` are the job's, and `detail` has `generation` only: no VIN and no scope
  digest, which is derived from the VINs. `on_site_approved` and `agent_reported_at` are NULL.
- `jobReopenedWithoutLock` (a stored `jobState` report that reopened a job the expiry task had
  ended at a deadline, while another job held the VIN's unexpired lock; ADR-520 item 6; in the
  transaction that stores the report): `operator_id` is NULL, since no operator acted; `agent_id`,
  `job_id`, `vin` and `confirmation_level` are the job's, and `detail` has `state` (the reported
  state) and `lockHeldBy` (the holding job's ID). `on_site_approved` and `agent_reported_at` are
  NULL.
- `onSiteApproved` and `onSiteRefused` (a stored `onSiteDecision` event about the sending
  agent's own job, ADR-562; in the transaction that stores the event, none for a repeat):
  `operator_id` is the one the agent reported; `agent_id`, `job_id`, `vin` and
  `confirmation_level` are the job's; `on_site_approved` is true or false; `agent_reported_at` is
  the device's time of the decision, NULL when the report's is not a strict date-time; `detail`
  is empty. An approval also sets `jobs.on_site_approved_at` to the database's `now()`, which a
  later approval keeps. Issuing an approval token writes no row.
- `workRecordCreated` (`POST /api/v1/datasets/{datasetId}/records`, ADR-585; one row per made
  record, in the insert's transaction, none for a repeat or a refusal): `tenant_id` and
  `operator_id` name the caller; `agent_id`, `job_id` and `vin` are those of the dataset's job;
  `detail` has `recordId`, `datasetId`, `templateId` and `templateVersion`, and no value of the
  record. The other columns are NULL.
- `annotationAdded` (`POST /api/v1/datasets/{datasetId}/annotations`, ADR-586; one row per added
  annotation, in the insert's transaction, none for a repeat or a refusal): `tenant_id` and
  `operator_id` name the caller; `agent_id`, `job_id` and `vin` are those of the dataset's job;
  `detail` has `annotationId` and `datasetId`, and nothing of what it says. The other columns are
  NULL.
- `annotationDeleted` (`DELETE /api/v1/datasets/{datasetId}/annotations/{annotationId}`, ADR-599;
  one row per annotation marked deleted, in the update's transaction, none for a repeat or a
  refusal): the columns and `detail` of `annotationAdded`.
- `recordTemplateStored` (`POST /api/v1/record-templates`, ADR-584; one row per stored version,
  in the insert's transaction, none for the same bytes again or a refusal): `tenant_id` and
  `operator_id` name the caller; `detail` has `templateId`, `version` and `digest`. The other
  columns are NULL.
- `documentStored` (`PUT /api/v1/documents/{sha256}`, ADR-500; one row per stored document, in the
  insert's transaction, none for a second store or a refusal): `tenant_id` and `operator_id`
  name the caller; `detail` has `digest`, `size` (bytes) and `kind` (`ecuDocument` or
  `identificationPlan`). `agent_id`, `job_id`, `vin`,
  `confirmation_level`, `on_site_approved` and `agent_reported_at` are NULL.

**Record templates (migration 0026, ADR-584)**
`record_templates` has one row per stored version, keyed `(tenant_id, id, version)`. The server
assigns `version` (from 1); rows are not updated or deleted. `body` is the JSON text as sent and
`digest` its SHA-256, 64 lowercase hex digits. It is not a part of `extensions`, whose rows
describe signed packages. `work_records.template_version` names a version of it. Annotations are
removed with their dataset (ADR-584).

**Annotations (migration 0028, ADR-586)**
`annotations` references its dataset with `ON DELETE CASCADE`. `created_at` and `updated_at`
default to `clock_timestamp()`. A deletion (ADR-599) sets `deleted_at` and `updated_at` and raises
`version`; the row is kept until its dataset is removed, so the retention passes' `annotations`
counts include deleted ones. Nothing else changes a row.

**Work records (migration 0027, ADR-585)**
`work_records` names its `procedure` dataset (`dataset_id`, required, `ON DELETE CASCADE`), a
stored template version (`(tenant_id, template_id, template_version)`, no cascade) and the
operator who created it (`created_by`). `(tenant_id, dataset_id, template_id, template_version)`
is unique. `work_record_items` and `work_record_history` reference their record with
`ON DELETE CASCADE`, so removing a dataset removes all three. `work_record_history.version` is
the item's version that the edit made; `(tenant_id, record_id, item_id, version)` is its key.
`work_records.created_at`, `work_record_items.updated_at` and `work_record_history.edited_at`
default to `clock_timestamp()`.

**Verdicts (migration 0035, ADR-602)**
`work_record_items.verdict` and `work_record_history.verdict` hold `ok`, `ng` or SQL `NULL`: the
verdict of the value the write stored, set by the write's statement. Rows written before the
migration stay `NULL`; an item's verdict is then computed when it is read. The check constraints
are added `NOT VALID`, so the migration reads no existing row.

**Version work records per item**
The unit of 3-way merge (4.4) is the item, so `work_record_items.version` exists. A write of one
item stores the item, its history row and one more `work_records.version` in one transaction that
holds the record's row lock; an item has a row from its first applied write on, and a cleared
value is SQL `NULL`.
`origin` distinguishes auto-filled values (from the vehicle, not editable) from manual entries.

**Change feed (migration 0033, ADR-597)**
`change_feed_head` has one row per tenant with a change: `last_seq`, the last number given. A
writer raises it in the statement that inserts its `change_feed` row, its last before the commit,
so a tenant's numbers follow commit order; `change_feed.seq` has no default. `payload` holds IDs
and an item's version, no value and no VIN. The removal of a dataset deletes its feed rows
(`change_feed_by_dataset`) in a statement after the removal's, since no foreign key ties them.

**Partition ever-growing tables**
`change_feed` and `audit_log` are `RANGE` partitioned. They are operated by setting a retention period
and dropping old partitions (15.1). Each has a default partition (`change_feed_default`,
`audit_log_default`, migration 0011) that takes every row no range partition takes; with no range
partition yet, it takes them all. Attaching a range partition checks the default partition for rows
in that range, so those rows are moved out of it before the range partition is attached.

## Tables not created

- **Dedicated job queue table**: partial indexes on `jobs` are enough (S/M stages in 15.1).
  Moving to `LISTEN/NOTIFY` at the L stage needs no extra table either
- **Monitoring frames**: display only, not recorded (4.6).
  Only captured windows go into `datasets`
- **Session tokens**: OIDC access tokens are not stored. Nor are the operators' login sessions
  (ADR-469): the server keeps them in memory, so a restart signs everyone out

## Column values

- Seed data (ADR-488). `confirmation_defaults (kind, level, grace_seconds)` is product-wide (no tenant ID) and
  holds the default confirmation level of each job kind (design 6.3, 5.1): `acquire`,
  `monitorSession` and `monitorCapture` are `notifyOnly`, `runSequence` and `writeSettings`
  are `gracePeriod`, `reprogram` and `actuatorTest` are `onSiteApproval`. A `gracePeriod` row, and no other, has `grace_seconds` above 0, 60 as seeded (`0036`, ADR-603). `identify` has no row, since no route creates
  it. A job creation reads its level here and fails without a row. The design's row for a firmware
  write to an unattended device is an agent-side condition and not a kind, so it is not seeded.
  Organization and per-agent policies may only tighten these defaults (a later item).
- Roles stay the `CHECK` list on `operator_roles.role` and are not a table (ADR-488). Their
  meaning (design 6.8, axis 1): `viewer` views acquired data; `worker` is the Operator role
  (acquisition, configuration value writes, work records); `reprogrammer` writes ECU firmware;
  `actuatorTester` runs actuator tests, held in addition to `worker` (ADR-558);
  `remote` executes while not on site (with the agent's own remote permission); `approver` is the
  approving side of two-person approval; `admin` publishes artifacts, sets policy, registers
  agents, stores record templates, sets retention periods, fetches agents' operational logs,
  raises an agent's log level for a while and reads the SOVD `logs` resource.
- The preset default is the column default of `agents.preset`, `personal` (design 6.6, 13.3); the
  other presets are `personalRemote` and `shared`. Relaxing a preset needs action on the device.

- `ir_documents.source_format`: `odx` or `csv-starlark` (the proprietary format, ADR-254).
  The comment in `0001_init.sql` still names the earlier `csv-js`; the column is free text, so
  no migration is needed.
- `agents.capabilities`: the agent's latest capabilities report, in the shape of `Capabilities`
  in `api/openapi.yaml` (ADR-521); `{}` until one is stored. The comment in `0001_init.sql` says
  it is updated on every connection; it is written each time a connection sends a report, which
  the agent does on every connection and when the report changes (migration 0018 adds
  `capabilities_at`).
- `agents.last_seen_at`: the control channel writes it at connect and at disconnect only (design
  15.1, ADR-468). The comment in `0001_init.sql`, which says the column is batch-written, no
  longer holds; a merged migration cannot change it (ADR-458 item 6).

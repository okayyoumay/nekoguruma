-- VIN deletion requests (design 4.3, 15.2, ADR-604).
--
--   vin_deletion_requests     one row per request. `vin` is held while the request is in
--                             progress and is null once it is `completed` (a CHECK). The counts
--                             are of what the request removed or redacted
--   vin_deletion_requests_open  at most one request in progress per tenant and VIN
--   vin_deletion_jobs         the jobs a request targets: the tenant's jobs that named the VIN
--                             when the request was made. `done_at` is when the job was redacted
--   jobs.vin_redacted_at      when the job's VIN was deleted; its `vin`, `request_hash` and
--                             `signed_job` are null
--   jobs.signed_job           nullable: null only for a job whose VIN was deleted
--
-- Nothing here rewrites or scans a row of a growing table: the new column has no default,
-- dropping NOT NULL changes the catalog only, and the constraint on `jobs` is NOT VALID, which
-- binds every later write and reads no stored row (every stored row has a `signed_job`).
CREATE TABLE vin_deletion_requests (
    tenant_id          uuid        NOT NULL REFERENCES tenants (id),
    id                 uuid        NOT NULL,
    requested_by       uuid        NOT NULL REFERENCES operators (id),
    vin                text,
    state              text        NOT NULL DEFAULT 'pending'
        CHECK (state IN ('pending','waiting','completed')),
    requested_at       timestamptz NOT NULL DEFAULT now(),
    completed_at       timestamptz,
    jobs_redacted      bigint      NOT NULL DEFAULT 0,
    events_deleted     bigint      NOT NULL DEFAULT 0,
    failure_details_removed bigint NOT NULL DEFAULT 0,
    objects_removed    bigint      NOT NULL DEFAULT 0,
    comm_log_requests_removed bigint NOT NULL DEFAULT 0,
    datasets_removed   bigint      NOT NULL DEFAULT 0,
    work_records_removed bigint    NOT NULL DEFAULT 0,
    annotations_removed bigint     NOT NULL DEFAULT 0,
    audit_rows_redacted bigint     NOT NULL DEFAULT 0,
    locks_removed      bigint      NOT NULL DEFAULT 0,
    PRIMARY KEY (tenant_id, id),
    CONSTRAINT vin_deletion_requests_done_check CHECK (
        (state = 'completed') = (completed_at IS NOT NULL)
        AND (state = 'completed') = (vin IS NULL))
);

CREATE UNIQUE INDEX vin_deletion_requests_open ON vin_deletion_requests (tenant_id, vin)
    WHERE state <> 'completed';

CREATE TABLE vin_deletion_jobs (
    tenant_id  uuid        NOT NULL,
    request_id uuid        NOT NULL,
    job_id     uuid        NOT NULL,
    done_at    timestamptz,
    PRIMARY KEY (tenant_id, request_id, job_id),
    FOREIGN KEY (tenant_id, request_id)
        REFERENCES vin_deletion_requests (tenant_id, id) ON DELETE CASCADE
);

ALTER TABLE jobs
    ADD COLUMN vin_redacted_at timestamptz,
    ALTER COLUMN signed_job DROP NOT NULL;

ALTER TABLE jobs ADD CONSTRAINT jobs_signed_job_redacted_check
    CHECK (signed_job IS NOT NULL OR vin_redacted_at IS NOT NULL) NOT VALID;

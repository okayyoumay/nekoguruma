-- Record templates (design 4.3.1, ADR-584): their own table, apart from `extensions`.
--
--   record_templates   one row per stored version of a template. `version` is assigned by the
--                      server, 1 for a new `id` and one more than the latest for a changed body;
--                      earlier versions are kept, since a work record names the version it was
--                      made from. `body` is the JSON text as it was sent, and `digest` its
--                      SHA-256 (64 lowercase hex digits)
--   work_records.template_version  is that integer; no code has written a row of the table
CREATE TABLE record_templates (
    tenant_id       uuid NOT NULL REFERENCES tenants(id),
    id              text NOT NULL,
    version         integer NOT NULL CHECK (version >= 1),
    body            text NOT NULL,
    digest          text NOT NULL,
    created_by      uuid NOT NULL REFERENCES operators(id),
    -- The time of the insert, not of the transaction's start: a store waits for the one before
    -- it, and a later version must not carry an earlier time.
    created_at      timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (tenant_id, id, version)
);

ALTER TABLE work_records
    ALTER COLUMN template_version TYPE integer USING template_version::integer;

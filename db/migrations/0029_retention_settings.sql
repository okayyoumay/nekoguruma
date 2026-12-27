-- The retention setting per tenant and record kind (design 4.3, ADR-237, ADR-587), and the date a
-- job's result is kept until.
--
--   retention_settings   one row per tenant and record kind that has a period; no row means the
--                        tenant keeps that kind without a date
--   jobs.retain_until    the UTC date of the job's end plus the months of the tenant's jobResult
--                        setting; null for an open job or a tenant without the setting
--
-- Rows that ended before this migration stay null until the tenant's first setting is stored.
CREATE TABLE retention_settings (
    tenant_id   uuid        NOT NULL REFERENCES tenants (id),
    kind        text        NOT NULL CHECK (kind IN ('jobResult')),
    months      integer     NOT NULL CHECK (months BETWEEN 1 AND 1200),
    updated_at  timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (tenant_id, kind)
);

ALTER TABLE jobs ADD COLUMN retain_until date;

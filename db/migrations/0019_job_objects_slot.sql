-- An index over every row of a job's generation and kind, whatever its state (design 14.3,
-- ADR-531). Begin counts a slot's rows before it starts an upload, and refuses the begin once the
-- slot has started 8; the partial index `job_objects_live` covers only the rows that are not
-- `failed`, so it cannot serve that count.
CREATE INDEX job_objects_slot ON job_objects (tenant_id, job_id, generation, kind);

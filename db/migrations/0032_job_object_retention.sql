-- The removal of a job's stored objects, log requests and dataset past its retention date
-- (design 4.3, ADR-590).
--
--   job_objects.state        `removing` is a row whose object the retention pass is to delete from
--                            the object store, and then the row. No reader sees the row, and it
--                            does not count as the live one of its job, generation and kind
--   job_objects_live         rebuilt so that a `removing` row holds no slot
--   job_objects_removing     the rows the pass is to sweep
--   jobs.details_removed_at  now means that everything of the job that the pass removes is gone or
--                            is in a `removing` row. A job marked before this migration that still
--                            has an object, a log request or a dataset loses the mark, so that the
--                            pass takes it again
ALTER TABLE job_objects
    DROP CONSTRAINT job_objects_state_check,
    ADD CONSTRAINT job_objects_state_check
        CHECK (state IN ('open','completing','finished','failed','removing'));

DROP INDEX job_objects_live;
CREATE UNIQUE INDEX job_objects_live ON job_objects (tenant_id, job_id, generation, kind)
    WHERE state NOT IN ('failed','removing');

CREATE INDEX job_objects_removing ON job_objects (tenant_id, id) WHERE state = 'removing';

UPDATE jobs j SET details_removed_at = NULL
WHERE j.details_removed_at IS NOT NULL
  AND (EXISTS (SELECT 1 FROM job_objects o
               WHERE o.tenant_id = j.tenant_id AND o.job_id = j.id)
       OR EXISTS (SELECT 1 FROM comm_log_requests r
                  WHERE r.tenant_id = j.tenant_id AND r.job_id = j.id)
       OR EXISTS (SELECT 1 FROM datasets d
                  WHERE d.tenant_id = j.tenant_id AND d.job_id = j.id AND d.kind = 'procedure'));

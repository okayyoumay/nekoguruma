-- The removal of the details of jobs whose retention date has passed (design 4.3, ADR-589).
--
--   jobs.details_removed_at  when the job's events and failure detail were removed; a job with
--                            this mark has ended and has no `failure_detail`, and is not looked
--                            at again. A report that ends or reopens the job clears it
--   jobs_details_due         the ended jobs without the mark, by the end their retention date
--                            counts from. It is keyed on `finished_at` and not on `retain_until`:
--                            an index on the date would end the heap-only updates of the
--                            recomputation that a change of the setting makes of every ended job
ALTER TABLE jobs
    ADD COLUMN details_removed_at timestamptz,
    ADD CONSTRAINT jobs_details_removed_check
        CHECK (details_removed_at IS NULL OR (finished_at IS NOT NULL AND failure_detail IS NULL));

CREATE INDEX jobs_details_due ON jobs (tenant_id, finished_at, id)
    WHERE details_removed_at IS NULL AND finished_at IS NOT NULL;

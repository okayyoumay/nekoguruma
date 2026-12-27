-- The removal of datasets whose retention date has passed (design 4.3, ADR-588).
--
--   dataset_chunks           removed with their dataset, as its work records and annotations are.
--                            The primary key leads with (tenant_id, dataset_id), which serves the
--                            cascade
--   jobs.dataset_removed_at  when the job's dataset was removed; the ingest makes no other. A
--                            job with this mark has no `dataset_id` and no `dataset_error`
ALTER TABLE dataset_chunks
    ADD CONSTRAINT dataset_chunks_dataset_fkey FOREIGN KEY (tenant_id, dataset_id)
        REFERENCES datasets (tenant_id, id) ON DELETE CASCADE;

ALTER TABLE jobs
    ADD COLUMN dataset_removed_at timestamptz,
    ADD CONSTRAINT jobs_dataset_removed_check
        CHECK (dataset_removed_at IS NULL OR (dataset_id IS NULL AND dataset_error IS NULL));

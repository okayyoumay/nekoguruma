-- Annotations of a dataset (design 4.3, ADR-586). No code has written the table before this
-- migration.
--
--   annotations   removed with their dataset (ADR-584 item 5)
--
-- `created_at` and `updated_at` are the time of the write, not of the transaction's start. The
-- cascade uses the index `annotations_by_dataset`.
ALTER TABLE annotations
    ALTER COLUMN created_at SET DEFAULT clock_timestamp(),
    ALTER COLUMN updated_at SET DEFAULT clock_timestamp(),
    ADD CONSTRAINT annotations_dataset_fkey FOREIGN KEY (tenant_id, dataset_id)
        REFERENCES datasets (tenant_id, id) ON DELETE CASCADE;

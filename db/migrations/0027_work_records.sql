-- Work records bound to a `procedure` dataset (design 4.3.1, ADR-585). No code has written the
-- three tables before this migration.
--
--   work_records          gains `created_by`; `dataset_id` is required and the record is removed
--                         with its dataset. It names a stored template version, which is never
--                         removed. A dataset has one record per template version
--   work_record_items     removed with their record
--   work_record_history   `version` is the item's version that the edit made, so that
--                         (tenant_id, record_id, item_id, version) identifies an edit; removed
--                         with its record
--
-- `created_at`, `updated_at` and `edited_at` are the time of the write, not of the transaction's
-- start.
ALTER TABLE work_records
    ALTER COLUMN dataset_id SET NOT NULL,
    ADD COLUMN created_by uuid NOT NULL REFERENCES operators(id),
    ALTER COLUMN created_at SET DEFAULT clock_timestamp(),
    ADD CONSTRAINT work_records_dataset_fkey FOREIGN KEY (tenant_id, dataset_id)
        REFERENCES datasets (tenant_id, id) ON DELETE CASCADE,
    ADD CONSTRAINT work_records_template_fkey
        FOREIGN KEY (tenant_id, template_id, template_version)
        REFERENCES record_templates (tenant_id, id, version),
    ADD CONSTRAINT work_records_one_per_template_version
        UNIQUE (tenant_id, dataset_id, template_id, template_version);

ALTER TABLE work_record_items
    ALTER COLUMN updated_at SET DEFAULT clock_timestamp(),
    ADD CONSTRAINT work_record_items_record_fkey FOREIGN KEY (tenant_id, record_id)
        REFERENCES work_records (tenant_id, id) ON DELETE CASCADE;

ALTER TABLE work_record_history
    ALTER COLUMN edited_at SET DEFAULT clock_timestamp(),
    ADD COLUMN version integer NOT NULL,
    ADD PRIMARY KEY (tenant_id, record_id, item_id, version),
    ADD CONSTRAINT work_record_history_record_fkey FOREIGN KEY (tenant_id, record_id)
        REFERENCES work_records (tenant_id, id) ON DELETE CASCADE;

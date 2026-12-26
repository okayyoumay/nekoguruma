-- The ingest of a job's result into `datasets` (design 4.3, 4.5, ADR-583).
--
--   datasets.kind       also allows `procedure`: the final state of a procedure run, held as one
--                       chunk of the format `vmstate/1` that names the job's `result` object
--   datasets_procedure  one `procedure` dataset per job; other kinds of the same job are not
--                       limited
--   jobs.dataset_error  why the finished result of a completed job made no dataset; set only
--                       where `dataset_id` stays empty
--   job_objects.verdict what the server made of a finished `result` object; empty when it did not
--                       judge the object (another kind, an identification job's, one over 64 MiB,
--                       or one finished before this migration)
ALTER TABLE datasets DROP CONSTRAINT datasets_kind_check;
ALTER TABLE datasets ADD CONSTRAINT datasets_kind_check CHECK (kind IN
    ('series','snapshot','selfTest','monitorCapture','procedure'));

CREATE UNIQUE INDEX datasets_procedure ON datasets (tenant_id, job_id) WHERE kind = 'procedure';

ALTER TABLE jobs
    ADD COLUMN dataset_error text
        CONSTRAINT jobs_dataset_error_check CHECK (dataset_error IN ('malformed','unknownSchemaVersion')),
    ADD CONSTRAINT jobs_dataset_mark_check CHECK (dataset_id IS NULL OR dataset_error IS NULL);

ALTER TABLE job_objects
    ADD COLUMN verdict text
        CONSTRAINT job_objects_verdict_check CHECK (verdict IN ('ok','malformed','unknownSchemaVersion')),
    ADD CONSTRAINT job_objects_verdict_finished_result_check
        CHECK (verdict IS NULL OR (kind = 'result' AND state = 'finished'));

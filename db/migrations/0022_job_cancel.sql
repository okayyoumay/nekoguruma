-- An operator's cancel of a job (design 5.3, 5.6, ADR-568): when it was asked for and by whom.
-- Both columns are set together, by the first accepted request, and are cleared only when a report
-- reopens a needsOnSiteRecovery job (ADR-569). The
-- `state` column keeps what the agent last reported; while a job that has them is not finished,
-- the server shows it as `cancelRequested` and sends `cancelCommand` to its agent until the job
-- ends. The partial index serves that task's scan of one agent's open requests.
ALTER TABLE jobs
    ADD COLUMN cancel_requested_at timestamptz,
    ADD COLUMN cancel_requested_by uuid REFERENCES operators(id),
    ADD CONSTRAINT jobs_cancel_request_check
        CHECK ((cancel_requested_at IS NULL) = (cancel_requested_by IS NULL));

CREATE INDEX jobs_cancel_open ON jobs (agent_id)
    WHERE cancel_requested_at IS NOT NULL AND finished_at IS NULL;

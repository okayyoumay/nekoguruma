-- When the server may end a job the agent acknowledged but has not reported past `received`, and
-- which `expired` ends the server wrote at a start deadline (design 5.3, ADR-520 items 5 and 6).
--
--   run_until            the start deadline plus the run allowance of the job's kind: the time the
--                        job's vehicle lock expires (ADR-480 item 4), kept for a job without a VIN
--                        too. The creation route writes it with the job. The expiry task ends a
--                        `received` job whose delivery was acknowledged only once this time has
--                        passed; a row without one is ended at its start deadline, as before.
--                        Rows that exist when this migration runs get the allowance of their kind
--                        (`writeSettings` 30 minutes, any other 10)
--   expired_at_deadline  true while the row's `expired` end is the one the expiry task wrote. A
--                        later report from the agent past `received` replaces that end; every
--                        other end, the agent's own `expired` included, keeps it false. Rows that
--                        exist when this migration runs keep false: an older end is final
ALTER TABLE jobs
    ADD COLUMN run_until timestamptz,
    ADD COLUMN expired_at_deadline boolean NOT NULL DEFAULT false;

UPDATE jobs SET run_until = start_deadline
    + make_interval(secs => CASE kind WHEN 'writeSettings' THEN 1800 ELSE 600 END);

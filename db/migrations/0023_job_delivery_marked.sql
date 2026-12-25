-- When a delivery mark was last made on a job (design 5.3, ADR-569). Unlike `delivery_sent_at`,
-- which a release clears, it is never cleared: it says every frame of the job was queued at or
-- after no later time, which is what lets a `reconcile` end a cancelled job that was sent and not
-- acknowledged. A row released before this migration keeps no mark and is never ended that way.
ALTER TABLE jobs ADD COLUMN delivery_marked_at timestamptz;

UPDATE jobs SET delivery_marked_at = delivery_sent_at;

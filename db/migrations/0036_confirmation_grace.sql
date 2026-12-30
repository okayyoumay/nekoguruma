-- The server-held grace period (design 5.1, 6.3, ADR-603): a job whose confirmation level is
-- `gracePeriod` is not delivered before its grace period has passed, so that it can be cancelled.
-- The period is a product value beside the level, in seconds, and only that level has one.
ALTER TABLE confirmation_defaults ADD COLUMN grace_seconds integer;

UPDATE confirmation_defaults SET grace_seconds = 60 WHERE level = 'gracePeriod';

ALTER TABLE confirmation_defaults ADD CONSTRAINT confirmation_defaults_grace_check CHECK (
    (level = 'gracePeriod') = (grace_seconds IS NOT NULL)
    AND (grace_seconds IS NULL OR grace_seconds > 0));

-- The time before which the queue does not deliver the job, set by its creation when its level has
-- a grace period. A nullable column without a default changes the catalog only and rewrites no
-- row; a job created before it has none and is not held.
ALTER TABLE jobs ADD COLUMN deliver_after timestamptz;

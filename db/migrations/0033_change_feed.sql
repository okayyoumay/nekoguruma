-- The change feed is written and read (design 4.4, ADR-597). No code has written `change_feed`
-- before this migration.
--
--   change_feed_head        one row per tenant: the last number given to a change of the tenant.
--                           A writer raises it in the statement that inserts its feed row, last
--                           before it commits, so the numbers of a tenant follow commit order
--   change_feed.seq         given by the writer; the sequence and its default are dropped
--   change_feed_by_tenant   the read of a page
--   change_feed_by_dataset  the removal of the rows of a removed dataset
CREATE TABLE change_feed_head (
    tenant_id       uuid PRIMARY KEY REFERENCES tenants(id),
    last_seq        bigint NOT NULL
);

ALTER TABLE change_feed ALTER COLUMN seq DROP DEFAULT;
DROP SEQUENCE change_feed_seq_seq;

CREATE INDEX change_feed_by_tenant ON change_feed (tenant_id, seq);
CREATE INDEX change_feed_by_dataset ON change_feed (tenant_id, dataset_id);

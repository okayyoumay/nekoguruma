-- Which stored documents a tenant's offline kits carry (design 5.7.2, ADR-612).
--
-- Safe in one transaction: `ADD COLUMN` with a constant default changes the catalogue only
-- (PostgreSQL 11 and later), and the index is built by one scan of `ir_documents`, which holds
-- one row per stored document and not per job or event.
ALTER TABLE ir_documents ADD COLUMN offline_kit boolean NOT NULL DEFAULT false;

-- A kit names at most one identification plan.
CREATE UNIQUE INDEX ir_documents_one_offline_kit_plan ON ir_documents (tenant_id)
    WHERE offline_kit AND kind = 'identificationPlan';

COMMENT ON COLUMN ir_documents.offline_kit IS
    'whether the tenant''s offline kits carry the document, set by an administrator (ADR-612)';

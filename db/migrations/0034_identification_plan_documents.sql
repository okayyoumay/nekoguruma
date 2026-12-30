-- An identification plan is stored as a row of `ir_documents` beside the ECU documents it names
-- (design 8.8.2, 14.3, ADR-600).
--
-- Safe in one transaction: `ADD COLUMN` with a constant default changes the catalogue only
-- (PostgreSQL 11 and later), `DROP NOT NULL` does not read the table, and the CHECK constraint's
-- one scan is of `ir_documents`, which holds one row per stored document and not per job or event.
ALTER TABLE ir_documents
    ADD COLUMN kind text NOT NULL DEFAULT 'ecuDocument'
        CONSTRAINT ir_documents_kind CHECK (kind IN ('ecuDocument', 'identificationPlan'));

-- A plan has no variant and no conversion source.
ALTER TABLE ir_documents
    ALTER COLUMN variant_name DROP NOT NULL,
    ALTER COLUMN source_format DROP NOT NULL;

ALTER TABLE ir_documents
    ADD CONSTRAINT ir_documents_kind_columns CHECK (
        CASE kind
            WHEN 'ecuDocument' THEN variant_name IS NOT NULL AND source_format IS NOT NULL
            ELSE variant_name IS NULL AND source_format IS NULL AND source_digest IS NULL
                AND extension_id IS NULL AND part_numbers = '{}' AND sw_versions = '{}'
                AND NOT actuator_test
        END);

COMMENT ON COLUMN ir_documents.kind IS
    'ecuDocument, or identificationPlan (diag_ir::plan), ADR-600';
COMMENT ON COLUMN ir_documents.schema_version IS
    'the IR schema version of an ECU document, the plan format version of a plan';

-- The documents a stored plan names, so that the download route can tell them without reading
-- the plan. Written in the transaction that inserts the plan's row.
CREATE TABLE identification_plan_documents (
    tenant_id       uuid NOT NULL,
    plan_digest     text NOT NULL,
    document_digest text NOT NULL,
    PRIMARY KEY (tenant_id, plan_digest, document_digest),
    FOREIGN KEY (tenant_id, plan_digest) REFERENCES ir_documents (tenant_id, digest),
    FOREIGN KEY (tenant_id, document_digest) REFERENCES ir_documents (tenant_id, digest)
);

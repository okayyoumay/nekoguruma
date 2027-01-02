-- The offline kits the server issued (design 5.7.2, ADR-612 item 7). The download route reads a
-- kit here to tell which documents and which identification plan it names (ADR-615).
--
-- Safe in one transaction: the table is new and empty, and the unique constraint on `ir_documents`
-- is built by one scan of that table, which holds one row per stored document and not per job or
-- event.

-- A foreign key can only name a unique key, and `offline_kits` names a plan with its kind.
ALTER TABLE ir_documents
    ADD CONSTRAINT ir_documents_digest_kind UNIQUE (tenant_id, digest, kind);
CREATE TABLE offline_kits (
    id               uuid PRIMARY KEY,
    tenant_id        uuid NOT NULL REFERENCES tenants (id),
    agent_id         uuid NOT NULL REFERENCES agents (id),
    operator_id      uuid NOT NULL REFERENCES operators (id),
    issued_at        timestamptz NOT NULL,
    expires_at       timestamptz NOT NULL,
    run_limit        integer NOT NULL
        CONSTRAINT offline_kits_run_limit CHECK (run_limit BETWEEN 1 AND 100),
    plan_digest      text,
    -- Fixed, so that the foreign key below reaches rows of this kind alone.
    plan_kind        text NOT NULL DEFAULT 'identificationPlan'
        CONSTRAINT offline_kits_plan_kind CHECK (plan_kind = 'identificationPlan'),
    document_digests text[] NOT NULL,
    CONSTRAINT offline_kits_period CHECK (expires_at > issued_at),
    CONSTRAINT offline_kits_carries
        CHECK (plan_digest IS NOT NULL OR cardinality(document_digests) > 0),
    -- No NULL and nothing but 64 lowercase hex digits: the joined text is that many digests,
    -- and its length leaves no element that holds a separator.
    CONSTRAINT offline_kits_document_digests CHECK (
        array_position(document_digests, NULL) IS NULL
        AND array_to_string(document_digests, ',') ~ '^([0-9a-f]{64}(,[0-9a-f]{64})*)?$'
        AND octet_length(array_to_string(document_digests, ','))
            = greatest(cardinality(document_digests) * 65 - 1, 0)),
    FOREIGN KEY (tenant_id, plan_digest, plan_kind)
        REFERENCES ir_documents (tenant_id, digest, kind)
);

COMMENT ON COLUMN offline_kits.id IS 'the kit ID the signed kit carries';
COMMENT ON COLUMN offline_kits.plan_digest IS
    'the kit''s identification plan (ir_documents of the kind identificationPlan), if it has one';
COMMENT ON COLUMN offline_kits.document_digests IS
    'the SHA-256 of each document the kit lists, as ir_documents.digest writes it';

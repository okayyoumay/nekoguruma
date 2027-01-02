-- The offline kits the server issued (design 5.7.2, ADR-612 item 7). The download route reads a
-- kit here to tell which documents and which identification plan it names (ADR-615).
--
-- Safe in one transaction: a new, empty table.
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
    document_digests text[] NOT NULL,
    CONSTRAINT offline_kits_period CHECK (expires_at > issued_at),
    CONSTRAINT offline_kits_carries
        CHECK (plan_digest IS NOT NULL OR cardinality(document_digests) > 0),
    FOREIGN KEY (tenant_id, plan_digest) REFERENCES ir_documents (tenant_id, digest)
);

COMMENT ON COLUMN offline_kits.id IS 'the kit ID the signed kit carries';
COMMENT ON COLUMN offline_kits.plan_digest IS
    'the kit''s identification plan (ir_documents of the kind identificationPlan), if it has one';
COMMENT ON COLUMN offline_kits.document_digests IS
    'the SHA-256 of each document the kit lists, as ir_documents.digest writes it';

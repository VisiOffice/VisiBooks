-- Issue #124: Multi-company entity grants for API / OAuth keys (e.g. read-only tax product keys).
-- Access table (like `grants` and `agent_keys`): queried unscoped during authentication
-- and always filtered explicitly by `agent_key_id`.

CREATE TABLE agent_key_entity_grants (
    agent_key_id uuid NOT NULL REFERENCES agent_keys(id) ON DELETE CASCADE,
    granted_company_id uuid NOT NULL REFERENCES companies(id) ON DELETE CASCADE,
    created_at timestamptz NOT NULL,
    PRIMARY KEY (agent_key_id, granted_company_id)
);

CREATE INDEX agent_key_entity_grants_company
    ON agent_key_entity_grants (granted_company_id);

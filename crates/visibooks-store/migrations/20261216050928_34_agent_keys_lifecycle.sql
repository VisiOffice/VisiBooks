-- Issue #34: Agent key lifecycle (expiry, pause/resume, read-only mode, last_used_at, audit attribution).

ALTER TABLE agent_keys
    ADD COLUMN read_only boolean NOT NULL DEFAULT false,
    ADD COLUMN expires_at timestamptz,
    ADD COLUMN paused_at timestamptz,
    ADD COLUMN paused_by uuid REFERENCES people(id),
    ADD COLUMN revoked_by uuid REFERENCES people(id),
    ADD COLUMN last_used_at timestamptz,
    ADD COLUMN updated_at timestamptz;

UPDATE agent_keys SET updated_at = created_at WHERE updated_at IS NULL;

ALTER TABLE agent_keys
    ALTER COLUMN updated_at SET NOT NULL;

CREATE INDEX agent_keys_company_created
    ON agent_keys (company_id, created_at DESC, id DESC);

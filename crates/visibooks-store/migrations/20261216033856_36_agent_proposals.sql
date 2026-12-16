-- Issue #36: Agent proposals review queue (create, list, get, approve, reject).
--
-- Company-scoped with forced row-level security. Legacy Rails defined an unused
-- `expired` status that nothing ever set; it is dropped here.

CREATE TABLE agent_proposals (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    kind text NOT NULL CHECK (kind ~ '^[a-z][a-z0-9_]*$'),
    title text CHECK (title IS NULL OR (length(title) BETWEEN 1 AND 120)),
    rationale text NOT NULL CHECK (length(rationale) BETWEEN 10 AND 2000),
    payload jsonb NOT NULL DEFAULT '{}'::jsonb,
    preview jsonb NOT NULL DEFAULT '{}'::jsonb,
    status text NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'approved', 'rejected', 'failed')),
    result jsonb NOT NULL DEFAULT '{}'::jsonb,
    proposed_by uuid REFERENCES agent_keys(id),
    reviewed_by uuid REFERENCES people(id),
    reviewed_at timestamptz,
    executed_at timestamptz,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT agent_proposals_company_id_unique UNIQUE (company_id, id)
);

CREATE INDEX agent_proposals_company_created
    ON agent_proposals (company_id, created_at DESC, id DESC);

CREATE INDEX agent_proposals_company_status_created
    ON agent_proposals (company_id, status, created_at DESC, id DESC);

CREATE INDEX agent_proposals_proposed_by
    ON agent_proposals (company_id, proposed_by)
    WHERE proposed_by IS NOT NULL;

SELECT visibooks_enable_rls('agent_proposals');

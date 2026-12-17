-- Issue #113: Agent sessions (shared session log).
--
-- One company-scoped row per agent working session on a company's books,
-- shared across desktop, web, and connector clients and isolated by forced
-- row-level security.

CREATE TABLE agent_sessions (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    person_id uuid REFERENCES people(id),
    agent text NOT NULL DEFAULT 'other'
        CHECK (agent IN ('claude', 'codex', 'gemini', 'grok', 'connector', 'other')),
    client text NOT NULL DEFAULT 'desktop'
        CHECK (client IN ('desktop', 'web', 'connector')),
    status text NOT NULL DEFAULT 'open'
        CHECK (status IN ('open', 'ended')),
    external_session_id text
        CHECK (external_session_id IS NULL OR char_length(btrim(external_session_id)) BETWEEN 1 AND 512),
    started_at timestamptz NOT NULL,
    ended_at timestamptz,
    summary text
        CHECK (summary IS NULL OR char_length(summary) <= 4000),
    decisions text[] NOT NULL DEFAULT '{}'::text[]
        CHECK (cardinality(decisions) <= 50),
    open_items text[] NOT NULL DEFAULT '{}'::text[]
        CHECK (cardinality(open_items) <= 50),
    change_summary jsonb NOT NULL DEFAULT '{}'::jsonb
        CHECK (jsonb_typeof(change_summary) = 'object'),
    turns integer NOT NULL DEFAULT 0
        CHECK (turns >= 0),
    tool_calls integer NOT NULL DEFAULT 0
        CHECK (tool_calls >= 0),
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT agent_sessions_company_id_unique UNIQUE (company_id, id)
);

CREATE INDEX agent_sessions_company_started
    ON agent_sessions (company_id, started_at DESC, id DESC);

CREATE INDEX agent_sessions_company_agent_started
    ON agent_sessions (company_id, agent, started_at DESC, id DESC);

CREATE INDEX agent_sessions_company_external
    ON agent_sessions (company_id, external_session_id)
    WHERE external_session_id IS NOT NULL;

CREATE INDEX agent_sessions_person
    ON agent_sessions (person_id)
    WHERE person_id IS NOT NULL;

SELECT visibooks_enable_rls('agent_sessions');

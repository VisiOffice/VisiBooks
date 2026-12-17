-- Issue #114: Business context (ask_owner, owner decisions and agent memory).
--
-- Company-scoped with forced row-level security. Pending rows are questions
-- queued for the owner; answered rows are durable context. Only one pending
-- row may exist per (company_id, context_key).

CREATE TABLE business_contexts (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    agent_key_id uuid REFERENCES agent_keys(id),
    asked_by_person_id uuid REFERENCES people(id),
    context_key text NOT NULL CHECK (
        length(context_key) BETWEEN 2 AND 120
        AND context_key ~ '^[a-z0-9][a-z0-9:_-]*$'
    ),
    title text CHECK (title IS NULL OR (length(title) BETWEEN 1 AND 120)),
    question text NOT NULL CHECK (length(question) BETWEEN 5 AND 1000),
    why_it_matters text CHECK (why_it_matters IS NULL OR length(why_it_matters) <= 2000),
    options jsonb NOT NULL DEFAULT '[]'::jsonb CHECK (
        jsonb_typeof(options) = 'array' AND jsonb_array_length(options) <= 6
    ),
    resources jsonb NOT NULL DEFAULT '[]'::jsonb CHECK (
        jsonb_typeof(resources) = 'array' AND jsonb_array_length(resources) <= 20
    ),
    answer text,
    status text NOT NULL DEFAULT 'pending' CHECK (
        status IN ('pending', 'answered', 'dismissed', 'superseded')
    ),
    memory_scope text CHECK (memory_scope IS NULL OR memory_scope IN ('once', 'entity')),
    answer_source text CHECK (answer_source IS NULL OR answer_source IN ('owner_review', 'agent_reported')),
    source_note text CHECK (source_note IS NULL OR length(source_note) <= 1000),
    answered_by uuid REFERENCES people(id),
    answered_at timestamptz,
    dismissed_by uuid REFERENCES people(id),
    dismissed_at timestamptz,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT business_contexts_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT business_contexts_answered_fields CHECK (
        status <> 'answered'
        OR (
            answer IS NOT NULL
            AND length(btrim(answer)) >= 1
            AND memory_scope IS NOT NULL
            AND answer_source IS NOT NULL
        )
    )
);

-- Only one pending question may exist per company and context_key.
CREATE UNIQUE INDEX business_contexts_company_key_pending
    ON business_contexts (company_id, context_key)
    WHERE status = 'pending';

CREATE INDEX business_contexts_company_created
    ON business_contexts (company_id, created_at DESC, id DESC);

CREATE INDEX business_contexts_company_status_created
    ON business_contexts (company_id, status, created_at DESC, id DESC);

CREATE INDEX business_contexts_company_key_status
    ON business_contexts (company_id, context_key, status);

CREATE INDEX business_contexts_agent_key
    ON business_contexts (company_id, agent_key_id)
    WHERE agent_key_id IS NOT NULL;

SELECT visibooks_enable_rls('business_contexts');

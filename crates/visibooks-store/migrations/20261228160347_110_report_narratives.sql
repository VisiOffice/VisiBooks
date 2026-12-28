-- Issue #110: P&L grounded report narrative cache and provider telemetry.
--
-- Stores every narrative generation attempt that reached a model provider
-- (status: generated | rejected | failed), its provider/model/token/latency
-- telemetry, validation outcome, fallback reason, and rendered narrative.
-- Successful ('generated') rows are cached by (company_id, report, input_hash).

CREATE TABLE report_narratives (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id) ON DELETE CASCADE,
    actor_kind text NOT NULL CHECK (actor_kind IN ('person', 'agent', 'system')),
    actor_id uuid,
    report text NOT NULL CHECK (length(btrim(report)) > 0),
    input_hash text NOT NULL CHECK (length(btrim(input_hash)) > 0),
    input_policy_id text NOT NULL CHECK (length(btrim(input_policy_id)) > 0),
    selection_policy_id text NOT NULL CHECK (length(btrim(selection_policy_id)) > 0),
    selection_schema_version integer NOT NULL CHECK (selection_schema_version >= 1),
    status text NOT NULL CHECK (status IN ('generated', 'rejected', 'failed')),
    provider text,
    model text,
    input_tokens integer CHECK (input_tokens IS NULL OR input_tokens >= 0),
    output_tokens integer CHECK (output_tokens IS NULL OR output_tokens >= 0),
    latency_ms integer CHECK (latency_ms IS NULL OR latency_ms >= 0),
    validation_outcome text NOT NULL CHECK (length(btrim(validation_outcome)) > 0),
    fallback_reason text,
    narrative jsonb NOT NULL DEFAULT '{}'::jsonb,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL
);

CREATE INDEX report_narratives_lookup_idx
    ON report_narratives (company_id, report, input_hash, status, created_at DESC, id DESC);

CREATE INDEX report_narratives_company_created_idx
    ON report_narratives (company_id, created_at DESC, id DESC);

SELECT visibooks_enable_rls('report_narratives');

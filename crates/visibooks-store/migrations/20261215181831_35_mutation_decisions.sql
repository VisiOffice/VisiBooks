-- Issue #35: Agent mutation policy and immutable decision log.
--
-- Every agent (and AI) mutation records one append-only authorization decision
-- before executing. Rows are isolated per company by forced RLS and protected
-- against UPDATE/DELETE by a trigger, matching `events`.

CREATE TABLE mutation_decisions (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    policy_name text NOT NULL CHECK (length(policy_name) > 0),
    policy_version integer NOT NULL CHECK (policy_version >= 1),
    action text NOT NULL CHECK (length(action) > 0),
    outcome text NOT NULL CHECK (outcome IN ('auto_execute', 'require_approval', 'reject')),
    reason text NOT NULL CHECK (length(reason) > 0),
    source text NOT NULL CHECK (length(source) > 0),
    evidence jsonb NOT NULL DEFAULT '{}'::jsonb,
    initiator_kind text NOT NULL CHECK (initiator_kind IN ('person', 'agent', 'system')),
    initiator_id uuid,
    subject_id uuid,
    created_at timestamptz NOT NULL,

    CONSTRAINT mutation_decisions_company_id_unique UNIQUE (company_id, id)
);

CREATE INDEX mutation_decisions_company
    ON mutation_decisions (company_id, created_at DESC, id DESC);
CREATE INDEX mutation_decisions_subject
    ON mutation_decisions (company_id, subject_id)
    WHERE subject_id IS NOT NULL;
CREATE INDEX mutation_decisions_policy
    ON mutation_decisions (company_id, policy_name, policy_version);

SELECT visibooks_enable_rls('mutation_decisions');

CREATE FUNCTION mutation_decisions_append_only() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'mutation_decisions are append-only';
END $$;
CREATE TRIGGER mutation_decisions_append_only BEFORE UPDATE OR DELETE ON mutation_decisions
    FOR EACH ROW EXECUTE FUNCTION mutation_decisions_append_only();

-- Link audit events emitted by an authorized agent command back to its decision.
ALTER TABLE events
    ADD COLUMN mutation_decision_id uuid;
ALTER TABLE events
    ADD CONSTRAINT events_mutation_decision_fk
    FOREIGN KEY (company_id, mutation_decision_id)
    REFERENCES mutation_decisions (company_id, id);
CREATE INDEX events_mutation_decision
    ON events (company_id, mutation_decision_id)
    WHERE mutation_decision_id IS NOT NULL;

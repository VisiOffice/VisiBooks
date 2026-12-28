-- Issue #275: Agent runs, run_id tracking on events & mutation_decisions, and
-- atomic run reverts.
--
-- Every command executed under an agent session records that session's id as
-- `run_id` on its events and mutation decisions. System runs (workers,
-- autopilot, post-import automation) and run reverts also get an `agent_runs`
-- row and `run_id`. A person's own ordinary commands have `run_id = NULL`.

CREATE TABLE agent_runs (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    kind text NOT NULL CHECK (kind IN ('agent_session', 'system', 'revert')),
    session_id uuid,
    actor_kind text NOT NULL CHECK (actor_kind IN ('person', 'agent', 'system')),
    actor_id uuid,
    source text,
    reverts_run_id uuid,
    reverted_by_run_id uuid,
    reverted_at timestamptz,
    started_at timestamptz NOT NULL,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT agent_runs_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT agent_runs_session_fk
        FOREIGN KEY (company_id, session_id)
        REFERENCES agent_sessions (company_id, id),
    CONSTRAINT agent_runs_reverts_run_fk
        FOREIGN KEY (company_id, reverts_run_id)
        REFERENCES agent_runs (company_id, id),
    CONSTRAINT agent_runs_reverted_by_run_fk
        FOREIGN KEY (company_id, reverted_by_run_id)
        REFERENCES agent_runs (company_id, id),
    CONSTRAINT agent_runs_session_matches_id
        CHECK (session_id IS NULL OR session_id = id),
    CONSTRAINT agent_runs_kind_session_check
        CHECK (
            (kind = 'agent_session' AND session_id IS NOT NULL)
            OR (kind <> 'agent_session' AND session_id IS NULL)
        ),
    CONSTRAINT agent_runs_revert_check
        CHECK (
            (kind = 'revert' AND reverts_run_id IS NOT NULL AND reverts_run_id <> id)
            OR (kind <> 'revert' AND reverts_run_id IS NULL)
        ),
    CONSTRAINT agent_runs_reverted_consistency
        CHECK (
            (reverted_by_run_id IS NULL AND reverted_at IS NULL)
            OR (reverted_by_run_id IS NOT NULL AND reverted_at IS NOT NULL AND reverted_by_run_id <> id)
        )
);

CREATE INDEX agent_runs_company_started
    ON agent_runs (company_id, started_at DESC, id DESC);

CREATE INDEX agent_runs_company_kind_started
    ON agent_runs (company_id, kind, started_at DESC, id DESC);

CREATE UNIQUE INDEX agent_runs_one_revert_per_target
    ON agent_runs (company_id, reverts_run_id)
    WHERE reverts_run_id IS NOT NULL;

SELECT visibooks_enable_rls('agent_runs');

ALTER TABLE events
    ADD COLUMN run_id uuid;
ALTER TABLE events
    ADD CONSTRAINT events_run_fk
    FOREIGN KEY (company_id, run_id)
    REFERENCES agent_runs (company_id, id);
CREATE INDEX events_company_run
    ON events (company_id, run_id, id ASC)
    WHERE run_id IS NOT NULL;

ALTER TABLE mutation_decisions
    ADD COLUMN run_id uuid;
ALTER TABLE mutation_decisions
    ADD CONSTRAINT mutation_decisions_run_fk
    FOREIGN KEY (company_id, run_id)
    REFERENCES agent_runs (company_id, id);
CREATE INDEX mutation_decisions_company_run
    ON mutation_decisions (company_id, run_id, created_at ASC, id ASC)
    WHERE run_id IS NOT NULL;

-- Issue #286: Owner decisions from wave 22-23 reviews.
--
-- 1. Implicit daily runs for agent keys that write without a `run_id` and have
--    no open agent session: `agent_runs.kind = 'agent_implicit'` with
--    `implicit_date` (UTC day) and at most one active (non-reverted) implicit
--    run per `(company_id, agent_key_id, implicit_date)`.
-- 2. Nightly autopilot off by default: change `company_settings.autopilot_enabled`
--    default from `true` to `false`, and reset existing rows to `false` unless
--    a person's latest `settings.updated` event touching `autopilot_enabled`
--    explicitly set it to `true`.

ALTER TABLE agent_runs
    DROP CONSTRAINT agent_runs_kind_check,
    ADD CONSTRAINT agent_runs_kind_check
        CHECK (kind IN ('agent_session', 'agent_implicit', 'system', 'revert')),
    ADD COLUMN implicit_date date,
    ADD CONSTRAINT agent_runs_implicit_check
        CHECK (
            (
                kind = 'agent_implicit'
                AND session_id IS NULL
                AND actor_kind = 'agent'
                AND actor_id IS NOT NULL
                AND implicit_date IS NOT NULL
            )
            OR (kind <> 'agent_implicit' AND implicit_date IS NULL)
        );

CREATE UNIQUE INDEX agent_runs_one_active_implicit_per_key_day
    ON agent_runs (company_id, actor_id, implicit_date)
    WHERE kind = 'agent_implicit' AND reverted_by_run_id IS NULL;

CREATE INDEX agent_runs_company_actor_session
    ON agent_runs (company_id, actor_id, started_at DESC, id DESC)
    WHERE kind = 'agent_session' AND actor_kind = 'agent' AND reverted_by_run_id IS NULL;

ALTER TABLE company_settings
    ALTER COLUMN autopilot_enabled SET DEFAULT false;

-- `company_settings` and `events` have FORCE ROW LEVEL SECURITY, and a
-- migration runs with `visibooks.company_id` unset, so under the
-- (non-superuser) app role this backfill would see no rows and silently leave
-- every existing company on autopilot. Lift FORCE for the owner just for the
-- backfill; the whole migration runs in one transaction, so no app query ever
-- sees the tables without it.
ALTER TABLE company_settings NO FORCE ROW LEVEL SECURITY;
ALTER TABLE events NO FORCE ROW LEVEL SECURITY;

UPDATE company_settings cs
SET autopilot_enabled = false
WHERE cs.autopilot_enabled = true
  AND NOT EXISTS (
      SELECT 1
      FROM (
          SELECT (e.payload->'changes'->'autopilot_enabled'->>'to') AS to_val
          FROM events e
          WHERE e.company_id = cs.company_id
            AND e.kind = 'settings.updated'
            AND e.actor_kind = 'person'
            AND e.payload->'changes' ? 'autopilot_enabled'
          ORDER BY e.id DESC
          LIMIT 1
      ) latest
      WHERE latest.to_val = 'true'
  );

ALTER TABLE events FORCE ROW LEVEL SECURITY;
ALTER TABLE company_settings FORCE ROW LEVEL SECURITY;

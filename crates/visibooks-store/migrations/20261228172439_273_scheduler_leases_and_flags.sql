-- Issue #273: Background scheduler for recurring journal entries and nightly
-- autopilot.
--
-- 1. `recurring_journal_entries.auto_post`: per-entry opt-in flag (default
--    false, conservative). Only active recurring entries with `auto_post = true`
--    are posted automatically by the background scheduler or
--    `recurring.post_due_auto`; manual `recurring.post_due` (person-only)
--    continues to post all due active recurring entries.
-- 2. `company_settings.recurring_auto_post_enabled` and `autopilot_enabled`:
--    per-company enable flags with conservative defaults:
--    - `recurring_auto_post_enabled` defaults to true (posts only entries whose
--      own `auto_post = true`; admin can turn off per company).
--    - `autopilot_enabled` defaults to true (follows existing autopilot rules:
--      `books_kept_elsewhere = false` and `ledger_start_date IS NOT NULL`; admin
--      can turn off per company).
-- 3. `scheduler_job_leases`: per-(company_id, job_kind) lease and daily run
--    tracking table protected by forced RLS, guaranteeing:
--    - two server instances never run the same company job concurrently,
--    - crashed holders' leases expire cleanly,
--    - nightly autopilot runs at most once per company per UTC day,
--    - per-company errors are recorded without aborting other companies.
-- 4. Narrow SELECT-only worker lookup RLS policies gated on
--    `visibooks.scheduler_worker = '1'` for cross-company candidate discovery.

ALTER TABLE recurring_journal_entries
    ADD COLUMN auto_post boolean NOT NULL DEFAULT false;

CREATE INDEX recurring_journal_entries_worker_auto_post
    ON recurring_journal_entries (company_id, id)
    WHERE status = 'active' AND auto_post = true;

CREATE POLICY recurring_journal_entries_worker_lookup ON recurring_journal_entries
    FOR SELECT
    USING (
        current_setting('visibooks.scheduler_worker', true) = '1'
        AND status = 'active'
        AND auto_post = true
    );

CREATE POLICY scheduled_entries_worker_lookup ON scheduled_entries
    FOR SELECT
    USING (
        current_setting('visibooks.scheduler_worker', true) = '1'
        AND status = 'pending'
    );

ALTER TABLE company_settings
    ADD COLUMN recurring_auto_post_enabled boolean NOT NULL DEFAULT true,
    ADD COLUMN autopilot_enabled boolean NOT NULL DEFAULT true;

CREATE POLICY company_settings_scheduler_worker_lookup ON company_settings
    FOR SELECT
    USING (
        current_setting('visibooks.scheduler_worker', true) = '1'
    );

CREATE TABLE scheduler_job_leases (
    company_id uuid NOT NULL REFERENCES companies(id) ON DELETE CASCADE,
    job_kind text NOT NULL CHECK (job_kind IN ('recurring_post_due', 'nightly_autopilot')),
    holder_id text,
    leased_until timestamptz,
    last_run_date date,
    last_started_at timestamptz,
    last_finished_at timestamptz,
    last_status text CHECK (last_status IS NULL OR last_status IN ('succeeded', 'skipped', 'failed')),
    last_error text CHECK (last_error IS NULL OR length(last_error) <= 1000),
    consecutive_failures integer NOT NULL DEFAULT 0 CHECK (consecutive_failures >= 0),
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    PRIMARY KEY (company_id, job_kind)
);

CREATE INDEX scheduler_job_leases_kind_date
    ON scheduler_job_leases (job_kind, last_run_date);

SELECT visibooks_enable_rls('scheduler_job_leases');

CREATE POLICY scheduler_job_leases_worker_lookup ON scheduler_job_leases
    FOR SELECT
    USING (
        current_setting('visibooks.scheduler_worker', true) = '1'
    );

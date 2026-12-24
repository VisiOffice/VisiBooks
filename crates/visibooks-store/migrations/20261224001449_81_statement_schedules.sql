-- Issue #81: Scheduled customer statements and run history.
--
-- 1. `statement_schedules`: per-company recurring customer statement schedules
--    (weekly `day_of_week` 0-6, or monthly `day_of_month` 1-28 or `day_of_month_last`
--    for the last calendar day of each month). Uses the company's explicit
--    `companies.base_currency` at read and run time.
-- 2. `statement_schedule_runs`: durable run history with sent/skipped counts,
--    skipped item details, errors, and `skipped_daily_cap` status (where the
--    schedule's `next_run_on` is NOT advanced).
-- 3. Narrow SELECT-only RLS policy `statement_schedules_due_worker_lookup` for
--    the background daily scheduler to discover companies with due active
--    schedules without lifting tenant isolation on reads/writes.

CREATE TABLE statement_schedules (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    name text NOT NULL CHECK (length(btrim(name)) BETWEEN 1 AND 200),
    status text NOT NULL CHECK (status IN ('active', 'paused')),
    frequency text NOT NULL CHECK (frequency IN ('weekly', 'monthly')),
    day_of_week smallint CHECK (day_of_week IS NULL OR day_of_week BETWEEN 0 AND 6),
    day_of_month smallint CHECK (day_of_month IS NULL OR day_of_month BETWEEN 1 AND 28),
    day_of_month_last boolean NOT NULL DEFAULT false,
    start_on date NOT NULL,
    lookback_days integer NOT NULL DEFAULT 30 CHECK (lookback_days BETWEEN 1 AND 365),
    subject_template text NOT NULL CHECK (length(btrim(subject_template)) BETWEEN 1 AND 500),
    body_template text NOT NULL CHECK (length(btrim(body_template)) BETWEEN 1 AND 20000),
    cc_emails text[] NOT NULL DEFAULT '{}',
    excluded_contact_ids uuid[] NOT NULL DEFAULT '{}',
    next_run_on date,
    last_run_at timestamptz,
    created_by_person_id uuid REFERENCES people(id) ON DELETE SET NULL,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,
    CONSTRAINT statement_schedules_frequency_day_check CHECK (
        (frequency = 'weekly' AND day_of_week IS NOT NULL AND day_of_month IS NULL AND NOT day_of_month_last)
        OR
        (frequency = 'monthly' AND day_of_week IS NULL AND (
            (day_of_month IS NOT NULL AND NOT day_of_month_last)
            OR
            (day_of_month IS NULL AND day_of_month_last)
        ))
    ),
    CONSTRAINT statement_schedules_paused_next_run_check CHECK (
        status <> 'paused' OR next_run_on IS NULL
    )
);

CREATE INDEX statement_schedules_company_created
    ON statement_schedules (company_id, created_at DESC, id DESC);

CREATE INDEX statement_schedules_due_active
    ON statement_schedules (next_run_on, company_id, id)
    WHERE status = 'active' AND next_run_on IS NOT NULL;

SELECT visibooks_enable_rls('statement_schedules');

CREATE POLICY statement_schedules_due_worker_lookup ON statement_schedules
    FOR SELECT
    USING (
        current_setting('visibooks.statement_schedule_worker', true) = '1'
        AND status = 'active'
        AND next_run_on IS NOT NULL
    );

CREATE TABLE statement_schedule_runs (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    schedule_id uuid REFERENCES statement_schedules(id) ON DELETE SET NULL,
    schedule_name text NOT NULL,
    run_key text NOT NULL CHECK (length(btrim(run_key)) BETWEEN 1 AND 200),
    run_on date NOT NULL,
    from_date date NOT NULL,
    to_date date NOT NULL,
    currency text NOT NULL CHECK (currency ~ '^[A-Z]{3}$'),
    status text NOT NULL CHECK (status IN ('completed', 'skipped_daily_cap', 'failed')),
    sent_count integer NOT NULL DEFAULT 0 CHECK (sent_count >= 0),
    skipped_count integer NOT NULL DEFAULT 0 CHECK (skipped_count >= 0),
    skipped jsonb NOT NULL DEFAULT '[]'::jsonb,
    error text,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL
);

CREATE INDEX statement_schedule_runs_company_created
    ON statement_schedule_runs (company_id, created_at DESC, id DESC);

CREATE INDEX statement_schedule_runs_schedule_created
    ON statement_schedule_runs (company_id, schedule_id, created_at DESC, id DESC);

CREATE INDEX statement_schedule_runs_run_key
    ON statement_schedule_runs (company_id, run_key);

SELECT visibooks_enable_rls('statement_schedule_runs');

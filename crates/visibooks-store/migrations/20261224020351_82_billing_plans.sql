-- Issue #82: Billing plans, billing plan segments, and scheduled invoices.
--
-- All three tables are company-scoped and protected by forced RLS.
--
-- 1. `billing_plans`:
--    - Recurring customer billing definitions with contact, currency, optional
--      revenue account, status (`active`, `paused`, `terminated`), effective
--      date window, due terms (`net_terms` with `net_terms_days >= 0`, or
--      `day_of_month` with `due_day_of_month` 1..=31), rolling horizon
--      (`schedule_horizon_months` 1..=60, default 3), and automation flags
--      (`auto_post_due_invoices`, `auto_send_posted_invoices`).
--    - Narrow SELECT-only RLS policy `billing_plans_worker_lookup` allows the
--      background billing worker to discover companies with active open-ended
--      or auto-post plans without lifting tenant isolation broadly.
-- 2. `billing_plan_segments`:
--    - Individual line items / rent steps on a billing plan with frequency
--      (`monthly`, `quarterly`, `annually`, `weekly`), `billing_day` 1..=28,
--      `status` (`active`, `inactive`), and exact integer escalation settings
--      (`escalation_percentage_ppm` stores ten-thousandths of a percent:
--      1% = 10_000, matching Rails decimal(8, 4) with zero floats).
-- 3. `scheduled_invoices`:
--    - One scheduled occurrence per `(billing_plan_segment_id, scheduled_date)`.
--    - Statuses: `pending`, `posted`, `skipped`, `skipped_while_paused` (set on
--      plan resume for past-due pending rows so resuming never bursts invoices),
--      and `failed` (with `failure_reason` when posting fails cleanly without
--      leaving a dangling draft invoice).
--    - Narrow SELECT-only RLS policy `scheduled_invoices_worker_lookup` allows
--      the background worker to discover companies with due pending rows on
--      active auto-post plans.

CREATE TABLE billing_plans (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    contact_id uuid NOT NULL,
    name text NOT NULL CHECK (length(btrim(name)) BETWEEN 1 AND 200),
    description text CHECK (description IS NULL OR length(description) <= 10000),
    status text NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'paused', 'terminated')),
    effective_start date NOT NULL,
    effective_end date,
    currency text NOT NULL DEFAULT 'USD' CHECK (currency ~ '^[A-Z]{3}$'),
    revenue_account_id uuid,
    due_mode text NOT NULL DEFAULT 'net_terms' CHECK (due_mode IN ('net_terms', 'day_of_month')),
    net_terms_days integer NOT NULL DEFAULT 30 CHECK (net_terms_days >= 0),
    due_day_of_month smallint CHECK (due_day_of_month IS NULL OR due_day_of_month BETWEEN 1 AND 31),
    schedule_horizon_months smallint NOT NULL DEFAULT 3 CHECK (schedule_horizon_months BETWEEN 1 AND 60),
    auto_post_due_invoices boolean NOT NULL DEFAULT false,
    auto_send_posted_invoices boolean NOT NULL DEFAULT false,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT billing_plans_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT billing_plans_contact_fk FOREIGN KEY (company_id, contact_id)
        REFERENCES contacts (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT billing_plans_revenue_account_fk FOREIGN KEY (company_id, revenue_account_id)
        REFERENCES accounts (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT billing_plans_effective_dates_check CHECK (
        effective_end IS NULL OR effective_end >= effective_start
    ),
    CONSTRAINT billing_plans_due_terms_check CHECK (
        (due_mode = 'net_terms' AND due_day_of_month IS NULL)
        OR
        (due_mode = 'day_of_month' AND due_day_of_month IS NOT NULL)
    )
);

CREATE INDEX billing_plans_company_created
    ON billing_plans (company_id, created_at DESC, id DESC);

CREATE INDEX billing_plans_company_status
    ON billing_plans (company_id, status, id);

CREATE INDEX billing_plans_company_contact
    ON billing_plans (company_id, contact_id);

CREATE INDEX billing_plans_company_revenue_account
    ON billing_plans (company_id, revenue_account_id)
    WHERE revenue_account_id IS NOT NULL;

CREATE INDEX billing_plans_worker_active_open
    ON billing_plans (company_id, id)
    WHERE status = 'active' AND effective_end IS NULL;

CREATE INDEX billing_plans_worker_auto_post
    ON billing_plans (company_id, id)
    WHERE status = 'active' AND auto_post_due_invoices = true;

SELECT visibooks_enable_rls('billing_plans');

CREATE POLICY billing_plans_worker_lookup ON billing_plans
    FOR SELECT
    USING (
        current_setting('visibooks.billing_plan_worker', true) = '1'
        AND status = 'active'
    );

CREATE TABLE billing_plan_segments (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    billing_plan_id uuid NOT NULL,
    position integer NOT NULL CHECK (position > 0),
    line_description text NOT NULL CHECK (length(btrim(line_description)) BETWEEN 1 AND 2000),
    amount_cents bigint NOT NULL CHECK (amount_cents > 0),
    frequency text NOT NULL DEFAULT 'monthly' CHECK (
        frequency IN ('monthly', 'quarterly', 'annually', 'weekly')
    ),
    start_date date NOT NULL,
    end_date date,
    billing_day smallint NOT NULL DEFAULT 1 CHECK (billing_day BETWEEN 1 AND 28),
    status text NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'inactive')),
    escalation_type text NOT NULL DEFAULT 'none' CHECK (
        escalation_type IN ('none', 'fixed_amount', 'percentage')
    ),
    escalation_amount_cents bigint NOT NULL DEFAULT 0 CHECK (escalation_amount_cents >= 0),
    escalation_percentage_ppm integer NOT NULL DEFAULT 0 CHECK (
        escalation_percentage_ppm BETWEEN 0 AND 99999999
    ),
    escalation_interval_months integer NOT NULL DEFAULT 12 CHECK (escalation_interval_months >= 1),
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT billing_plan_segments_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT billing_plan_segments_plan_fk FOREIGN KEY (company_id, billing_plan_id)
        REFERENCES billing_plans (company_id, id)
        ON DELETE CASCADE,
    CONSTRAINT billing_plan_segments_dates_check CHECK (
        end_date IS NULL OR end_date >= start_date
    )
);

CREATE INDEX billing_plan_segments_plan_position
    ON billing_plan_segments (company_id, billing_plan_id, position, id);

SELECT visibooks_enable_rls('billing_plan_segments');

CREATE TABLE scheduled_invoices (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    billing_plan_id uuid NOT NULL,
    billing_plan_segment_id uuid NOT NULL,
    invoice_id uuid,
    status text NOT NULL DEFAULT 'pending' CHECK (
        status IN ('pending', 'posted', 'skipped', 'skipped_while_paused', 'failed')
    ),
    scheduled_date date NOT NULL,
    amount_cents bigint NOT NULL CHECK (amount_cents > 0),
    line_description text NOT NULL CHECK (length(btrim(line_description)) BETWEEN 1 AND 2000),
    failure_reason text CHECK (failure_reason IS NULL OR length(failure_reason) <= 1000),
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT scheduled_invoices_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT scheduled_invoices_plan_fk FOREIGN KEY (company_id, billing_plan_id)
        REFERENCES billing_plans (company_id, id)
        ON DELETE CASCADE,
    CONSTRAINT scheduled_invoices_segment_fk FOREIGN KEY (company_id, billing_plan_segment_id)
        REFERENCES billing_plan_segments (company_id, id)
        ON DELETE CASCADE,
    CONSTRAINT scheduled_invoices_invoice_fk FOREIGN KEY (company_id, invoice_id)
        REFERENCES invoices (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT scheduled_invoices_segment_date_unique UNIQUE (company_id, billing_plan_segment_id, scheduled_date)
);

CREATE INDEX scheduled_invoices_plan_date
    ON scheduled_invoices (company_id, billing_plan_id, scheduled_date, id);

CREATE INDEX scheduled_invoices_due_pending
    ON scheduled_invoices (company_id, scheduled_date, id)
    WHERE status = 'pending';

CREATE INDEX scheduled_invoices_invoice
    ON scheduled_invoices (company_id, invoice_id)
    WHERE invoice_id IS NOT NULL;

SELECT visibooks_enable_rls('scheduled_invoices');

CREATE POLICY scheduled_invoices_worker_lookup ON scheduled_invoices
    FOR SELECT
    USING (
        current_setting('visibooks.billing_plan_worker', true) = '1'
        AND status = 'pending'
    );

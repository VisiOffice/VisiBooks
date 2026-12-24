-- Issue #79: Invoice reminders — reminder policies, reminder steps, and
-- scheduled invoice reminders.
--
-- All three tables are company-scoped and protected by forced RLS.
--
-- 1. `reminder_policies`:
--    - At most one default policy per company via a partial unique index
--      (`WHERE is_default = true`).
-- 2. `reminder_steps`:
--    - Unique `(company_id, reminder_policy_id, position)` (deferrable so
--      updating/reordering steps in one transaction works cleanly).
--    - `offset_days` is relative to the invoice due date (negative = before).
--    - `severity`: friendly, firm, urgent, final_notice.
-- 3. `invoice_reminders`:
--    - Unique `(company_id, invoice_id, reminder_step_id)`.
--    - `reminder_step_id` uses `ON DELETE RESTRICT` so steps with scheduled
--      or sent reminder history cannot be silently destroyed.
--    - Narrow SELECT-only RLS policy `invoice_reminders_due_worker_lookup`
--      allows the background daily ticker to discover companies with due
--      pending reminders without disabling RLS broadly.
-- 4. `invoices.reminder_policy_id`:
--    - Adds the composite same-company FK `(company_id, reminder_policy_id)`
--      reserved in `20261216215833_70_invoices.sql` with `ON DELETE RESTRICT`
--      so policies assigned to invoices cannot be deleted.

CREATE TABLE reminder_policies (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    name text NOT NULL CHECK (length(btrim(name)) BETWEEN 1 AND 200),
    is_default boolean NOT NULL DEFAULT false,
    active boolean NOT NULL DEFAULT true,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT reminder_policies_company_id_unique UNIQUE (company_id, id)
);

CREATE UNIQUE INDEX reminder_policies_company_default_unique
    ON reminder_policies (company_id)
    WHERE is_default = true;

CREATE INDEX reminder_policies_company_created
    ON reminder_policies (company_id, created_at DESC, id DESC);

SELECT visibooks_enable_rls('reminder_policies');

CREATE TABLE reminder_steps (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    reminder_policy_id uuid NOT NULL,
    position integer NOT NULL CHECK (position >= 0),
    offset_days integer NOT NULL,
    severity text NOT NULL DEFAULT 'friendly' CHECK (
        severity IN ('friendly', 'firm', 'urgent', 'final_notice')
    ),
    subject_template text NOT NULL CHECK (length(btrim(subject_template)) BETWEEN 1 AND 500),
    body_template text CHECK (body_template IS NULL OR length(body_template) <= 10000),
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT reminder_steps_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT reminder_steps_policy_fk FOREIGN KEY (company_id, reminder_policy_id)
        REFERENCES reminder_policies (company_id, id)
        ON DELETE CASCADE,
    CONSTRAINT reminder_steps_policy_position_unique UNIQUE (company_id, reminder_policy_id, position)
        DEFERRABLE INITIALLY DEFERRED
);

CREATE INDEX reminder_steps_policy
    ON reminder_steps (company_id, reminder_policy_id, position, id);

SELECT visibooks_enable_rls('reminder_steps');

CREATE TABLE invoice_reminders (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    invoice_id uuid NOT NULL,
    reminder_step_id uuid NOT NULL,
    scheduled_date date NOT NULL,
    status text NOT NULL DEFAULT 'pending' CHECK (
        status IN ('pending', 'sent', 'skipped', 'suppressed')
    ),
    sent_at timestamptz,
    suppression_reason text CHECK (
        suppression_reason IS NULL OR length(btrim(suppression_reason)) BETWEEN 1 AND 200
    ),
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT invoice_reminders_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT invoice_reminders_invoice_fk FOREIGN KEY (company_id, invoice_id)
        REFERENCES invoices (company_id, id)
        ON DELETE CASCADE,
    CONSTRAINT invoice_reminders_step_fk FOREIGN KEY (company_id, reminder_step_id)
        REFERENCES reminder_steps (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT invoice_reminders_invoice_step_unique UNIQUE (company_id, invoice_id, reminder_step_id)
);

CREATE INDEX invoice_reminders_invoice
    ON invoice_reminders (company_id, invoice_id, scheduled_date, id);

CREATE INDEX invoice_reminders_due
    ON invoice_reminders (company_id, scheduled_date, id)
    WHERE status = 'pending';

CREATE INDEX invoice_reminders_step
    ON invoice_reminders (company_id, reminder_step_id);

SELECT visibooks_enable_rls('invoice_reminders');

CREATE POLICY invoice_reminders_due_worker_lookup ON invoice_reminders
    FOR SELECT
    USING (
        current_setting('visibooks.reminder_worker', true) = '1'
        AND status = 'pending'
    );

-- Wire the composite FK on invoices.reminder_policy_id reserved in #70.
ALTER TABLE invoices
    ADD CONSTRAINT invoices_reminder_policy_fk FOREIGN KEY (company_id, reminder_policy_id)
        REFERENCES reminder_policies (company_id, id)
        ON DELETE RESTRICT;

CREATE INDEX invoices_company_reminder_policy
    ON invoices (company_id, reminder_policy_id)
    WHERE reminder_policy_id IS NOT NULL;

-- Issue #115: Loans and amortization schedule periods.
--
-- Company-scoped with forced row-level security. Every account FK includes
-- `company_id` so cross-company account references are impossible at the
-- database level.

CREATE TABLE loans (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    name text NOT NULL CHECK (length(trim(name)) BETWEEN 1 AND 200),
    lender_name text CHECK (lender_name IS NULL OR length(trim(lender_name)) BETWEEN 1 AND 200),
    direction text NOT NULL DEFAULT 'borrowed' CHECK (direction IN ('borrowed', 'lent')),
    status text NOT NULL DEFAULT 'draft' CHECK (status IN ('draft', 'active', 'closed')),
    day_count_convention text NOT NULL DEFAULT 'thirty_360'
        CHECK (day_count_convention IN ('thirty_360', 'actual_365', 'actual_360')),
    principal_cents bigint NOT NULL CHECK (principal_cents > 0),
    annual_rate_millipercent integer NOT NULL CHECK (annual_rate_millipercent > 0),
    term_months integer CHECK (
        (payment_override_cents IS NOT NULL AND (term_months IS NULL OR term_months >= 0))
        OR (payment_override_cents IS NULL AND term_months IS NOT NULL AND term_months > 0)
    ),
    interest_only_months integer NOT NULL DEFAULT 0 CHECK (interest_only_months >= 0),
    amortization_months integer CHECK (amortization_months IS NULL OR amortization_months > 0),
    origination_date date NOT NULL,
    first_payment_date date NOT NULL,
    payment_cents bigint CHECK (payment_cents IS NULL OR payment_cents > 0),
    original_amount_cents bigint CHECK (original_amount_cents IS NULL OR original_amount_cents >= 0),
    stub_interest_cents bigint CHECK (stub_interest_cents IS NULL OR stub_interest_cents >= 0),
    stub_interest_date date,
    payment_override_cents bigint CHECK (payment_override_cents IS NULL OR payment_override_cents > 0),
    checkpoint_date date,
    monthly_escrow_cents bigint CHECK (monthly_escrow_cents IS NULL OR monthly_escrow_cents > 0),
    escrow_checkpoint_cents bigint CHECK (escrow_checkpoint_cents IS NULL OR escrow_checkpoint_cents >= 0),
    liability_account_id uuid NOT NULL,
    interest_account_id uuid NOT NULL,
    cash_account_id uuid NOT NULL,
    escrow_account_id uuid,
    notes text CHECK (notes IS NULL OR length(notes) <= 5000),
    activated_at timestamptz,
    schedule_generated_at timestamptz,
    schedule_version integer NOT NULL DEFAULT 0 CHECK (schedule_version >= 0),
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT loans_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT loans_first_payment_after_origination CHECK (first_payment_date > origination_date),
    CONSTRAINT loans_stub_date_required CHECK (
        stub_interest_cents IS NULL OR stub_interest_cents = 0 OR stub_interest_date IS NOT NULL
    ),
    CONSTRAINT loans_checkpoint_date_required CHECK (
        payment_override_cents IS NULL OR checkpoint_date IS NOT NULL
    ),
    CONSTRAINT loans_escrow_account_required CHECK (
        monthly_escrow_cents IS NULL OR escrow_account_id IS NOT NULL
    ),
    CONSTRAINT loans_lent_no_escrow CHECK (
        direction <> 'lent' OR (
            monthly_escrow_cents IS NULL
            AND escrow_account_id IS NULL
            AND (escrow_checkpoint_cents IS NULL OR escrow_checkpoint_cents = 0)
        )
    ),
    CONSTRAINT loans_override_no_io_or_amort CHECK (
        payment_override_cents IS NULL OR (
            interest_only_months = 0 AND amortization_months IS NULL
        )
    ),
    CONSTRAINT loans_io_and_amort_fit_term CHECK (
        payment_override_cents IS NOT NULL
        OR (
            interest_only_months < term_months
            AND (amortization_months IS NULL OR amortization_months >= term_months - interest_only_months)
        )
    ),
    CONSTRAINT loans_liability_account_fk FOREIGN KEY (company_id, liability_account_id)
        REFERENCES accounts (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT loans_interest_account_fk FOREIGN KEY (company_id, interest_account_id)
        REFERENCES accounts (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT loans_cash_account_fk FOREIGN KEY (company_id, cash_account_id)
        REFERENCES accounts (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT loans_escrow_account_fk FOREIGN KEY (company_id, escrow_account_id)
        REFERENCES accounts (company_id, id) ON DELETE RESTRICT
);

CREATE INDEX loans_company_status
    ON loans (company_id, status, created_at DESC, id DESC);

CREATE INDEX loans_company_liability_account
    ON loans (company_id, liability_account_id);

CREATE INDEX loans_company_cash_account
    ON loans (company_id, cash_account_id);

CREATE TABLE loan_schedule_periods (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    loan_id uuid NOT NULL,
    period_number integer NOT NULL,
    due_date date NOT NULL,
    beginning_balance_cents bigint NOT NULL,
    payment_cents bigint NOT NULL,
    interest_cents bigint NOT NULL,
    principal_cents bigint NOT NULL,
    ending_balance_cents bigint NOT NULL,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT loan_schedule_periods_loan_fk FOREIGN KEY (company_id, loan_id)
        REFERENCES loans (company_id, id) ON DELETE CASCADE,
    CONSTRAINT loan_schedule_periods_loan_period_unique UNIQUE (loan_id, period_number)
);

CREATE INDEX loan_schedule_periods_company_loan
    ON loan_schedule_periods (company_id, loan_id, period_number);

SELECT visibooks_enable_rls('loans');
SELECT visibooks_enable_rls('loan_schedule_periods');

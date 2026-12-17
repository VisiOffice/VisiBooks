-- Issue #116: Loan payments and escrow changes.
--
-- Company-scoped tables with forced row-level security. Every cross-table FK
-- includes `company_id` so cross-company references are impossible at the
-- database level.
--
-- Key invariants enforced in Postgres:
-- - At most one active loan payment per `(loan_id, period_number)` via partial
--   unique index; principal-only paydowns have `period_number IS NULL` and must
--   be 100% `extra_principal_cents`.
-- - An escrow change referenced by a recorded loan payment cannot be deleted
--   (`ON DELETE RESTRICT` + domain check for historical/imported payments).

CREATE TABLE escrow_changes (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    loan_id uuid NOT NULL,
    effective_date date NOT NULL,
    monthly_escrow_cents bigint NOT NULL CHECK (monthly_escrow_cents > 0),
    notes text CHECK (notes IS NULL OR length(notes) <= 5000),
    filename text CHECK (filename IS NULL OR length(filename) BETWEEN 1 AND 255),
    sha256 text CHECK (sha256 IS NULL OR sha256 ~ '^[0-9a-f]{64}$'),
    blob_key text UNIQUE CHECK (blob_key IS NULL OR length(blob_key) > 0),
    file_size_bytes bigint CHECK (
        file_size_bytes IS NULL OR (file_size_bytes > 0 AND file_size_bytes <= 20971520)
    ),
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT escrow_changes_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT escrow_changes_loan_fk FOREIGN KEY (company_id, loan_id)
        REFERENCES loans (company_id, id) ON DELETE CASCADE,
    CONSTRAINT escrow_changes_pdf_requires_sha256 CHECK (
        blob_key IS NULL OR sha256 IS NOT NULL
    )
);

CREATE INDEX escrow_changes_company_loan_date
    ON escrow_changes (company_id, loan_id, effective_date ASC, created_at ASC, id ASC);

CREATE TABLE loan_payments (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    loan_id uuid NOT NULL,
    period_number integer,
    payment_date date NOT NULL,
    interest_cents bigint NOT NULL CHECK (interest_cents >= 0),
    principal_cents bigint NOT NULL CHECK (principal_cents >= 0),
    extra_principal_cents bigint NOT NULL DEFAULT 0 CHECK (extra_principal_cents >= 0),
    escrow_cents bigint NOT NULL DEFAULT 0 CHECK (escrow_cents >= 0),
    total_cents bigint NOT NULL CHECK (total_cents > 0),
    journal_entry_id uuid,
    imported_transaction_id uuid,
    escrow_change_id uuid,
    lifecycle_status text NOT NULL DEFAULT 'active'
        CHECK (lifecycle_status IN ('active', 'reversed', 'voided')),
    created_by_kind text CHECK (created_by_kind IS NULL OR created_by_kind IN ('person', 'agent', 'system')),
    created_by_id uuid,
    ended_by_kind text CHECK (ended_by_kind IS NULL OR ended_by_kind IN ('person', 'agent', 'system')),
    ended_by_id uuid,
    ended_at timestamptz,
    end_reason text CHECK (end_reason IS NULL OR length(end_reason) <= 500),
    mutation_decision_id uuid,
    evidence jsonb NOT NULL DEFAULT '{}'::jsonb,
    notes text CHECK (notes IS NULL OR length(notes) <= 5000),
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT loan_payments_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT loan_payments_loan_fk FOREIGN KEY (company_id, loan_id)
        REFERENCES loans (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT loan_payments_journal_entry_fk FOREIGN KEY (company_id, journal_entry_id)
        REFERENCES journal_entries (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT loan_payments_imported_transaction_fk FOREIGN KEY (company_id, imported_transaction_id)
        REFERENCES imported_transactions (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT loan_payments_escrow_change_fk FOREIGN KEY (company_id, escrow_change_id)
        REFERENCES escrow_changes (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT loan_payments_mutation_decision_fk FOREIGN KEY (company_id, mutation_decision_id)
        REFERENCES mutation_decisions (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT loan_payments_total_matches_split CHECK (
        interest_cents + principal_cents + extra_principal_cents + escrow_cents = total_cents
    ),
    CONSTRAINT loan_payments_principal_only_all_principal CHECK (
        period_number IS NOT NULL OR (
            interest_cents = 0
            AND principal_cents = 0
            AND escrow_cents = 0
            AND extra_principal_cents > 0
            AND extra_principal_cents = total_cents
        )
    ),
    CONSTRAINT loan_payments_lifecycle_ended_consistency CHECK (
        (lifecycle_status = 'active' AND ended_at IS NULL)
        OR (lifecycle_status IN ('reversed', 'voided') AND ended_at IS NOT NULL)
    ),
    CONSTRAINT loan_payments_created_by_consistency CHECK (
        created_by_id IS NULL OR created_by_kind IN ('person', 'agent')
    ),
    CONSTRAINT loan_payments_ended_by_consistency CHECK (
        ended_by_id IS NULL OR ended_by_kind IN ('person', 'agent')
    )
);

CREATE UNIQUE INDEX loan_payments_one_active_per_period
    ON loan_payments (loan_id, period_number)
    WHERE lifecycle_status = 'active' AND period_number IS NOT NULL;

CREATE INDEX loan_payments_company_loan_lifecycle
    ON loan_payments (company_id, loan_id, lifecycle_status, payment_date DESC, id DESC);

CREATE INDEX loan_payments_company_journal_entry
    ON loan_payments (company_id, journal_entry_id)
    WHERE journal_entry_id IS NOT NULL;

CREATE INDEX loan_payments_company_escrow_change
    ON loan_payments (company_id, escrow_change_id)
    WHERE escrow_change_id IS NOT NULL;

SELECT visibooks_enable_rls('escrow_changes');
SELECT visibooks_enable_rls('loan_payments');

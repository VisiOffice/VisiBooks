-- Issue #74: Customer payments, payment applications, and payment clearing
-- account setting.
--
-- 1. `company_settings.payment_clearing_account_id`: optional company-level
--    clearing account for payments received into clearing (falls back to an
--    active asset named "Undeposited%", else auto-creates "Undeposited Funds").
-- 2. `payments`: company-scoped, forced RLS. `receipt_mode` (`bank_deposit` vs
--    `clearing`) is an intrinsic property of the payment deciding whether
--    applying posts a GL entry (Dr clearing net of fee / Dr fee / Cr A/R) or
--    leaves A/R relief to the bank deposit. `originated_from` replaces legacy
--    prefix-based webhook echo guards with a generic source identifier.
--    SEAM(#75): refund statuses (`refunded`, `partially_refunded`) and
--    `refunded_cents` land with customer refunds (#75).
-- 3. `payment_applications`: company-scoped, forced RLS, append-only lifecycle
--    table (never deleted; voiding stamps actor, time, and reason). Carries
--    `applied_on` accounting DATE for cash-basis reporting (#39).

ALTER TABLE company_settings
    ADD COLUMN payment_clearing_account_id uuid,
    ADD CONSTRAINT company_settings_payment_clearing_account_fk
        FOREIGN KEY (company_id, payment_clearing_account_id)
        REFERENCES accounts (company_id, id)
        ON DELETE RESTRICT;

CREATE TABLE payments (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    contact_id uuid NOT NULL,
    received_at timestamptz NOT NULL,
    amount_cents bigint NOT NULL CHECK (amount_cents > 0),
    currency text NOT NULL DEFAULT 'USD' CHECK (currency ~ '^[A-Z]{3}$'),
    method text NOT NULL DEFAULT 'other'
        CHECK (method IN ('cash', 'check', 'ach', 'wire', 'card', 'other')),
    -- SEAM(#75): refund states (`refunded`, `partially_refunded`) and
    -- `refunded_cents` land in issue #75.
    status text NOT NULL DEFAULT 'confirmed'
        CHECK (status IN ('pending', 'confirmed', 'void')),
    receipt_mode text NOT NULL DEFAULT 'bank_deposit'
        CHECK (receipt_mode IN ('bank_deposit', 'clearing')),
    payment_reference text
        CHECK (payment_reference IS NULL OR length(btrim(payment_reference)) BETWEEN 1 AND 200),
    notes text CHECK (notes IS NULL OR length(notes) <= 10000),
    gross_amount_cents bigint CHECK (gross_amount_cents IS NULL OR gross_amount_cents > 0),
    fee_cents bigint NOT NULL DEFAULT 0 CHECK (fee_cents >= 0 AND fee_cents <= amount_cents),
    fee_account_id uuid,
    fee_description text
        CHECK (fee_description IS NULL OR length(btrim(fee_description)) BETWEEN 1 AND 200),
    processor text CHECK (processor IS NULL OR length(btrim(processor)) BETWEEN 1 AND 100),
    processor_id text CHECK (processor_id IS NULL OR length(btrim(processor_id)) BETWEEN 1 AND 200),
    journal_entry_id uuid,
    reversal_entry_id uuid,
    gl_status text CHECK (gl_status IS NULL OR gl_status IN ('posted', 'failed', 'reversed')),
    gl_error text CHECK (gl_error IS NULL OR length(gl_error) <= 1000),
    originated_from text
        CHECK (originated_from IS NULL OR length(btrim(originated_from)) BETWEEN 1 AND 100),
    external_source text
        CHECK (external_source IS NULL OR length(btrim(external_source)) BETWEEN 1 AND 200),
    external_id text
        CHECK (external_id IS NULL OR length(btrim(external_id)) BETWEEN 1 AND 200),
    external_created_at timestamptz,
    external_updated_at timestamptz,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT payments_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT payments_contact_fk FOREIGN KEY (company_id, contact_id)
        REFERENCES contacts (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT payments_fee_account_fk FOREIGN KEY (company_id, fee_account_id)
        REFERENCES accounts (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT payments_journal_entry_fk FOREIGN KEY (company_id, journal_entry_id)
        REFERENCES journal_entries (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT payments_reversal_entry_fk FOREIGN KEY (company_id, reversal_entry_id)
        REFERENCES journal_entries (company_id, id)
        ON DELETE RESTRICT
);

CREATE UNIQUE INDEX payments_company_external_source_id_unique
    ON payments (company_id, external_source, external_id)
    WHERE external_id IS NOT NULL AND external_source IS NOT NULL;

CREATE UNIQUE INDEX payments_company_external_id_no_source_unique
    ON payments (company_id, external_id)
    WHERE external_id IS NOT NULL AND external_source IS NULL;

CREATE INDEX payments_company_received_at
    ON payments (company_id, received_at DESC, created_at DESC, id DESC);

CREATE INDEX payments_company_contact
    ON payments (company_id, contact_id);

CREATE INDEX payments_company_journal_entry
    ON payments (company_id, journal_entry_id)
    WHERE journal_entry_id IS NOT NULL;

CREATE INDEX payments_company_gl_failed
    ON payments (company_id, created_at)
    WHERE gl_status = 'failed';

SELECT visibooks_enable_rls('payments');

CREATE TABLE payment_applications (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    payment_id uuid NOT NULL,
    invoice_id uuid NOT NULL,
    amount_cents bigint NOT NULL CHECK (amount_cents > 0),
    applied_on date NOT NULL,
    status text NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'voided')),
    created_by_kind text
        CHECK (created_by_kind IS NULL OR created_by_kind IN ('person', 'agent', 'system')),
    created_by_id uuid,
    voided_at timestamptz,
    voided_by_kind text
        CHECK (voided_by_kind IS NULL OR voided_by_kind IN ('person', 'agent', 'system')),
    voided_by_id uuid,
    void_reason text
        CHECK (void_reason IS NULL OR length(btrim(void_reason)) BETWEEN 1 AND 200),
    mutation_decision_id uuid,
    evidence jsonb NOT NULL DEFAULT '{}'::jsonb,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT payment_applications_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT payment_applications_payment_fk FOREIGN KEY (company_id, payment_id)
        REFERENCES payments (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT payment_applications_invoice_fk FOREIGN KEY (company_id, invoice_id)
        REFERENCES invoices (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT payment_applications_mutation_decision_fk FOREIGN KEY (company_id, mutation_decision_id)
        REFERENCES mutation_decisions (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT payment_applications_created_by_consistency CHECK (
        created_by_id IS NULL OR created_by_kind IN ('person', 'agent')
    ),
    CONSTRAINT payment_applications_voided_by_consistency CHECK (
        voided_by_id IS NULL OR voided_by_kind IN ('person', 'agent')
    ),
    CONSTRAINT payment_applications_lifecycle_consistency CHECK (
        (
            status = 'active'
            AND voided_at IS NULL
            AND voided_by_kind IS NULL
            AND voided_by_id IS NULL
            AND void_reason IS NULL
        )
        OR (
            status = 'voided'
            AND voided_at IS NOT NULL
            AND void_reason IS NOT NULL
            AND length(btrim(void_reason)) > 0
        )
    )
);

CREATE UNIQUE INDEX payment_applications_active_payment_invoice
    ON payment_applications (company_id, payment_id, invoice_id)
    WHERE status = 'active';

CREATE INDEX payment_applications_company_payment
    ON payment_applications (company_id, payment_id);

CREATE INDEX payment_applications_company_invoice
    ON payment_applications (company_id, invoice_id);

CREATE INDEX payment_applications_company_applied_on_active
    ON payment_applications (company_id, applied_on, id)
    WHERE status = 'active';

CREATE INDEX payment_applications_company_mutation_decision
    ON payment_applications (company_id, mutation_decision_id)
    WHERE mutation_decision_id IS NOT NULL;

SELECT visibooks_enable_rls('payment_applications');

-- Payment applications are append-only lifecycle rows: never deleted,
-- immutable fields never change, and only active -> voided transitions are
-- permitted.
CREATE FUNCTION payment_applications_guard_append_only() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        RAISE EXCEPTION 'payment_applications rows cannot be deleted; void them instead'
            USING ERRCODE = 'check_violation',
                  CONSTRAINT = 'payment_applications_never_deleted';
    END IF;

    IF NEW.id IS DISTINCT FROM OLD.id
        OR NEW.company_id IS DISTINCT FROM OLD.company_id
        OR NEW.payment_id IS DISTINCT FROM OLD.payment_id
        OR NEW.invoice_id IS DISTINCT FROM OLD.invoice_id
        OR NEW.amount_cents IS DISTINCT FROM OLD.amount_cents
        OR NEW.applied_on IS DISTINCT FROM OLD.applied_on
        OR NEW.created_by_kind IS DISTINCT FROM OLD.created_by_kind
        OR NEW.created_by_id IS DISTINCT FROM OLD.created_by_id
        OR NEW.mutation_decision_id IS DISTINCT FROM OLD.mutation_decision_id
        OR NEW.evidence IS DISTINCT FROM OLD.evidence
        OR NEW.created_at IS DISTINCT FROM OLD.created_at
    THEN
        RAISE EXCEPTION 'immutable fields on payment_applications cannot be modified'
            USING ERRCODE = 'check_violation',
                  CONSTRAINT = 'payment_applications_immutable_fields';
    END IF;

    IF OLD.status = 'voided' THEN
        RAISE EXCEPTION 'voided payment_applications cannot be modified'
            USING ERRCODE = 'check_violation',
                  CONSTRAINT = 'payment_applications_immutable_when_voided';
    END IF;

    IF NEW.status <> 'voided' THEN
        RAISE EXCEPTION 'payment_applications may only transition from active to voided'
            USING ERRCODE = 'check_violation',
                  CONSTRAINT = 'payment_applications_invalid_transition';
    END IF;

    RETURN NEW;
END $$;

CREATE TRIGGER payment_applications_guard_append_only_trigger
    BEFORE UPDATE OR DELETE ON payment_applications
    FOR EACH ROW
    EXECUTE FUNCTION payment_applications_guard_append_only();

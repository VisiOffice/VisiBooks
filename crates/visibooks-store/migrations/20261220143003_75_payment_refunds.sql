-- Issue #75: Customer payment refunds (`payment_refunds`, forced RLS) and
-- refund tracking columns/statuses on `payments`.
--
-- 1. `payments`: adds `refunded_cents` and the `partially_refunded` / `refunded`
--    statuses with a database-level consistency invariant tying `status` and
--    `refunded_cents` together.
-- 2. `payment_refunds`: company-scoped, forced RLS, append-only lifecycle table
--    recording each refund's amount, accounting date, reason, concession flag,
--    cash/clearing account credited, balanced refund journal entry (Dr A/R,
--    Cr bank/clearing), optional linked credit note (for `concession = true`),
--    unapplied application snapshot (JSONB array), and void/reversal lineage.
--    No `contact_id` column is stored on `payment_refunds` (contact identity
--    lives on `payments`), so `CONTACT_REFERENCES` does not need changes.

ALTER TABLE payments
    DROP CONSTRAINT payments_status_check,
    ADD COLUMN refunded_cents bigint NOT NULL DEFAULT 0
        CHECK (refunded_cents >= 0 AND refunded_cents <= amount_cents),
    ADD CONSTRAINT payments_status_check
        CHECK (status IN ('pending', 'confirmed', 'partially_refunded', 'refunded', 'void')),
    ADD CONSTRAINT payments_refund_status_consistency CHECK (
        (status IN ('pending', 'confirmed', 'void') AND refunded_cents = 0)
        OR (status = 'partially_refunded' AND refunded_cents > 0 AND refunded_cents < amount_cents)
        OR (status = 'refunded' AND refunded_cents = amount_cents)
    );

CREATE TABLE payment_refunds (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    payment_id uuid NOT NULL,
    amount_cents bigint NOT NULL CHECK (amount_cents > 0),
    refund_date date NOT NULL,
    reason text CHECK (reason IS NULL OR length(btrim(reason)) BETWEEN 1 AND 200),
    concession boolean NOT NULL DEFAULT false,
    cash_account_id uuid NOT NULL,
    journal_entry_id uuid NOT NULL,
    credit_note_id uuid,
    unapplied_applications jsonb NOT NULL DEFAULT '[]'::jsonb
        CHECK (jsonb_typeof(unapplied_applications) = 'array'),
    status text NOT NULL DEFAULT 'posted' CHECK (status IN ('posted', 'voided')),
    reversal_entry_id uuid,
    created_by_kind text
        CHECK (created_by_kind IS NULL OR created_by_kind IN ('person', 'agent', 'system')),
    created_by_id uuid,
    voided_at timestamptz,
    voided_by_kind text
        CHECK (voided_by_kind IS NULL OR voided_by_kind IN ('person', 'agent', 'system')),
    voided_by_id uuid,
    void_reason text
        CHECK (void_reason IS NULL OR length(btrim(void_reason)) BETWEEN 1 AND 200),
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT payment_refunds_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT payment_refunds_payment_fk FOREIGN KEY (company_id, payment_id)
        REFERENCES payments (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT payment_refunds_cash_account_fk FOREIGN KEY (company_id, cash_account_id)
        REFERENCES accounts (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT payment_refunds_journal_entry_fk FOREIGN KEY (company_id, journal_entry_id)
        REFERENCES journal_entries (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT payment_refunds_reversal_entry_fk FOREIGN KEY (company_id, reversal_entry_id)
        REFERENCES journal_entries (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT payment_refunds_credit_note_fk FOREIGN KEY (company_id, credit_note_id)
        REFERENCES credit_notes (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT payment_refunds_concession_credit_note CHECK (
        (concession = true AND credit_note_id IS NOT NULL)
        OR (concession = false AND credit_note_id IS NULL)
    ),
    CONSTRAINT payment_refunds_created_by_consistency CHECK (
        created_by_id IS NULL OR created_by_kind IN ('person', 'agent')
    ),
    CONSTRAINT payment_refunds_voided_by_consistency CHECK (
        voided_by_id IS NULL OR voided_by_kind IN ('person', 'agent')
    ),
    CONSTRAINT payment_refunds_lifecycle_consistency CHECK (
        (
            status = 'posted'
            AND reversal_entry_id IS NULL
            AND voided_at IS NULL
            AND voided_by_kind IS NULL
            AND voided_by_id IS NULL
            AND void_reason IS NULL
        )
        OR (
            status = 'voided'
            AND reversal_entry_id IS NOT NULL
            AND voided_at IS NOT NULL
            AND void_reason IS NOT NULL
            AND length(btrim(void_reason)) > 0
        )
    )
);

CREATE INDEX payment_refunds_company_payment
    ON payment_refunds (company_id, payment_id, created_at DESC, id DESC);

CREATE INDEX payment_refunds_company_journal_entry
    ON payment_refunds (company_id, journal_entry_id);

CREATE INDEX payment_refunds_company_credit_note
    ON payment_refunds (company_id, credit_note_id)
    WHERE credit_note_id IS NOT NULL;

SELECT visibooks_enable_rls('payment_refunds');

-- Payment refunds are append-only lifecycle rows: never deleted, immutable
-- fields never change, and only posted -> voided transitions are permitted.
CREATE FUNCTION payment_refunds_guard_append_only() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        RAISE EXCEPTION 'payment_refunds rows cannot be deleted; void them instead'
            USING ERRCODE = 'check_violation',
                  CONSTRAINT = 'payment_refunds_never_deleted';
    END IF;

    IF NEW.id IS DISTINCT FROM OLD.id
        OR NEW.company_id IS DISTINCT FROM OLD.company_id
        OR NEW.payment_id IS DISTINCT FROM OLD.payment_id
        OR NEW.amount_cents IS DISTINCT FROM OLD.amount_cents
        OR NEW.refund_date IS DISTINCT FROM OLD.refund_date
        OR NEW.reason IS DISTINCT FROM OLD.reason
        OR NEW.concession IS DISTINCT FROM OLD.concession
        OR NEW.cash_account_id IS DISTINCT FROM OLD.cash_account_id
        OR NEW.journal_entry_id IS DISTINCT FROM OLD.journal_entry_id
        OR NEW.credit_note_id IS DISTINCT FROM OLD.credit_note_id
        OR NEW.unapplied_applications IS DISTINCT FROM OLD.unapplied_applications
        OR NEW.created_by_kind IS DISTINCT FROM OLD.created_by_kind
        OR NEW.created_by_id IS DISTINCT FROM OLD.created_by_id
        OR NEW.created_at IS DISTINCT FROM OLD.created_at
    THEN
        RAISE EXCEPTION 'immutable fields on payment_refunds cannot be modified'
            USING ERRCODE = 'check_violation',
                  CONSTRAINT = 'payment_refunds_immutable_fields';
    END IF;

    IF OLD.status = 'voided' THEN
        RAISE EXCEPTION 'voided payment_refunds cannot be modified'
            USING ERRCODE = 'check_violation',
                  CONSTRAINT = 'payment_refunds_immutable_when_voided';
    END IF;

    IF NEW.status <> 'voided' THEN
        RAISE EXCEPTION 'payment_refunds may only transition from posted to voided'
            USING ERRCODE = 'check_violation',
                  CONSTRAINT = 'payment_refunds_invalid_transition';
    END IF;

    RETURN NEW;
END $$;

CREATE TRIGGER payment_refunds_guard_append_only_trigger
    BEFORE UPDATE OR DELETE ON payment_refunds
    FOR EACH ROW
    EXECUTE FUNCTION payment_refunds_guard_append_only();

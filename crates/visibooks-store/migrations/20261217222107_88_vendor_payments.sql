-- Issues #88 and #89: Vendor payments, append-only bill applications, and
-- vendor payment GL posting through payment clearing.
--
-- 1. `vendor_payments`: company-scoped, forced RLS. Tracks money paid to a
--    vendor (`cash`, `check`, `ach`, `wire`, `card`, `other` — legacy Rails
--    `webhook` and `credit` are mapped on import only). `unapplied_cents` is
--    derived from active `bill_applications`, never stored. Carries a nullable
--    self-link `duplicate_of_vendor_payment_id` for #91, optional GL clearing
--    entry links (`journal_entry_id`, `reversal_entry_id`, `gl_status`,
--    `gl_error`), generic `originated_from` echo-guard source, and external
--    sync identity.
-- 2. `bill_applications`: company-scoped, forced RLS, append-only lifecycle
--    table (never deleted; voiding stamps actor, time, and reason; at most one
--    active row per `(vendor_payment_id, bill_id)`). Carries `applied_on`
--    accounting DATE for cash-basis reporting (#39).

CREATE TABLE vendor_payments (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    contact_id uuid NOT NULL,
    paid_at timestamptz NOT NULL,
    amount_cents bigint NOT NULL CHECK (amount_cents > 0),
    currency text NOT NULL DEFAULT 'USD' CHECK (currency ~ '^[A-Z]{3}$'),
    method text NOT NULL DEFAULT 'other'
        CHECK (method IN ('cash', 'check', 'ach', 'wire', 'card', 'other')),
    status text NOT NULL DEFAULT 'confirmed'
        CHECK (status IN ('pending', 'confirmed', 'void')),
    payment_reference text
        CHECK (payment_reference IS NULL OR length(btrim(payment_reference)) BETWEEN 1 AND 200),
    notes text CHECK (notes IS NULL OR length(notes) <= 10000),
    duplicate_of_vendor_payment_id uuid,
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
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT vendor_payments_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT vendor_payments_contact_fk FOREIGN KEY (company_id, contact_id)
        REFERENCES contacts (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT vendor_payments_duplicate_of_not_self CHECK (
        duplicate_of_vendor_payment_id IS NULL OR duplicate_of_vendor_payment_id <> id
    ),
    CONSTRAINT vendor_payments_duplicate_of_fk FOREIGN KEY (company_id, duplicate_of_vendor_payment_id)
        REFERENCES vendor_payments (company_id, id)
        ON DELETE SET NULL (duplicate_of_vendor_payment_id),
    CONSTRAINT vendor_payments_journal_entry_fk FOREIGN KEY (company_id, journal_entry_id)
        REFERENCES journal_entries (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT vendor_payments_reversal_entry_fk FOREIGN KEY (company_id, reversal_entry_id)
        REFERENCES journal_entries (company_id, id)
        ON DELETE RESTRICT
);

CREATE UNIQUE INDEX vendor_payments_company_external_source_id_unique
    ON vendor_payments (company_id, external_source, external_id)
    WHERE external_id IS NOT NULL AND external_source IS NOT NULL;

CREATE UNIQUE INDEX vendor_payments_company_external_id_no_source_unique
    ON vendor_payments (company_id, external_id)
    WHERE external_id IS NOT NULL AND external_source IS NULL;

CREATE INDEX vendor_payments_company_paid_at
    ON vendor_payments (company_id, paid_at DESC, created_at DESC, id DESC);

CREATE INDEX vendor_payments_company_contact
    ON vendor_payments (company_id, contact_id);

CREATE INDEX vendor_payments_company_journal_entry
    ON vendor_payments (company_id, journal_entry_id)
    WHERE journal_entry_id IS NOT NULL;

CREATE INDEX vendor_payments_company_gl_failed
    ON vendor_payments (company_id, created_at)
    WHERE gl_status = 'failed';

CREATE INDEX vendor_payments_company_duplicate_of
    ON vendor_payments (company_id, duplicate_of_vendor_payment_id)
    WHERE duplicate_of_vendor_payment_id IS NOT NULL;

SELECT visibooks_enable_rls('vendor_payments');

CREATE TABLE bill_applications (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    vendor_payment_id uuid NOT NULL,
    bill_id uuid NOT NULL,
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

    CONSTRAINT bill_applications_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT bill_applications_vendor_payment_fk FOREIGN KEY (company_id, vendor_payment_id)
        REFERENCES vendor_payments (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT bill_applications_bill_fk FOREIGN KEY (company_id, bill_id)
        REFERENCES bills (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT bill_applications_mutation_decision_fk FOREIGN KEY (company_id, mutation_decision_id)
        REFERENCES mutation_decisions (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT bill_applications_created_by_consistency CHECK (
        created_by_id IS NULL OR created_by_kind IN ('person', 'agent')
    ),
    CONSTRAINT bill_applications_voided_by_consistency CHECK (
        voided_by_id IS NULL OR voided_by_kind IN ('person', 'agent')
    ),
    CONSTRAINT bill_applications_lifecycle_consistency CHECK (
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

CREATE UNIQUE INDEX bill_applications_active_payment_bill
    ON bill_applications (company_id, vendor_payment_id, bill_id)
    WHERE status = 'active';

CREATE INDEX bill_applications_company_payment
    ON bill_applications (company_id, vendor_payment_id);

CREATE INDEX bill_applications_company_bill
    ON bill_applications (company_id, bill_id);

CREATE INDEX bill_applications_company_applied_on_active
    ON bill_applications (company_id, applied_on, id)
    WHERE status = 'active';

CREATE INDEX bill_applications_company_mutation_decision
    ON bill_applications (company_id, mutation_decision_id)
    WHERE mutation_decision_id IS NOT NULL;

SELECT visibooks_enable_rls('bill_applications');

-- Bill applications are append-only lifecycle rows: never deleted, immutable
-- fields never change, and only active -> voided transitions are permitted.
CREATE FUNCTION bill_applications_guard_append_only() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        RAISE EXCEPTION 'bill_applications rows cannot be deleted; void them instead'
            USING ERRCODE = 'check_violation',
                  CONSTRAINT = 'bill_applications_never_deleted';
    END IF;

    IF NEW.id IS DISTINCT FROM OLD.id
        OR NEW.company_id IS DISTINCT FROM OLD.company_id
        OR NEW.vendor_payment_id IS DISTINCT FROM OLD.vendor_payment_id
        OR NEW.bill_id IS DISTINCT FROM OLD.bill_id
        OR NEW.amount_cents IS DISTINCT FROM OLD.amount_cents
        OR NEW.applied_on IS DISTINCT FROM OLD.applied_on
        OR NEW.created_by_kind IS DISTINCT FROM OLD.created_by_kind
        OR NEW.created_by_id IS DISTINCT FROM OLD.created_by_id
        OR NEW.mutation_decision_id IS DISTINCT FROM OLD.mutation_decision_id
        OR NEW.evidence IS DISTINCT FROM OLD.evidence
        OR NEW.created_at IS DISTINCT FROM OLD.created_at
    THEN
        RAISE EXCEPTION 'immutable fields on bill_applications cannot be modified'
            USING ERRCODE = 'check_violation',
                  CONSTRAINT = 'bill_applications_immutable_fields';
    END IF;

    IF OLD.status = 'voided' THEN
        RAISE EXCEPTION 'voided bill_applications cannot be modified'
            USING ERRCODE = 'check_violation',
                  CONSTRAINT = 'bill_applications_immutable_when_voided';
    END IF;

    IF NEW.status <> 'voided' THEN
        RAISE EXCEPTION 'bill_applications may only transition from active to voided'
            USING ERRCODE = 'check_violation',
                  CONSTRAINT = 'bill_applications_invalid_transition';
    END IF;

    RETURN NEW;
END $$;

CREATE TRIGGER bill_applications_guard_append_only_trigger
    BEFORE UPDATE OR DELETE ON bill_applications
    FOR EACH ROW
    EXECUTE FUNCTION bill_applications_guard_append_only();

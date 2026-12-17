-- Issue #73: Credit notes, credit note lines, and append-only credit note
-- applications, plus database-level application-limit invariants across
-- payments and credit notes.
--
-- All three tables are company-scoped and protected by forced RLS.
--
-- Seams for follow-up issues:
--   - `credit_notes.refunded_payment_id`: nullable composite FK to `payments`
--     populated when customer refunds (#75) issue a credit note.
--   - `credit_notes.last_sent_at`: delivery tracking timestamp for PDF/email
--     delivery (#72).

CREATE TABLE credit_notes (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    contact_id uuid NOT NULL,
    credit_note_number text
        CHECK (credit_note_number IS NULL OR length(btrim(credit_note_number)) BETWEEN 1 AND 100),
    status text NOT NULL DEFAULT 'draft' CHECK (status IN ('draft', 'posted', 'void')),
    issue_date date NOT NULL,
    currency text NOT NULL DEFAULT 'USD' CHECK (currency ~ '^[A-Z]{3}$'),
    reason text CHECK (reason IS NULL OR length(btrim(reason)) BETWEEN 1 AND 200),
    notes text CHECK (notes IS NULL OR length(notes) <= 10000),
    subtotal_cents bigint NOT NULL DEFAULT 0 CHECK (subtotal_cents >= 0),
    tax_cents bigint NOT NULL DEFAULT 0 CHECK (tax_cents >= 0),
    total_cents bigint NOT NULL DEFAULT 0 CHECK (total_cents >= 0),
    amount_applied_cents bigint NOT NULL DEFAULT 0 CHECK (amount_applied_cents >= 0),
    balance_remaining_cents bigint NOT NULL DEFAULT 0 CHECK (balance_remaining_cents >= 0),
    journal_entry_id uuid,
    -- SEAM(#75): populated when a customer refund issues a credit note.
    refunded_payment_id uuid,
    posted_at timestamptz,
    voided_at timestamptz,
    -- SEAM(#72): delivery timestamp stamped by credit note email delivery.
    last_sent_at timestamptz,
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

    CONSTRAINT credit_notes_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT credit_notes_applied_lte_total CHECK (amount_applied_cents <= total_cents),
    CONSTRAINT credit_notes_contact_fk FOREIGN KEY (company_id, contact_id)
        REFERENCES contacts (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT credit_notes_journal_entry_fk FOREIGN KEY (company_id, journal_entry_id)
        REFERENCES journal_entries (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT credit_notes_refunded_payment_fk FOREIGN KEY (company_id, refunded_payment_id)
        REFERENCES payments (company_id, id)
        ON DELETE RESTRICT
);

CREATE UNIQUE INDEX credit_notes_company_number_unique
    ON credit_notes (company_id, credit_note_number)
    WHERE credit_note_number IS NOT NULL;

CREATE UNIQUE INDEX credit_notes_company_external_source_id_unique
    ON credit_notes (company_id, external_source, external_id)
    WHERE external_id IS NOT NULL AND external_source IS NOT NULL;

CREATE UNIQUE INDEX credit_notes_company_external_id_no_source_unique
    ON credit_notes (company_id, external_id)
    WHERE external_id IS NOT NULL AND external_source IS NULL;

CREATE INDEX credit_notes_company_issue_date
    ON credit_notes (company_id, issue_date DESC, created_at DESC, id DESC);

CREATE INDEX credit_notes_company_status
    ON credit_notes (company_id, status, issue_date DESC, id DESC);

CREATE INDEX credit_notes_company_contact
    ON credit_notes (company_id, contact_id);

CREATE INDEX credit_notes_company_journal_entry
    ON credit_notes (company_id, journal_entry_id)
    WHERE journal_entry_id IS NOT NULL;

CREATE INDEX credit_notes_company_refunded_payment
    ON credit_notes (company_id, refunded_payment_id)
    WHERE refunded_payment_id IS NOT NULL;

CREATE INDEX credit_notes_company_unapplied
    ON credit_notes (company_id, issue_date)
    WHERE status = 'posted' AND balance_remaining_cents > 0;

SELECT visibooks_enable_rls('credit_notes');

CREATE TABLE credit_note_lines (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    credit_note_id uuid NOT NULL,
    position integer NOT NULL DEFAULT 0 CHECK (position >= 0),
    description text NOT NULL CHECK (length(btrim(description)) BETWEEN 1 AND 2000),
    quantity numeric(12, 4) NOT NULL DEFAULT 1.0000 CHECK (quantity > 0),
    unit_price_cents bigint NOT NULL CHECK (unit_price_cents >= 0),
    amount_cents bigint NOT NULL CHECK (amount_cents >= 0),
    tax_rate_id uuid,
    tax_rate_millipercent_snapshot integer CHECK (
        tax_rate_millipercent_snapshot IS NULL OR tax_rate_millipercent_snapshot >= 0
    ),
    tax_amount_cents bigint NOT NULL DEFAULT 0 CHECK (tax_amount_cents >= 0),
    revenue_account_id uuid,
    external_source text
        CHECK (external_source IS NULL OR length(btrim(external_source)) BETWEEN 1 AND 200),
    external_id text
        CHECK (external_id IS NULL OR length(btrim(external_id)) BETWEEN 1 AND 200),
    external_created_at timestamptz,
    external_updated_at timestamptz,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT credit_note_lines_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT credit_note_lines_credit_note_fk FOREIGN KEY (company_id, credit_note_id)
        REFERENCES credit_notes (company_id, id)
        ON DELETE CASCADE,
    CONSTRAINT credit_note_lines_tax_rate_fk FOREIGN KEY (company_id, tax_rate_id)
        REFERENCES tax_rates (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT credit_note_lines_revenue_account_fk FOREIGN KEY (company_id, revenue_account_id)
        REFERENCES accounts (company_id, id)
        ON DELETE RESTRICT
);

CREATE INDEX credit_note_lines_company_credit_note
    ON credit_note_lines (company_id, credit_note_id, position, id);

CREATE INDEX credit_note_lines_tax_rate
    ON credit_note_lines (company_id, tax_rate_id)
    WHERE tax_rate_id IS NOT NULL;

CREATE INDEX credit_note_lines_revenue_account
    ON credit_note_lines (company_id, revenue_account_id)
    WHERE revenue_account_id IS NOT NULL;

CREATE UNIQUE INDEX credit_note_lines_cn_external_source_id_unique
    ON credit_note_lines (company_id, credit_note_id, external_source, external_id)
    WHERE external_id IS NOT NULL AND external_source IS NOT NULL;

CREATE UNIQUE INDEX credit_note_lines_cn_external_id_no_source_unique
    ON credit_note_lines (company_id, credit_note_id, external_id)
    WHERE external_id IS NOT NULL AND external_source IS NULL;

SELECT visibooks_enable_rls('credit_note_lines');

-- Refuse deleting non-draft credit notes and refuse changing document fields on
-- posted or void credit notes.
--
-- On a posted credit note, only application/ledger/delivery/sync tracking
-- fields may change (`amount_applied_cents`, `balance_remaining_cents`,
-- `journal_entry_id`, `last_sent_at`, `external_source`, `external_id`,
-- `external_created_at`, `external_updated_at`, `updated_at`), plus
-- transitioning `posted -> void` (requiring `amount_applied_cents = 0`,
-- `balance_remaining_cents = 0`, and `voided_at IS NOT NULL`) and
-- `contact_id`-only reassignment for `contact.merge`.
CREATE FUNCTION credit_notes_guard_immutable() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    doc_unchanged boolean;
    contact_only_update boolean;
BEGIN
    IF TG_OP = 'DELETE' THEN
        IF OLD.status <> 'draft' THEN
            RAISE EXCEPTION 'cannot delete a % credit note', OLD.status
                USING ERRCODE = 'check_violation',
                      CONSTRAINT = 'credit_notes_immutable_when_posted';
        END IF;
        RETURN OLD;
    END IF;

    IF OLD.status = 'draft' THEN
        RETURN NEW;
    END IF;

    contact_only_update :=
        NEW.id IS NOT DISTINCT FROM OLD.id
        AND NEW.company_id IS NOT DISTINCT FROM OLD.company_id
        AND NEW.contact_id IS DISTINCT FROM OLD.contact_id
        AND NEW.credit_note_number IS NOT DISTINCT FROM OLD.credit_note_number
        AND NEW.status IS NOT DISTINCT FROM OLD.status
        AND NEW.issue_date IS NOT DISTINCT FROM OLD.issue_date
        AND NEW.currency IS NOT DISTINCT FROM OLD.currency
        AND NEW.reason IS NOT DISTINCT FROM OLD.reason
        AND NEW.notes IS NOT DISTINCT FROM OLD.notes
        AND NEW.subtotal_cents IS NOT DISTINCT FROM OLD.subtotal_cents
        AND NEW.tax_cents IS NOT DISTINCT FROM OLD.tax_cents
        AND NEW.total_cents IS NOT DISTINCT FROM OLD.total_cents
        AND NEW.amount_applied_cents IS NOT DISTINCT FROM OLD.amount_applied_cents
        AND NEW.balance_remaining_cents IS NOT DISTINCT FROM OLD.balance_remaining_cents
        AND NEW.journal_entry_id IS NOT DISTINCT FROM OLD.journal_entry_id
        AND NEW.refunded_payment_id IS NOT DISTINCT FROM OLD.refunded_payment_id
        AND NEW.posted_at IS NOT DISTINCT FROM OLD.posted_at
        AND NEW.voided_at IS NOT DISTINCT FROM OLD.voided_at
        AND NEW.last_sent_at IS NOT DISTINCT FROM OLD.last_sent_at
        AND NEW.originated_from IS NOT DISTINCT FROM OLD.originated_from
        AND NEW.external_source IS NOT DISTINCT FROM OLD.external_source
        AND NEW.external_id IS NOT DISTINCT FROM OLD.external_id
        AND NEW.external_created_at IS NOT DISTINCT FROM OLD.external_created_at
        AND NEW.external_updated_at IS NOT DISTINCT FROM OLD.external_updated_at
        AND NEW.created_at IS NOT DISTINCT FROM OLD.created_at;

    IF contact_only_update THEN
        RETURN NEW;
    END IF;

    doc_unchanged :=
        NEW.id IS NOT DISTINCT FROM OLD.id
        AND NEW.company_id IS NOT DISTINCT FROM OLD.company_id
        AND NEW.contact_id IS NOT DISTINCT FROM OLD.contact_id
        AND NEW.credit_note_number IS NOT DISTINCT FROM OLD.credit_note_number
        AND NEW.issue_date IS NOT DISTINCT FROM OLD.issue_date
        AND NEW.currency IS NOT DISTINCT FROM OLD.currency
        AND NEW.reason IS NOT DISTINCT FROM OLD.reason
        AND NEW.notes IS NOT DISTINCT FROM OLD.notes
        AND NEW.subtotal_cents IS NOT DISTINCT FROM OLD.subtotal_cents
        AND NEW.tax_cents IS NOT DISTINCT FROM OLD.tax_cents
        AND NEW.total_cents IS NOT DISTINCT FROM OLD.total_cents
        AND NEW.refunded_payment_id IS NOT DISTINCT FROM OLD.refunded_payment_id
        AND NEW.posted_at IS NOT DISTINCT FROM OLD.posted_at
        AND NEW.originated_from IS NOT DISTINCT FROM OLD.originated_from
        AND NEW.created_at IS NOT DISTINCT FROM OLD.created_at;

    IF OLD.status = 'posted' THEN
        -- Transition posted -> void: requires zero applied, clears remaining, stamps voided_at.
        IF NEW.status = 'void'
            AND doc_unchanged
            AND NEW.amount_applied_cents = 0
            AND NEW.balance_remaining_cents = 0
            AND NEW.voided_at IS NOT NULL
        THEN
            RETURN NEW;
        END IF;

        -- Application, ledger-link, delivery, and external-sync updates.
        IF NEW.status = 'posted'
            AND doc_unchanged
            AND NEW.voided_at IS NOT DISTINCT FROM OLD.voided_at
        THEN
            RETURN NEW;
        END IF;

        RAISE EXCEPTION 'Posted credit notes cannot be modified'
            USING ERRCODE = 'check_violation',
                  CONSTRAINT = 'credit_notes_immutable_when_posted';
    END IF;

    -- OLD.status = 'void': only external sync metadata and updated_at may change.
    IF OLD.status = 'void'
        AND NEW.status = 'void'
        AND doc_unchanged
        AND NEW.amount_applied_cents IS NOT DISTINCT FROM OLD.amount_applied_cents
        AND NEW.balance_remaining_cents IS NOT DISTINCT FROM OLD.balance_remaining_cents
        AND NEW.journal_entry_id IS NOT DISTINCT FROM OLD.journal_entry_id
        AND NEW.voided_at IS NOT DISTINCT FROM OLD.voided_at
        AND NEW.last_sent_at IS NOT DISTINCT FROM OLD.last_sent_at
    THEN
        RETURN NEW;
    END IF;

    RAISE EXCEPTION 'Void credit notes cannot be modified'
        USING ERRCODE = 'check_violation',
              CONSTRAINT = 'credit_notes_immutable_when_void';
END $$;

CREATE TRIGGER credit_notes_guard_immutable_trigger
    BEFORE UPDATE OR DELETE ON credit_notes
    FOR EACH ROW
    EXECUTE FUNCTION credit_notes_guard_immutable();

-- Refuse inserting, updating, or deleting lines belonging to a posted or void
-- credit note.
CREATE FUNCTION credit_note_lines_guard_immutable() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    old_cn uuid;
    new_cn uuid;
    target_id uuid;
    parent_status text;
BEGIN
    IF TG_OP <> 'INSERT' THEN old_cn := OLD.credit_note_id; END IF;
    IF TG_OP <> 'DELETE' THEN new_cn := NEW.credit_note_id; END IF;

    FOR target_id IN
        SELECT DISTINCT v FROM unnest(ARRAY[old_cn, new_cn]) AS v WHERE v IS NOT NULL ORDER BY v
    LOOP
        SELECT status INTO parent_status FROM credit_notes WHERE id = target_id;
        IF parent_status IS NOT NULL AND parent_status <> 'draft' THEN
            RAISE EXCEPTION 'cannot modify lines of a % credit note', parent_status
                USING ERRCODE = 'check_violation',
                      CONSTRAINT = 'credit_note_lines_immutable_when_posted';
        END IF;
    END LOOP;

    IF TG_OP = 'DELETE' THEN RETURN OLD; ELSE RETURN NEW; END IF;
END $$;

CREATE TRIGGER credit_note_lines_guard_immutable_trigger
    BEFORE INSERT OR UPDATE OR DELETE ON credit_note_lines
    FOR EACH ROW
    EXECUTE FUNCTION credit_note_lines_guard_immutable();

CREATE TABLE credit_note_applications (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    credit_note_id uuid NOT NULL,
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
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT credit_note_applications_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT credit_note_applications_credit_note_fk FOREIGN KEY (company_id, credit_note_id)
        REFERENCES credit_notes (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT credit_note_applications_invoice_fk FOREIGN KEY (company_id, invoice_id)
        REFERENCES invoices (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT credit_note_applications_mutation_decision_fk FOREIGN KEY (company_id, mutation_decision_id)
        REFERENCES mutation_decisions (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT credit_note_applications_created_by_consistency CHECK (
        created_by_id IS NULL OR created_by_kind IN ('person', 'agent')
    ),
    CONSTRAINT credit_note_applications_voided_by_consistency CHECK (
        voided_by_id IS NULL OR voided_by_kind IN ('person', 'agent')
    ),
    CONSTRAINT credit_note_applications_lifecycle_consistency CHECK (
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

CREATE UNIQUE INDEX credit_note_applications_active_cn_invoice
    ON credit_note_applications (company_id, credit_note_id, invoice_id)
    WHERE status = 'active';

CREATE INDEX credit_note_applications_company_credit_note
    ON credit_note_applications (company_id, credit_note_id);

CREATE INDEX credit_note_applications_company_invoice
    ON credit_note_applications (company_id, invoice_id);

CREATE INDEX credit_note_applications_company_applied_on_active
    ON credit_note_applications (company_id, applied_on, id)
    WHERE status = 'active';

CREATE INDEX credit_note_applications_company_mutation_decision
    ON credit_note_applications (company_id, mutation_decision_id)
    WHERE mutation_decision_id IS NOT NULL;

SELECT visibooks_enable_rls('credit_note_applications');

-- Credit note applications are append-only lifecycle rows: never deleted,
-- immutable fields never change, and only active -> voided transitions are
-- permitted.
CREATE FUNCTION credit_note_applications_guard_append_only() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        RAISE EXCEPTION 'credit_note_applications rows cannot be deleted; void them instead'
            USING ERRCODE = 'check_violation',
                  CONSTRAINT = 'credit_note_applications_never_deleted';
    END IF;

    IF NEW.id IS DISTINCT FROM OLD.id
        OR NEW.company_id IS DISTINCT FROM OLD.company_id
        OR NEW.credit_note_id IS DISTINCT FROM OLD.credit_note_id
        OR NEW.invoice_id IS DISTINCT FROM OLD.invoice_id
        OR NEW.amount_cents IS DISTINCT FROM OLD.amount_cents
        OR NEW.applied_on IS DISTINCT FROM OLD.applied_on
        OR NEW.created_by_kind IS DISTINCT FROM OLD.created_by_kind
        OR NEW.created_by_id IS DISTINCT FROM OLD.created_by_id
        OR NEW.mutation_decision_id IS DISTINCT FROM OLD.mutation_decision_id
        OR NEW.created_at IS DISTINCT FROM OLD.created_at
    THEN
        RAISE EXCEPTION 'immutable fields on credit_note_applications cannot be modified'
            USING ERRCODE = 'check_violation',
                  CONSTRAINT = 'credit_note_applications_immutable_fields';
    END IF;

    IF OLD.status = 'voided' THEN
        RAISE EXCEPTION 'voided credit_note_applications cannot be modified'
            USING ERRCODE = 'check_violation',
                  CONSTRAINT = 'credit_note_applications_immutable_when_voided';
    END IF;

    IF NEW.status <> 'voided' THEN
        RAISE EXCEPTION 'credit_note_applications may only transition from active to voided'
            USING ERRCODE = 'check_violation',
                  CONSTRAINT = 'credit_note_applications_invalid_transition';
    END IF;

    RETURN NEW;
END $$;

CREATE TRIGGER credit_note_applications_guard_append_only_trigger
    BEFORE UPDATE OR DELETE ON credit_note_applications
    FOR EACH ROW
    EXECUTE FUNCTION credit_note_applications_guard_append_only();

-- Database invariant: active credit applications against a credit note cannot
-- exceed the credit note's total.
CREATE FUNCTION enforce_credit_note_applications_limit() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    cn_total bigint;
    applied_sum bigint;
BEGIN
    IF NEW.status <> 'active' THEN
        RETURN NEW;
    END IF;

    SELECT total_cents INTO cn_total
    FROM credit_notes
    WHERE id = NEW.credit_note_id;

    SELECT COALESCE(SUM(amount_cents), 0)::bigint INTO applied_sum
    FROM credit_note_applications
    WHERE credit_note_id = NEW.credit_note_id AND status = 'active';

    IF applied_sum > cn_total THEN
        RAISE EXCEPTION 'active credit applications (%) exceed credit note total (%)',
            applied_sum, cn_total
            USING ERRCODE = 'check_violation',
                  CONSTRAINT = 'credit_note_applications_exceed_total';
    END IF;

    RETURN NEW;
END $$;

CREATE TRIGGER credit_note_applications_limit_trigger
    AFTER INSERT OR UPDATE ON credit_note_applications
    FOR EACH ROW
    EXECUTE FUNCTION enforce_credit_note_applications_limit();

-- Database invariant: active payment applications plus active credit note
-- applications against an invoice cannot exceed the invoice's total
-- (`paid + credited <= invoice.total_cents`).
CREATE FUNCTION enforce_invoice_applications_limit() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    inv_total bigint;
    paid_sum bigint;
    credited_sum bigint;
BEGIN
    IF NEW.status <> 'active' THEN
        RETURN NEW;
    END IF;

    SELECT total_cents INTO inv_total
    FROM invoices
    WHERE id = NEW.invoice_id;

    SELECT COALESCE(SUM(amount_cents), 0)::bigint INTO paid_sum
    FROM payment_applications
    WHERE invoice_id = NEW.invoice_id AND status = 'active';

    SELECT COALESCE(SUM(amount_cents), 0)::bigint INTO credited_sum
    FROM credit_note_applications
    WHERE invoice_id = NEW.invoice_id AND status = 'active';

    IF paid_sum + credited_sum > inv_total THEN
        RAISE EXCEPTION 'active payment (%) and credit (%) applications exceed invoice total (%)',
            paid_sum, credited_sum, inv_total
            USING ERRCODE = 'check_violation',
                  CONSTRAINT = 'invoice_applications_exceed_total';
    END IF;

    RETURN NEW;
END $$;

CREATE TRIGGER credit_note_applications_invoice_limit_trigger
    AFTER INSERT OR UPDATE ON credit_note_applications
    FOR EACH ROW
    EXECUTE FUNCTION enforce_invoice_applications_limit();

CREATE TRIGGER payment_applications_invoice_limit_trigger
    AFTER INSERT OR UPDATE ON payment_applications
    FOR EACH ROW
    EXECUTE FUNCTION enforce_invoice_applications_limit();

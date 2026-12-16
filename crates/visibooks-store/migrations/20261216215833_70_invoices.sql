-- Issue #70: Customer invoices and invoice lines (drafts, lines, and totals).
--
-- Both tables are company-scoped and protected by forced RLS.
--
-- Single tax path:
--   Per-line tax rates only. `invoices.default_tax_rate_id` is an optional
--   default that fills lines specifying none (when their service also sets no
--   default tax rate). There is no separate invoice-level rate column and no
--   free client-supplied `tax_cents`.
--
-- Seams for follow-up issues:
--   - `reminder_policy_id`: reminders land in a future issue; add a composite
--     FK `(company_id, reminder_policy_id) REFERENCES reminder_policies (company_id, id)`
--     when that table exists.
--   - Posting, numbering, voiding (#71), PDF/email (#72), credit notes (#73),
--     and payments (#74) build directly on these tables and triggers.

-- Allow composite same-company FKs from `invoice_lines.segment_id` to `segments`.
ALTER TABLE segments
    ADD CONSTRAINT segments_company_id_unique UNIQUE (company_id, id);

CREATE TABLE invoices (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    contact_id uuid NOT NULL,
    invoice_number text CHECK (invoice_number IS NULL OR length(trim(invoice_number)) BETWEEN 1 AND 100),
    status text NOT NULL DEFAULT 'draft' CHECK (status IN ('draft', 'posted', 'void')),
    issue_date date NOT NULL,
    due_date date NOT NULL,
    currency text NOT NULL DEFAULT 'USD' CHECK (currency ~ '^[A-Z]{3}$'),
    default_tax_rate_id uuid,
    subtotal_cents bigint NOT NULL DEFAULT 0,
    discount_cents bigint NOT NULL DEFAULT 0 CHECK (discount_cents >= 0),
    tax_cents bigint NOT NULL DEFAULT 0,
    total_cents bigint NOT NULL DEFAULT 0,
    amount_paid_cents bigint NOT NULL DEFAULT 0 CHECK (amount_paid_cents >= 0),
    balance_due_cents bigint NOT NULL DEFAULT 0,
    notes text CHECK (notes IS NULL OR length(notes) <= 10000),
    journal_entry_id uuid,
    posted_at timestamptz,
    voided_at timestamptz,
    last_sent_at timestamptz,
    payment_token text CHECK (payment_token IS NULL OR length(trim(payment_token)) > 0),
    -- Seam for future reminders issue: no FK until `reminder_policies` exists.
    reminder_policy_id uuid,
    reminders_paused boolean NOT NULL DEFAULT false,
    source text CHECK (source IS NULL OR length(trim(source)) > 0),
    external_id text CHECK (external_id IS NULL OR length(trim(external_id)) > 0),
    external_created_at timestamptz,
    external_updated_at timestamptz,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT invoices_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT invoices_contact_fk FOREIGN KEY (company_id, contact_id)
        REFERENCES contacts (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT invoices_default_tax_rate_fk FOREIGN KEY (company_id, default_tax_rate_id)
        REFERENCES tax_rates (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT invoices_journal_entry_fk FOREIGN KEY (company_id, journal_entry_id)
        REFERENCES journal_entries (company_id, id)
        ON DELETE RESTRICT
);

-- Invoice numbers are nullable on drafts and unique per company once assigned.
CREATE UNIQUE INDEX invoices_company_number_unique
    ON invoices (company_id, invoice_number)
    WHERE invoice_number IS NOT NULL;

CREATE UNIQUE INDEX invoices_payment_token_unique
    ON invoices (payment_token)
    WHERE payment_token IS NOT NULL;

-- External identity uniqueness: unique per (company, source, external_id) when
-- source is set, and unique per (company, external_id) when source is NULL.
CREATE UNIQUE INDEX invoices_company_source_external_id_unique
    ON invoices (company_id, source, external_id)
    WHERE external_id IS NOT NULL AND source IS NOT NULL;

CREATE UNIQUE INDEX invoices_company_external_id_no_source_unique
    ON invoices (company_id, external_id)
    WHERE external_id IS NOT NULL AND source IS NULL;

CREATE INDEX invoices_company_issue_date
    ON invoices (company_id, issue_date DESC, created_at DESC, id DESC);

CREATE INDEX invoices_company_status
    ON invoices (company_id, status, issue_date DESC, id DESC);

CREATE INDEX invoices_company_contact
    ON invoices (company_id, contact_id);

CREATE INDEX invoices_company_due_date
    ON invoices (company_id, due_date);

CREATE INDEX invoices_company_journal_entry
    ON invoices (company_id, journal_entry_id)
    WHERE journal_entry_id IS NOT NULL;

CREATE INDEX invoices_company_open
    ON invoices (company_id, due_date)
    WHERE balance_due_cents > 0;

SELECT visibooks_enable_rls('invoices');

CREATE TABLE invoice_lines (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    invoice_id uuid NOT NULL,
    position integer NOT NULL DEFAULT 0 CHECK (position >= 0),
    description text NOT NULL CHECK (length(trim(description)) BETWEEN 1 AND 2000),
    quantity numeric(12, 4) NOT NULL DEFAULT 1.0000 CHECK (quantity > 0),
    unit_price_cents bigint NOT NULL,
    amount_cents bigint NOT NULL,
    tax_rate_id uuid,
    tax_rate_millipercent_snapshot integer CHECK (
        tax_rate_millipercent_snapshot IS NULL OR tax_rate_millipercent_snapshot >= 0
    ),
    tax_amount_cents bigint NOT NULL DEFAULT 0,
    service_id uuid,
    revenue_account_id uuid,
    segment_id uuid,
    source text CHECK (source IS NULL OR length(trim(source)) > 0),
    external_id text CHECK (external_id IS NULL OR length(trim(external_id)) > 0),
    external_created_at timestamptz,
    external_updated_at timestamptz,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT invoice_lines_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT invoice_lines_invoice_fk FOREIGN KEY (company_id, invoice_id)
        REFERENCES invoices (company_id, id)
        ON DELETE CASCADE,
    CONSTRAINT invoice_lines_tax_rate_fk FOREIGN KEY (company_id, tax_rate_id)
        REFERENCES tax_rates (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT invoice_lines_service_fk FOREIGN KEY (company_id, service_id)
        REFERENCES services (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT invoice_lines_revenue_account_fk FOREIGN KEY (company_id, revenue_account_id)
        REFERENCES accounts (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT invoice_lines_segment_fk FOREIGN KEY (company_id, segment_id)
        REFERENCES segments (company_id, id)
        ON DELETE RESTRICT
);

CREATE INDEX invoice_lines_company_invoice
    ON invoice_lines (company_id, invoice_id, position, id);

CREATE INDEX invoice_lines_tax_rate
    ON invoice_lines (company_id, tax_rate_id)
    WHERE tax_rate_id IS NOT NULL;

CREATE INDEX invoice_lines_service
    ON invoice_lines (company_id, service_id)
    WHERE service_id IS NOT NULL;

CREATE INDEX invoice_lines_revenue_account
    ON invoice_lines (company_id, revenue_account_id)
    WHERE revenue_account_id IS NOT NULL;

CREATE INDEX invoice_lines_segment
    ON invoice_lines (company_id, segment_id)
    WHERE segment_id IS NOT NULL;

CREATE UNIQUE INDEX invoice_lines_invoice_source_external_id_unique
    ON invoice_lines (company_id, invoice_id, source, external_id)
    WHERE external_id IS NOT NULL AND source IS NOT NULL;

CREATE UNIQUE INDEX invoice_lines_invoice_external_id_no_source_unique
    ON invoice_lines (company_id, invoice_id, external_id)
    WHERE external_id IS NOT NULL AND source IS NULL;

SELECT visibooks_enable_rls('invoice_lines');

-- Refuse deleting non-draft invoices and refuse changing document fields on
-- posted or void invoices.
--
-- On a posted invoice, only the payment/reminder/sync/delivery tracking fields
-- may change (`amount_paid_cents`, `balance_due_cents`, `reminders_paused`,
-- `reminder_policy_id`, `journal_entry_id`, `payment_token`, `last_sent_at`,
-- `source`, `external_id`, `external_created_at`, `external_updated_at`,
-- `updated_at`), plus transitioning `posted -> void` (setting `voided_at` and
-- clearing `balance_due_cents = 0`) and `contact_id`-only reassignment for
-- `contact.merge`.
CREATE FUNCTION invoices_guard_immutable() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    doc_unchanged boolean;
    contact_only_update boolean;
BEGIN
    IF TG_OP = 'DELETE' THEN
        IF OLD.status <> 'draft' THEN
            RAISE EXCEPTION 'cannot delete a % invoice', OLD.status
                USING ERRCODE = 'check_violation',
                      CONSTRAINT = 'invoices_immutable_when_posted';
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
        AND NEW.invoice_number IS NOT DISTINCT FROM OLD.invoice_number
        AND NEW.status IS NOT DISTINCT FROM OLD.status
        AND NEW.issue_date IS NOT DISTINCT FROM OLD.issue_date
        AND NEW.due_date IS NOT DISTINCT FROM OLD.due_date
        AND NEW.currency IS NOT DISTINCT FROM OLD.currency
        AND NEW.default_tax_rate_id IS NOT DISTINCT FROM OLD.default_tax_rate_id
        AND NEW.subtotal_cents IS NOT DISTINCT FROM OLD.subtotal_cents
        AND NEW.discount_cents IS NOT DISTINCT FROM OLD.discount_cents
        AND NEW.tax_cents IS NOT DISTINCT FROM OLD.tax_cents
        AND NEW.total_cents IS NOT DISTINCT FROM OLD.total_cents
        AND NEW.amount_paid_cents IS NOT DISTINCT FROM OLD.amount_paid_cents
        AND NEW.balance_due_cents IS NOT DISTINCT FROM OLD.balance_due_cents
        AND NEW.notes IS NOT DISTINCT FROM OLD.notes
        AND NEW.journal_entry_id IS NOT DISTINCT FROM OLD.journal_entry_id
        AND NEW.posted_at IS NOT DISTINCT FROM OLD.posted_at
        AND NEW.voided_at IS NOT DISTINCT FROM OLD.voided_at
        AND NEW.last_sent_at IS NOT DISTINCT FROM OLD.last_sent_at
        AND NEW.payment_token IS NOT DISTINCT FROM OLD.payment_token
        AND NEW.reminder_policy_id IS NOT DISTINCT FROM OLD.reminder_policy_id
        AND NEW.reminders_paused IS NOT DISTINCT FROM OLD.reminders_paused
        AND NEW.source IS NOT DISTINCT FROM OLD.source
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
        AND NEW.invoice_number IS NOT DISTINCT FROM OLD.invoice_number
        AND NEW.issue_date IS NOT DISTINCT FROM OLD.issue_date
        AND NEW.due_date IS NOT DISTINCT FROM OLD.due_date
        AND NEW.currency IS NOT DISTINCT FROM OLD.currency
        AND NEW.default_tax_rate_id IS NOT DISTINCT FROM OLD.default_tax_rate_id
        AND NEW.subtotal_cents IS NOT DISTINCT FROM OLD.subtotal_cents
        AND NEW.discount_cents IS NOT DISTINCT FROM OLD.discount_cents
        AND NEW.tax_cents IS NOT DISTINCT FROM OLD.tax_cents
        AND NEW.total_cents IS NOT DISTINCT FROM OLD.total_cents
        AND NEW.notes IS NOT DISTINCT FROM OLD.notes
        AND NEW.posted_at IS NOT DISTINCT FROM OLD.posted_at
        AND NEW.created_at IS NOT DISTINCT FROM OLD.created_at;

    IF OLD.status = 'posted' THEN
        -- Transition posted -> void: clears balance_due_cents and stamps voided_at.
        IF NEW.status = 'void'
            AND doc_unchanged
            AND NEW.amount_paid_cents IS NOT DISTINCT FROM OLD.amount_paid_cents
            AND NEW.balance_due_cents = 0
            AND NEW.voided_at IS NOT NULL
        THEN
            RETURN NEW;
        END IF;

        -- Payment, reminder, ledger-link, delivery, and external-sync updates.
        IF NEW.status = 'posted'
            AND doc_unchanged
            AND NEW.voided_at IS NOT DISTINCT FROM OLD.voided_at
        THEN
            RETURN NEW;
        END IF;

        RAISE EXCEPTION 'Posted invoices cannot be modified'
            USING ERRCODE = 'check_violation',
                  CONSTRAINT = 'invoices_immutable_when_posted';
    END IF;

    -- OLD.status = 'void': only external sync metadata and updated_at may change.
    IF OLD.status = 'void'
        AND NEW.status = 'void'
        AND doc_unchanged
        AND NEW.amount_paid_cents IS NOT DISTINCT FROM OLD.amount_paid_cents
        AND NEW.balance_due_cents IS NOT DISTINCT FROM OLD.balance_due_cents
        AND NEW.journal_entry_id IS NOT DISTINCT FROM OLD.journal_entry_id
        AND NEW.voided_at IS NOT DISTINCT FROM OLD.voided_at
        AND NEW.last_sent_at IS NOT DISTINCT FROM OLD.last_sent_at
        AND NEW.payment_token IS NOT DISTINCT FROM OLD.payment_token
        AND NEW.reminder_policy_id IS NOT DISTINCT FROM OLD.reminder_policy_id
        AND NEW.reminders_paused IS NOT DISTINCT FROM OLD.reminders_paused
    THEN
        RETURN NEW;
    END IF;

    RAISE EXCEPTION 'Void invoices cannot be modified'
        USING ERRCODE = 'check_violation',
              CONSTRAINT = 'invoices_immutable_when_void';
END $$;

CREATE TRIGGER invoices_guard_immutable_trigger
    BEFORE UPDATE OR DELETE ON invoices
    FOR EACH ROW
    EXECUTE FUNCTION invoices_guard_immutable();

-- Refuse inserting, updating, or deleting lines belonging to a posted or void
-- invoice.
CREATE FUNCTION invoice_lines_guard_immutable() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    old_inv uuid;
    new_inv uuid;
    target_id uuid;
    parent_status text;
BEGIN
    IF TG_OP <> 'INSERT' THEN old_inv := OLD.invoice_id; END IF;
    IF TG_OP <> 'DELETE' THEN new_inv := NEW.invoice_id; END IF;

    FOR target_id IN
        SELECT DISTINCT v FROM unnest(ARRAY[old_inv, new_inv]) AS v WHERE v IS NOT NULL ORDER BY v
    LOOP
        SELECT status INTO parent_status FROM invoices WHERE id = target_id;
        IF parent_status IS NOT NULL AND parent_status <> 'draft' THEN
            RAISE EXCEPTION 'cannot modify lines of a % invoice', parent_status
                USING ERRCODE = 'check_violation',
                      CONSTRAINT = 'invoice_lines_immutable_when_posted';
        END IF;
    END LOOP;

    IF TG_OP = 'DELETE' THEN RETURN OLD; ELSE RETURN NEW; END IF;
END $$;

CREATE TRIGGER invoice_lines_guard_immutable_trigger
    BEFORE INSERT OR UPDATE OR DELETE ON invoice_lines
    FOR EACH ROW
    EXECUTE FUNCTION invoice_lines_guard_immutable();

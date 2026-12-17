-- Issues #86 and #87: Posted bills, bill lines, gapless bill numbering
-- sequences, posted-bill immutability, AP account setting, and the
-- fixed_assets.purchase_bill_id composite FK seam.
--
-- All new tables are company-scoped and isolated by forced row-level security.
--
-- Design choices:
--   - `normalized_invoice_number` is intentionally NOT stored as a mutable
--     column; it is derived in the domain from `vendor_invoice_number` so no
--     writer can desync it and break immutability.
--   - Status is collapsed to `draft`, `posted`, and `void` (Rails AP-workflow
--     statuses `matched`, `approved`, `partially_paid`, `closed` move to Payvy
--     and map to `posted` on import).
--   - `bill_sequences` carries `dn_prefix` and `dn_next_number` reserved for
--     vendor debit notes (#90).

CREATE TABLE bills (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    contact_id uuid NOT NULL,
    bill_number text CHECK (bill_number IS NULL OR length(trim(bill_number)) BETWEEN 1 AND 100),
    vendor_invoice_number text CHECK (
        vendor_invoice_number IS NULL OR length(trim(vendor_invoice_number)) BETWEEN 1 AND 255
    ),
    status text NOT NULL DEFAULT 'draft' CHECK (status IN ('draft', 'posted', 'void')),
    issue_date date NOT NULL,
    due_date date NOT NULL,
    currency text NOT NULL DEFAULT 'USD' CHECK (currency ~ '^[A-Z]{3}$'),
    po_number text CHECK (po_number IS NULL OR length(trim(po_number)) BETWEEN 1 AND 100),
    subtotal_cents bigint NOT NULL DEFAULT 0,
    tax_cents bigint NOT NULL DEFAULT 0,
    total_cents bigint NOT NULL DEFAULT 0,
    amount_paid_cents bigint NOT NULL DEFAULT 0 CHECK (amount_paid_cents >= 0),
    balance_due_cents bigint NOT NULL DEFAULT 0,
    notes text CHECK (notes IS NULL OR length(notes) <= 10000),
    journal_entry_id uuid,
    posted_at timestamptz,
    voided_at timestamptz,
    external_source text CHECK (external_source IS NULL OR length(trim(external_source)) > 0),
    external_id text CHECK (external_id IS NULL OR length(trim(external_id)) > 0),
    metadata jsonb NOT NULL DEFAULT '{}'::jsonb CHECK (jsonb_typeof(metadata) = 'object'),
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT bills_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT bills_contact_fk FOREIGN KEY (company_id, contact_id)
        REFERENCES contacts (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT bills_journal_entry_fk FOREIGN KEY (company_id, journal_entry_id)
        REFERENCES journal_entries (company_id, id)
        ON DELETE RESTRICT
);

-- Bill numbers are nullable on drafts and unique per company once assigned.
CREATE UNIQUE INDEX bills_company_number_unique
    ON bills (company_id, bill_number)
    WHERE bill_number IS NOT NULL;

-- External identity uniqueness: unique per (company, external_source, external_id)
-- when external_source is set, and per (company, external_id) when NULL.
CREATE UNIQUE INDEX bills_company_external_source_id_unique
    ON bills (company_id, external_source, external_id)
    WHERE external_source IS NOT NULL AND external_id IS NOT NULL;

CREATE UNIQUE INDEX bills_company_external_id_no_source_unique
    ON bills (company_id, external_id)
    WHERE external_source IS NULL AND external_id IS NOT NULL;

CREATE INDEX bills_company_issue_date
    ON bills (company_id, issue_date DESC, created_at DESC, id DESC);

CREATE INDEX bills_company_status
    ON bills (company_id, status, issue_date DESC, id DESC);

CREATE INDEX bills_company_contact
    ON bills (company_id, contact_id);

CREATE INDEX bills_company_due_date
    ON bills (company_id, due_date);

CREATE INDEX bills_company_journal_entry
    ON bills (company_id, journal_entry_id)
    WHERE journal_entry_id IS NOT NULL;

CREATE INDEX bills_company_open
    ON bills (company_id, due_date)
    WHERE balance_due_cents > 0;

SELECT visibooks_enable_rls('bills');

CREATE TABLE bill_lines (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    bill_id uuid NOT NULL,
    position integer NOT NULL DEFAULT 0 CHECK (position >= 0),
    account_id uuid,
    item_id uuid,
    disposition text CHECK (disposition IS NULL OR disposition IN ('stock', 'direct_to_job')),
    description text CHECK (description IS NULL OR length(description) <= 2000),
    quantity numeric(12, 4) NOT NULL DEFAULT 1.0000 CHECK (quantity > 0),
    unit_price_cents bigint NOT NULL CHECK (unit_price_cents >= 0),
    amount_cents bigint NOT NULL,
    tax_rate_id uuid,
    tax_rate_millipercent_snapshot integer CHECK (
        tax_rate_millipercent_snapshot IS NULL OR tax_rate_millipercent_snapshot >= 0
    ),
    tax_amount_cents bigint NOT NULL DEFAULT 0,
    segment_id uuid,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT bill_lines_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT bill_lines_disposition_requires_item CHECK (disposition IS NULL OR item_id IS NOT NULL),
    CONSTRAINT bill_lines_direct_to_job_requires_segment CHECK (
        disposition IS DISTINCT FROM 'direct_to_job' OR segment_id IS NOT NULL
    ),
    CONSTRAINT bill_lines_bill_fk FOREIGN KEY (company_id, bill_id)
        REFERENCES bills (company_id, id)
        ON DELETE CASCADE,
    CONSTRAINT bill_lines_account_fk FOREIGN KEY (company_id, account_id)
        REFERENCES accounts (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT bill_lines_item_fk FOREIGN KEY (company_id, item_id)
        REFERENCES inventory_items (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT bill_lines_tax_rate_fk FOREIGN KEY (company_id, tax_rate_id)
        REFERENCES tax_rates (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT bill_lines_segment_fk FOREIGN KEY (company_id, segment_id)
        REFERENCES segments (company_id, id)
        ON DELETE RESTRICT
);

CREATE INDEX bill_lines_company_bill
    ON bill_lines (company_id, bill_id, position, id);

CREATE INDEX bill_lines_account
    ON bill_lines (company_id, account_id)
    WHERE account_id IS NOT NULL;

CREATE INDEX bill_lines_item
    ON bill_lines (company_id, item_id)
    WHERE item_id IS NOT NULL;

CREATE INDEX bill_lines_tax_rate
    ON bill_lines (company_id, tax_rate_id)
    WHERE tax_rate_id IS NOT NULL;

CREATE INDEX bill_lines_segment
    ON bill_lines (company_id, segment_id)
    WHERE segment_id IS NOT NULL;

SELECT visibooks_enable_rls('bill_lines');

-- Per-company gapless bill numbering sequence (locked FOR UPDATE on post).
-- Debit-note columns (`dn_prefix`, `dn_next_number`) are reserved for #90.
CREATE TABLE bill_sequences (
    company_id uuid PRIMARY KEY REFERENCES companies(id),
    prefix text NOT NULL DEFAULT 'BILL-' CHECK (length(trim(prefix)) BETWEEN 1 AND 32),
    next_number integer NOT NULL DEFAULT 1 CHECK (next_number > 0),
    dn_prefix text NOT NULL DEFAULT 'DN-' CHECK (length(trim(dn_prefix)) BETWEEN 1 AND 32),
    dn_next_number integer NOT NULL DEFAULT 1 CHECK (dn_next_number > 0),
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL
);

SELECT visibooks_enable_rls('bill_sequences');

-- Refuse deleting non-draft bills and refuse changing financial/document fields
-- after posting.
--
-- On a posted bill, only payment progress (`amount_paid_cents`,
-- `balance_due_cents`), `metadata`, `journal_entry_id`, `status` (posted ->
-- void with `voided_at` set and `balance_due_cents = 0`), `updated_at`, and
-- `contact_id`-only reassignment during `contact.merge` may change.
CREATE FUNCTION bills_guard_immutable() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    doc_unchanged boolean;
    contact_only_update boolean;
BEGIN
    IF TG_OP = 'DELETE' THEN
        IF OLD.status <> 'draft' THEN
            RAISE EXCEPTION 'cannot delete a % bill', OLD.status
                USING ERRCODE = 'check_violation',
                      CONSTRAINT = 'bills_immutable_when_posted';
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
        AND NEW.bill_number IS NOT DISTINCT FROM OLD.bill_number
        AND NEW.vendor_invoice_number IS NOT DISTINCT FROM OLD.vendor_invoice_number
        AND NEW.status IS NOT DISTINCT FROM OLD.status
        AND NEW.issue_date IS NOT DISTINCT FROM OLD.issue_date
        AND NEW.due_date IS NOT DISTINCT FROM OLD.due_date
        AND NEW.currency IS NOT DISTINCT FROM OLD.currency
        AND NEW.po_number IS NOT DISTINCT FROM OLD.po_number
        AND NEW.subtotal_cents IS NOT DISTINCT FROM OLD.subtotal_cents
        AND NEW.tax_cents IS NOT DISTINCT FROM OLD.tax_cents
        AND NEW.total_cents IS NOT DISTINCT FROM OLD.total_cents
        AND NEW.amount_paid_cents IS NOT DISTINCT FROM OLD.amount_paid_cents
        AND NEW.balance_due_cents IS NOT DISTINCT FROM OLD.balance_due_cents
        AND NEW.notes IS NOT DISTINCT FROM OLD.notes
        AND NEW.journal_entry_id IS NOT DISTINCT FROM OLD.journal_entry_id
        AND NEW.posted_at IS NOT DISTINCT FROM OLD.posted_at
        AND NEW.voided_at IS NOT DISTINCT FROM OLD.voided_at
        AND NEW.external_source IS NOT DISTINCT FROM OLD.external_source
        AND NEW.external_id IS NOT DISTINCT FROM OLD.external_id
        AND NEW.metadata IS NOT DISTINCT FROM OLD.metadata
        AND NEW.created_at IS NOT DISTINCT FROM OLD.created_at;

    IF contact_only_update THEN
        RETURN NEW;
    END IF;

    doc_unchanged :=
        NEW.id IS NOT DISTINCT FROM OLD.id
        AND NEW.company_id IS NOT DISTINCT FROM OLD.company_id
        AND NEW.contact_id IS NOT DISTINCT FROM OLD.contact_id
        AND NEW.bill_number IS NOT DISTINCT FROM OLD.bill_number
        AND NEW.vendor_invoice_number IS NOT DISTINCT FROM OLD.vendor_invoice_number
        AND NEW.issue_date IS NOT DISTINCT FROM OLD.issue_date
        AND NEW.due_date IS NOT DISTINCT FROM OLD.due_date
        AND NEW.currency IS NOT DISTINCT FROM OLD.currency
        AND NEW.po_number IS NOT DISTINCT FROM OLD.po_number
        AND NEW.subtotal_cents IS NOT DISTINCT FROM OLD.subtotal_cents
        AND NEW.tax_cents IS NOT DISTINCT FROM OLD.tax_cents
        AND NEW.total_cents IS NOT DISTINCT FROM OLD.total_cents
        AND NEW.notes IS NOT DISTINCT FROM OLD.notes
        AND NEW.posted_at IS NOT DISTINCT FROM OLD.posted_at
        AND NEW.external_source IS NOT DISTINCT FROM OLD.external_source
        AND NEW.external_id IS NOT DISTINCT FROM OLD.external_id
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

        -- Allowed post-posting updates: payment progress, metadata, journal link, updated_at.
        IF NEW.status = 'posted'
            AND doc_unchanged
            AND NEW.voided_at IS NOT DISTINCT FROM OLD.voided_at
        THEN
            RETURN NEW;
        END IF;

        RAISE EXCEPTION 'Bills cannot be modified after posting'
            USING ERRCODE = 'check_violation',
                  CONSTRAINT = 'bills_immutable_when_posted';
    END IF;

    -- OLD.status = 'void': only metadata and updated_at may change.
    IF OLD.status = 'void'
        AND NEW.status = 'void'
        AND doc_unchanged
        AND NEW.amount_paid_cents IS NOT DISTINCT FROM OLD.amount_paid_cents
        AND NEW.balance_due_cents IS NOT DISTINCT FROM OLD.balance_due_cents
        AND NEW.journal_entry_id IS NOT DISTINCT FROM OLD.journal_entry_id
        AND NEW.voided_at IS NOT DISTINCT FROM OLD.voided_at
    THEN
        RETURN NEW;
    END IF;

    RAISE EXCEPTION 'Void bills cannot be modified'
        USING ERRCODE = 'check_violation',
              CONSTRAINT = 'bills_immutable_when_void';
END $$;

CREATE TRIGGER bills_guard_immutable_trigger
    BEFORE UPDATE OR DELETE ON bills
    FOR EACH ROW
    EXECUTE FUNCTION bills_guard_immutable();

-- Refuse inserting, updating, or deleting lines belonging to a posted or void bill.
CREATE FUNCTION bill_lines_guard_immutable() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    old_bill uuid;
    new_bill uuid;
    target_id uuid;
    parent_status text;
BEGIN
    IF TG_OP <> 'INSERT' THEN old_bill := OLD.bill_id; END IF;
    IF TG_OP <> 'DELETE' THEN new_bill := NEW.bill_id; END IF;

    FOR target_id IN
        SELECT DISTINCT v FROM unnest(ARRAY[old_bill, new_bill]) AS v WHERE v IS NOT NULL ORDER BY v
    LOOP
        SELECT status INTO parent_status FROM bills WHERE id = target_id;
        IF parent_status IS NOT NULL AND parent_status <> 'draft' THEN
            RAISE EXCEPTION 'cannot modify lines of a % bill', parent_status
                USING ERRCODE = 'check_violation',
                      CONSTRAINT = 'bill_lines_immutable_when_posted';
        END IF;
    END LOOP;

    IF TG_OP = 'DELETE' THEN RETURN OLD; ELSE RETURN NEW; END IF;
END $$;

CREATE TRIGGER bill_lines_guard_immutable_trigger
    BEFORE INSERT OR UPDATE OR DELETE ON bill_lines
    FOR EACH ROW
    EXECUTE FUNCTION bill_lines_guard_immutable();

-- Fulfill the `-- Seam for #86` in fixed_assets: composite FK to bills(company_id, id).
ALTER TABLE fixed_assets
    ADD CONSTRAINT fixed_assets_purchase_bill_fk
        FOREIGN KEY (company_id, purchase_bill_id)
        REFERENCES bills (company_id, id)
        ON DELETE RESTRICT;

CREATE INDEX fixed_assets_company_purchase_bill
    ON fixed_assets (company_id, purchase_bill_id)
    WHERE purchase_bill_id IS NOT NULL;

-- Append Accounts Payable control account setting so bill posting never
-- silently creates an AP account on the fly.
ALTER TABLE company_settings
    ADD COLUMN ap_account_id uuid,
    ADD CONSTRAINT company_settings_ap_account_fk
        FOREIGN KEY (company_id, ap_account_id)
        REFERENCES accounts (company_id, id)
        ON DELETE RESTRICT;

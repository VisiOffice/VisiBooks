-- Issue #90: Vendor debit notes, debit note lines, and append-only debit note
-- applications, plus database-level application-limit invariants across vendor
-- payments (`bill_applications`) and debit notes (`debit_note_applications`).
--
-- All three tables are company-scoped and protected by forced row-level security.
--
-- Design choices:
--   - Debit note numbers (`DN-` + 5-digit counter) share the per-company
--     `bill_sequences` row (`dn_prefix`, `dn_next_number`) created in #86.
--   - `debit_note_applications` are append-only lifecycle records with
--     `applied_on` and explicit voiding (`status = 'voided'`, actor, timestamp,
--     reason), matching `bill_applications` (#88) and `credit_note_applications`
--     (#73) instead of Rails' destructive delete on unapply.

CREATE TABLE debit_notes (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    contact_id uuid NOT NULL,
    debit_note_number text
        CHECK (debit_note_number IS NULL OR length(btrim(debit_note_number)) BETWEEN 1 AND 100),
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
    posted_at timestamptz,
    voided_at timestamptz,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT debit_notes_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT debit_notes_applied_lte_total CHECK (amount_applied_cents <= total_cents),
    CONSTRAINT debit_notes_contact_fk FOREIGN KEY (company_id, contact_id)
        REFERENCES contacts (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT debit_notes_journal_entry_fk FOREIGN KEY (company_id, journal_entry_id)
        REFERENCES journal_entries (company_id, id)
        ON DELETE RESTRICT
);

CREATE UNIQUE INDEX debit_notes_company_number_unique
    ON debit_notes (company_id, debit_note_number)
    WHERE debit_note_number IS NOT NULL;

CREATE INDEX debit_notes_company_issue_date
    ON debit_notes (company_id, issue_date DESC, created_at DESC, id DESC);

CREATE INDEX debit_notes_company_status
    ON debit_notes (company_id, status, issue_date DESC, id DESC);

CREATE INDEX debit_notes_company_contact
    ON debit_notes (company_id, contact_id);

CREATE INDEX debit_notes_company_journal_entry
    ON debit_notes (company_id, journal_entry_id)
    WHERE journal_entry_id IS NOT NULL;

CREATE INDEX debit_notes_company_unapplied
    ON debit_notes (company_id, issue_date)
    WHERE status = 'posted' AND balance_remaining_cents > 0;

SELECT visibooks_enable_rls('debit_notes');

CREATE TABLE debit_note_lines (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    debit_note_id uuid NOT NULL,
    position integer NOT NULL DEFAULT 0 CHECK (position >= 0),
    account_id uuid,
    item_id uuid,
    description text CHECK (description IS NULL OR length(description) <= 2000),
    quantity numeric(12, 4) NOT NULL DEFAULT 1.0000 CHECK (quantity > 0),
    unit_price_cents bigint NOT NULL CHECK (unit_price_cents >= 0),
    amount_cents bigint NOT NULL CHECK (amount_cents >= 0),
    tax_rate_id uuid,
    tax_rate_millipercent_snapshot integer CHECK (
        tax_rate_millipercent_snapshot IS NULL OR tax_rate_millipercent_snapshot >= 0
    ),
    tax_amount_cents bigint NOT NULL DEFAULT 0 CHECK (tax_amount_cents >= 0),
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT debit_note_lines_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT debit_note_lines_debit_note_fk FOREIGN KEY (company_id, debit_note_id)
        REFERENCES debit_notes (company_id, id)
        ON DELETE CASCADE,
    CONSTRAINT debit_note_lines_account_fk FOREIGN KEY (company_id, account_id)
        REFERENCES accounts (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT debit_note_lines_item_fk FOREIGN KEY (company_id, item_id)
        REFERENCES inventory_items (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT debit_note_lines_tax_rate_fk FOREIGN KEY (company_id, tax_rate_id)
        REFERENCES tax_rates (company_id, id)
        ON DELETE RESTRICT
);

CREATE INDEX debit_note_lines_company_debit_note
    ON debit_note_lines (company_id, debit_note_id, position, id);

CREATE INDEX debit_note_lines_account
    ON debit_note_lines (company_id, account_id)
    WHERE account_id IS NOT NULL;

CREATE INDEX debit_note_lines_item
    ON debit_note_lines (company_id, item_id)
    WHERE item_id IS NOT NULL;

CREATE INDEX debit_note_lines_tax_rate
    ON debit_note_lines (company_id, tax_rate_id)
    WHERE tax_rate_id IS NOT NULL;

SELECT visibooks_enable_rls('debit_note_lines');

-- Refuse deleting non-draft debit notes and refuse changing document fields on
-- posted or void debit notes.
--
-- On a posted debit note, only application/ledger tracking fields may change
-- (`amount_applied_cents`, `balance_remaining_cents`, `journal_entry_id`,
-- `updated_at`), plus transitioning `posted -> void` (requiring
-- `amount_applied_cents = 0`, `balance_remaining_cents = 0`, and
-- `voided_at IS NOT NULL`) and `contact_id`-only reassignment for
-- `contact.merge`.
CREATE FUNCTION debit_notes_guard_immutable() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    doc_unchanged boolean;
    contact_only_update boolean;
BEGIN
    IF TG_OP = 'DELETE' THEN
        IF OLD.status <> 'draft' THEN
            RAISE EXCEPTION 'cannot delete a % debit note', OLD.status
                USING ERRCODE = 'check_violation',
                      CONSTRAINT = 'debit_notes_immutable_when_posted';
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
        AND NEW.debit_note_number IS NOT DISTINCT FROM OLD.debit_note_number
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
        AND NEW.posted_at IS NOT DISTINCT FROM OLD.posted_at
        AND NEW.voided_at IS NOT DISTINCT FROM OLD.voided_at
        AND NEW.created_at IS NOT DISTINCT FROM OLD.created_at;

    IF contact_only_update THEN
        RETURN NEW;
    END IF;

    doc_unchanged :=
        NEW.id IS NOT DISTINCT FROM OLD.id
        AND NEW.company_id IS NOT DISTINCT FROM OLD.company_id
        AND NEW.contact_id IS NOT DISTINCT FROM OLD.contact_id
        AND NEW.debit_note_number IS NOT DISTINCT FROM OLD.debit_note_number
        AND NEW.issue_date IS NOT DISTINCT FROM OLD.issue_date
        AND NEW.currency IS NOT DISTINCT FROM OLD.currency
        AND NEW.reason IS NOT DISTINCT FROM OLD.reason
        AND NEW.notes IS NOT DISTINCT FROM OLD.notes
        AND NEW.subtotal_cents IS NOT DISTINCT FROM OLD.subtotal_cents
        AND NEW.tax_cents IS NOT DISTINCT FROM OLD.tax_cents
        AND NEW.total_cents IS NOT DISTINCT FROM OLD.total_cents
        AND NEW.posted_at IS NOT DISTINCT FROM OLD.posted_at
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

        -- Application totals and journal link updates.
        IF NEW.status = 'posted'
            AND doc_unchanged
            AND NEW.voided_at IS NOT DISTINCT FROM OLD.voided_at
        THEN
            RETURN NEW;
        END IF;

        RAISE EXCEPTION 'Posted debit notes cannot be modified'
            USING ERRCODE = 'check_violation',
                  CONSTRAINT = 'debit_notes_immutable_when_posted';
    END IF;

    -- OLD.status = 'void': only updated_at may change.
    IF OLD.status = 'void'
        AND NEW.status = 'void'
        AND doc_unchanged
        AND NEW.amount_applied_cents IS NOT DISTINCT FROM OLD.amount_applied_cents
        AND NEW.balance_remaining_cents IS NOT DISTINCT FROM OLD.balance_remaining_cents
        AND NEW.journal_entry_id IS NOT DISTINCT FROM OLD.journal_entry_id
        AND NEW.voided_at IS NOT DISTINCT FROM OLD.voided_at
    THEN
        RETURN NEW;
    END IF;

    RAISE EXCEPTION 'Void debit notes cannot be modified'
        USING ERRCODE = 'check_violation',
              CONSTRAINT = 'debit_notes_immutable_when_void';
END $$;

CREATE TRIGGER debit_notes_guard_immutable_trigger
    BEFORE UPDATE OR DELETE ON debit_notes
    FOR EACH ROW
    EXECUTE FUNCTION debit_notes_guard_immutable();

-- Refuse inserting, updating, or deleting lines belonging to a posted or void
-- debit note.
CREATE FUNCTION debit_note_lines_guard_immutable() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    old_dn uuid;
    new_dn uuid;
    target_id uuid;
    parent_status text;
BEGIN
    IF TG_OP <> 'INSERT' THEN old_dn := OLD.debit_note_id; END IF;
    IF TG_OP <> 'DELETE' THEN new_dn := NEW.debit_note_id; END IF;

    FOR target_id IN
        SELECT DISTINCT v FROM unnest(ARRAY[old_dn, new_dn]) AS v WHERE v IS NOT NULL ORDER BY v
    LOOP
        SELECT status INTO parent_status FROM debit_notes WHERE id = target_id;
        IF parent_status IS NOT NULL AND parent_status <> 'draft' THEN
            RAISE EXCEPTION 'cannot modify lines of a % debit note', parent_status
                USING ERRCODE = 'check_violation',
                      CONSTRAINT = 'debit_note_lines_immutable_when_posted';
        END IF;
    END LOOP;

    IF TG_OP = 'DELETE' THEN RETURN OLD; ELSE RETURN NEW; END IF;
END $$;

CREATE TRIGGER debit_note_lines_guard_immutable_trigger
    BEFORE INSERT OR UPDATE OR DELETE ON debit_note_lines
    FOR EACH ROW
    EXECUTE FUNCTION debit_note_lines_guard_immutable();

CREATE TABLE debit_note_applications (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    debit_note_id uuid NOT NULL,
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
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT debit_note_applications_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT debit_note_applications_debit_note_fk FOREIGN KEY (company_id, debit_note_id)
        REFERENCES debit_notes (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT debit_note_applications_bill_fk FOREIGN KEY (company_id, bill_id)
        REFERENCES bills (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT debit_note_applications_mutation_decision_fk FOREIGN KEY (company_id, mutation_decision_id)
        REFERENCES mutation_decisions (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT debit_note_applications_created_by_consistency CHECK (
        created_by_id IS NULL OR created_by_kind IN ('person', 'agent')
    ),
    CONSTRAINT debit_note_applications_voided_by_consistency CHECK (
        voided_by_id IS NULL OR voided_by_kind IN ('person', 'agent')
    ),
    CONSTRAINT debit_note_applications_lifecycle_consistency CHECK (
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

CREATE UNIQUE INDEX debit_note_applications_active_dn_bill
    ON debit_note_applications (company_id, debit_note_id, bill_id)
    WHERE status = 'active';

CREATE INDEX debit_note_applications_company_debit_note
    ON debit_note_applications (company_id, debit_note_id);

CREATE INDEX debit_note_applications_company_bill
    ON debit_note_applications (company_id, bill_id);

CREATE INDEX debit_note_applications_company_applied_on_active
    ON debit_note_applications (company_id, applied_on, id)
    WHERE status = 'active';

CREATE INDEX debit_note_applications_company_mutation_decision
    ON debit_note_applications (company_id, mutation_decision_id)
    WHERE mutation_decision_id IS NOT NULL;

SELECT visibooks_enable_rls('debit_note_applications');

-- Debit note applications are append-only lifecycle rows: never deleted,
-- immutable fields never change, and only active -> voided transitions are
-- permitted.
CREATE FUNCTION debit_note_applications_guard_append_only() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        RAISE EXCEPTION 'debit_note_applications rows cannot be deleted; void them instead'
            USING ERRCODE = 'check_violation',
                  CONSTRAINT = 'debit_note_applications_never_deleted';
    END IF;

    IF NEW.id IS DISTINCT FROM OLD.id
        OR NEW.company_id IS DISTINCT FROM OLD.company_id
        OR NEW.debit_note_id IS DISTINCT FROM OLD.debit_note_id
        OR NEW.bill_id IS DISTINCT FROM OLD.bill_id
        OR NEW.amount_cents IS DISTINCT FROM OLD.amount_cents
        OR NEW.applied_on IS DISTINCT FROM OLD.applied_on
        OR NEW.created_by_kind IS DISTINCT FROM OLD.created_by_kind
        OR NEW.created_by_id IS DISTINCT FROM OLD.created_by_id
        OR NEW.mutation_decision_id IS DISTINCT FROM OLD.mutation_decision_id
        OR NEW.created_at IS DISTINCT FROM OLD.created_at
    THEN
        RAISE EXCEPTION 'immutable fields on debit_note_applications cannot be modified'
            USING ERRCODE = 'check_violation',
                  CONSTRAINT = 'debit_note_applications_immutable_fields';
    END IF;

    IF OLD.status = 'voided' THEN
        RAISE EXCEPTION 'voided debit_note_applications cannot be modified'
            USING ERRCODE = 'check_violation',
                  CONSTRAINT = 'debit_note_applications_immutable_when_voided';
    END IF;

    IF NEW.status <> 'voided' THEN
        RAISE EXCEPTION 'debit_note_applications may only transition from active to voided'
            USING ERRCODE = 'check_violation',
                  CONSTRAINT = 'debit_note_applications_invalid_transition';
    END IF;

    RETURN NEW;
END $$;

CREATE TRIGGER debit_note_applications_guard_append_only_trigger
    BEFORE UPDATE OR DELETE ON debit_note_applications
    FOR EACH ROW
    EXECUTE FUNCTION debit_note_applications_guard_append_only();

-- Database invariant: active debit note applications against a debit note
-- cannot exceed the debit note's total.
CREATE FUNCTION enforce_debit_note_applications_limit() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    dn_total bigint;
    applied_sum bigint;
BEGIN
    IF NEW.status <> 'active' THEN
        RETURN NEW;
    END IF;

    SELECT total_cents INTO dn_total
    FROM debit_notes
    WHERE id = NEW.debit_note_id;

    SELECT COALESCE(SUM(amount_cents), 0)::bigint INTO applied_sum
    FROM debit_note_applications
    WHERE debit_note_id = NEW.debit_note_id AND status = 'active';

    IF applied_sum > dn_total THEN
        RAISE EXCEPTION 'active debit applications (%) exceed debit note total (%)',
            applied_sum, dn_total
            USING ERRCODE = 'check_violation',
                  CONSTRAINT = 'debit_note_applications_exceed_total';
    END IF;

    RETURN NEW;
END $$;

CREATE TRIGGER debit_note_applications_limit_trigger
    AFTER INSERT OR UPDATE ON debit_note_applications
    FOR EACH ROW
    EXECUTE FUNCTION enforce_debit_note_applications_limit();

-- Database invariant: active vendor payment applications plus active debit note
-- applications against a bill cannot exceed the bill's total
-- (`paid + debited <= bill.total_cents`).
CREATE FUNCTION enforce_bill_applications_limit() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    bill_total bigint;
    paid_sum bigint;
    debited_sum bigint;
BEGIN
    IF NEW.status <> 'active' THEN
        RETURN NEW;
    END IF;

    SELECT total_cents INTO bill_total
    FROM bills
    WHERE id = NEW.bill_id;

    SELECT COALESCE(SUM(amount_cents), 0)::bigint INTO paid_sum
    FROM bill_applications
    WHERE bill_id = NEW.bill_id AND status = 'active';

    SELECT COALESCE(SUM(amount_cents), 0)::bigint INTO debited_sum
    FROM debit_note_applications
    WHERE bill_id = NEW.bill_id AND status = 'active';

    IF paid_sum + debited_sum > bill_total THEN
        RAISE EXCEPTION 'active payment (%) and debit note (%) applications exceed bill total (%)',
            paid_sum, debited_sum, bill_total
            USING ERRCODE = 'check_violation',
                  CONSTRAINT = 'bill_applications_exceed_total';
    END IF;

    RETURN NEW;
END $$;

CREATE TRIGGER debit_note_applications_bill_limit_trigger
    AFTER INSERT OR UPDATE ON debit_note_applications
    FOR EACH ROW
    EXECUTE FUNCTION enforce_bill_applications_limit();

CREATE TRIGGER bill_applications_bill_limit_trigger
    AFTER INSERT OR UPDATE ON bill_applications
    FOR EACH ROW
    EXECUTE FUNCTION enforce_bill_applications_limit();

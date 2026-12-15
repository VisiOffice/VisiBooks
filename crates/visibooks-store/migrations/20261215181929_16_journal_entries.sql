-- Issue #16: Journal entries and lines (core of the double-entry ledger).
--
-- Both tables hold company-scoped data protected by forced RLS.
-- Database-level invariants:
--   1. Every journal line has side IN ('debit', 'credit') and amount_cents > 0.
--   2. A DEFERRABLE INITIALLY DEFERRED constraint trigger refuses any commit
--      where a posted/reversed entry has fewer than 2 lines or debits <> credits.
--   3. Triggers refuse mutations/deletes on posted or reversed entries (and
--      their lines), except transitioning posted -> reversed with reversed_by_id
--      or updating contact_id (journal.set_contact).
--   4. Triggers bump edit_revision on any entry or line mutation, including
--      direct SQL, sharing the parent row lock with conditional writers.

CREATE TABLE journal_entries (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    period_id uuid NOT NULL REFERENCES periods(id),
    entry_date date NOT NULL,
    memo text,
    status text NOT NULL DEFAULT 'draft' CHECK (status IN ('draft', 'posted', 'reversed')),
    entry_type text NOT NULL DEFAULT 'standard' CHECK (entry_type IN ('standard', 'adjusting', 'closing', 'reversing')),
    source text NOT NULL DEFAULT 'manual' CHECK (source IN ('manual', 'import', 'rule', 'owner_allocation')),
    kind text NOT NULL DEFAULT 'normal' CHECK (kind IN ('normal', 'opening')),
    contact_id uuid,
    created_by uuid REFERENCES people(id),
    posted_at timestamptz,
    reversal_of_id uuid,
    reversed_by_id uuid,
    adjusts_entry_id uuid,
    adjustment_reason text,
    edit_revision bigint NOT NULL DEFAULT 0,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT journal_entries_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT journal_entries_reversal_of_fk FOREIGN KEY (company_id, reversal_of_id)
        REFERENCES journal_entries (company_id, id) DEFERRABLE INITIALLY DEFERRED,
    CONSTRAINT journal_entries_reversed_by_fk FOREIGN KEY (company_id, reversed_by_id)
        REFERENCES journal_entries (company_id, id) DEFERRABLE INITIALLY DEFERRED,
    CONSTRAINT journal_entries_adjusts_entry_fk FOREIGN KEY (company_id, adjusts_entry_id)
        REFERENCES journal_entries (company_id, id) DEFERRABLE INITIALLY DEFERRED,
    CONSTRAINT journal_entries_reversal_not_self CHECK (reversal_of_id IS NULL OR reversal_of_id <> id),
    CONSTRAINT journal_entries_reversed_by_not_self CHECK (reversed_by_id IS NULL OR reversed_by_id <> id),
    CONSTRAINT journal_entries_adjusts_not_self CHECK (adjusts_entry_id IS NULL OR adjusts_entry_id <> id)
);

CREATE UNIQUE INDEX journal_entries_one_opening_per_company
    ON journal_entries (company_id)
    WHERE kind = 'opening';

CREATE INDEX journal_entries_company_date
    ON journal_entries (company_id, entry_date DESC, created_at DESC, id DESC);

CREATE INDEX journal_entries_company_status
    ON journal_entries (company_id, status);

CREATE INDEX journal_entries_period
    ON journal_entries (company_id, period_id);

CREATE INDEX journal_entries_contact
    ON journal_entries (company_id, contact_id)
    WHERE contact_id IS NOT NULL;

CREATE INDEX journal_entries_adjusts
    ON journal_entries (company_id, adjusts_entry_id)
    WHERE adjusts_entry_id IS NOT NULL;

SELECT visibooks_enable_rls('journal_entries');

CREATE TABLE journal_lines (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    journal_entry_id uuid NOT NULL,
    account_id uuid NOT NULL,
    side text NOT NULL CHECK (side IN ('debit', 'credit')),
    amount_cents bigint NOT NULL CHECK (amount_cents > 0),
    memo text,
    position integer NOT NULL DEFAULT 0,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT journal_lines_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT journal_lines_entry_fk FOREIGN KEY (company_id, journal_entry_id)
        REFERENCES journal_entries (company_id, id) ON DELETE CASCADE,
    CONSTRAINT journal_lines_account_fk FOREIGN KEY (company_id, account_id)
        REFERENCES accounts (company_id, id) ON DELETE RESTRICT
);

CREATE INDEX journal_lines_entry
    ON journal_lines (company_id, journal_entry_id, position, id);

CREATE INDEX journal_lines_account
    ON journal_lines (company_id, account_id);

SELECT visibooks_enable_rls('journal_lines');

-- Refuse changes to posted or reversed entries (except posted -> reversed with
-- reversed_by_id, or changing contact_id via journal.set_contact) and refuse
-- deleting any non-draft entry.
CREATE FUNCTION journal_entries_guard_immutable() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        IF OLD.status <> 'draft' THEN
            RAISE EXCEPTION 'posted or reversed journal entries cannot be deleted'
                USING ERRCODE = 'check_violation';
        END IF;
        RETURN OLD;
    END IF;

    IF OLD.status = 'draft' THEN
        RETURN NEW;
    END IF;

    IF NEW.id IS DISTINCT FROM OLD.id
        OR NEW.company_id IS DISTINCT FROM OLD.company_id
        OR NEW.period_id IS DISTINCT FROM OLD.period_id
        OR NEW.entry_date IS DISTINCT FROM OLD.entry_date
        OR NEW.memo IS DISTINCT FROM OLD.memo
        OR NEW.entry_type IS DISTINCT FROM OLD.entry_type
        OR NEW.source IS DISTINCT FROM OLD.source
        OR NEW.kind IS DISTINCT FROM OLD.kind
        OR NEW.created_by IS DISTINCT FROM OLD.created_by
        OR NEW.posted_at IS DISTINCT FROM OLD.posted_at
        OR NEW.reversal_of_id IS DISTINCT FROM OLD.reversal_of_id
        OR NEW.adjusts_entry_id IS DISTINCT FROM OLD.adjusts_entry_id
        OR NEW.adjustment_reason IS DISTINCT FROM OLD.adjustment_reason
        OR NEW.created_at IS DISTINCT FROM OLD.created_at
    THEN
        RAISE EXCEPTION 'posted or reversed journal entries are immutable'
            USING ERRCODE = 'check_violation';
    END IF;

    IF OLD.status = 'posted' THEN
        IF NEW.status = 'reversed' THEN
            IF NEW.reversed_by_id IS NULL THEN
                RAISE EXCEPTION 'reversed journal entry must set reversed_by_id'
                    USING ERRCODE = 'check_violation';
            END IF;
            IF NEW.contact_id IS DISTINCT FROM OLD.contact_id THEN
                RAISE EXCEPTION 'cannot change contact_id while reversing a journal entry'
                    USING ERRCODE = 'check_violation';
            END IF;
            RETURN NEW;
        ELSIF NEW.status = 'posted'
            AND NEW.reversed_by_id IS NOT DISTINCT FROM OLD.reversed_by_id
            AND NEW.contact_id IS DISTINCT FROM OLD.contact_id
        THEN
            RETURN NEW;
        END IF;
    ELSIF OLD.status = 'reversed' THEN
        IF NEW.status = 'reversed'
            AND NEW.reversed_by_id IS NOT DISTINCT FROM OLD.reversed_by_id
            AND NEW.contact_id IS DISTINCT FROM OLD.contact_id
        THEN
            RETURN NEW;
        END IF;
    END IF;

    RAISE EXCEPTION 'posted or reversed journal entries are immutable'
        USING ERRCODE = 'check_violation';
END $$;

CREATE TRIGGER journal_entries_01_guard_immutable
    BEFORE UPDATE OR DELETE ON journal_entries
    FOR EACH ROW EXECUTE FUNCTION journal_entries_guard_immutable();

-- Advance edit_revision on every permitted update to a journal entry.
CREATE FUNCTION journal_entries_bump_revision() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    NEW.edit_revision := OLD.edit_revision + 1;
    RETURN NEW;
END $$;

CREATE TRIGGER journal_entries_02_bump_revision
    BEFORE UPDATE ON journal_entries
    FOR EACH ROW EXECUTE FUNCTION journal_entries_bump_revision();

-- Refuse adding, modifying or deleting lines belonging to non-draft entries.
-- Cascade deletes from a draft parent see parent_status IS NULL and succeed
-- (deleting a non-draft parent is already refused above).
CREATE FUNCTION journal_lines_guard_immutable() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    old_entry uuid;
    new_entry uuid;
    target_id uuid;
    parent_status text;
BEGIN
    IF TG_OP <> 'INSERT' THEN old_entry := OLD.journal_entry_id; END IF;
    IF TG_OP <> 'DELETE' THEN new_entry := NEW.journal_entry_id; END IF;

    FOR target_id IN
        SELECT DISTINCT v FROM unnest(ARRAY[old_entry, new_entry]) AS v WHERE v IS NOT NULL ORDER BY v
    LOOP
        SELECT status INTO parent_status FROM journal_entries WHERE id = target_id;
        IF parent_status IS NOT NULL AND parent_status <> 'draft' THEN
            RAISE EXCEPTION 'cannot modify lines of a % journal entry', parent_status
                USING ERRCODE = 'check_violation';
        END IF;
    END LOOP;

    IF TG_OP = 'DELETE' THEN RETURN OLD; ELSE RETURN NEW; END IF;
END $$;

CREATE TRIGGER journal_lines_01_guard_immutable
    BEFORE INSERT OR UPDATE OR DELETE ON journal_lines
    FOR EACH ROW EXECUTE FUNCTION journal_lines_guard_immutable();

-- Advance the parent entry's edit_revision on any line insert/update/delete,
-- taking the parent row lock in deterministic UUID order.
CREATE FUNCTION journal_lines_bump_entry_revision() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    old_entry uuid;
    new_entry uuid;
    target_id uuid;
BEGIN
    IF TG_OP <> 'INSERT' THEN old_entry := OLD.journal_entry_id; END IF;
    IF TG_OP <> 'DELETE' THEN new_entry := NEW.journal_entry_id; END IF;

    FOR target_id IN
        SELECT DISTINCT v FROM unnest(ARRAY[old_entry, new_entry]) AS v WHERE v IS NOT NULL ORDER BY v
    LOOP
        UPDATE journal_entries SET edit_revision = edit_revision + 1 WHERE id = target_id;
    END LOOP;

    IF TG_OP = 'DELETE' THEN RETURN OLD; ELSE RETURN NEW; END IF;
END $$;

CREATE TRIGGER journal_lines_02_bump_entry_revision
    BEFORE INSERT OR UPDATE OR DELETE ON journal_lines
    FOR EACH ROW EXECUTE FUNCTION journal_lines_bump_entry_revision();

-- Deferred double-entry balance invariant: at COMMIT time, every posted or
-- reversed entry must have at least 2 lines with total debits = total credits > 0.
CREATE FUNCTION journal_entries_check_balanced() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    old_entry uuid;
    new_entry uuid;
    target_id uuid;
    entry_status text;
    line_count bigint;
    debit_total numeric;
    credit_total numeric;
BEGIN
    IF TG_TABLE_NAME = 'journal_entries' THEN
        new_entry := NEW.id;
    ELSE
        IF TG_OP <> 'INSERT' THEN old_entry := OLD.journal_entry_id; END IF;
        IF TG_OP <> 'DELETE' THEN new_entry := NEW.journal_entry_id; END IF;
    END IF;

    FOR target_id IN
        SELECT DISTINCT v FROM unnest(ARRAY[old_entry, new_entry]) AS v WHERE v IS NOT NULL ORDER BY v
    LOOP
        SELECT status INTO entry_status FROM journal_entries WHERE id = target_id;
        IF entry_status IS NULL OR entry_status = 'draft' THEN
            CONTINUE;
        END IF;

        SELECT
            count(*),
            COALESCE(SUM(CASE WHEN side = 'debit' THEN amount_cents ELSE 0 END), 0),
            COALESCE(SUM(CASE WHEN side = 'credit' THEN amount_cents ELSE 0 END), 0)
        INTO line_count, debit_total, credit_total
        FROM journal_lines
        WHERE journal_entry_id = target_id;

        IF line_count < 2 THEN
            RAISE EXCEPTION 'posted journal entry % must have at least 2 lines (found %)',
                target_id, line_count
                USING ERRCODE = 'check_violation';
        END IF;

        IF debit_total <= 0 OR debit_total <> credit_total THEN
            RAISE EXCEPTION 'posted journal entry % is unbalanced: debits %, credits %',
                target_id, debit_total, credit_total
                USING ERRCODE = 'check_violation';
        END IF;
    END LOOP;

    RETURN NULL;
END $$;

CREATE CONSTRAINT TRIGGER journal_entries_must_balance
    AFTER INSERT OR UPDATE ON journal_entries
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW
    WHEN (NEW.status IN ('posted', 'reversed'))
    EXECUTE FUNCTION journal_entries_check_balanced();

CREATE CONSTRAINT TRIGGER journal_lines_entry_must_balance
    AFTER INSERT OR UPDATE OR DELETE ON journal_lines
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW
    EXECUTE FUNCTION journal_entries_check_balanced();

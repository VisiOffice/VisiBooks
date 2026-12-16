-- Issue #67: Allow contact_id-only reassignment on journal_lines of posted or
-- reversed entries (matching journal_entries_guard_immutable), so contact.merge
-- can move line-level contact references without violating ledger immutability.

CREATE OR REPLACE FUNCTION journal_lines_guard_immutable() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    old_entry uuid;
    new_entry uuid;
    target_id uuid;
    parent_status text;
    contact_only_update boolean;
BEGIN
    IF TG_OP <> 'INSERT' THEN old_entry := OLD.journal_entry_id; END IF;
    IF TG_OP <> 'DELETE' THEN new_entry := NEW.journal_entry_id; END IF;

    contact_only_update := TG_OP = 'UPDATE'
        AND NEW.id IS NOT DISTINCT FROM OLD.id
        AND NEW.company_id IS NOT DISTINCT FROM OLD.company_id
        AND NEW.journal_entry_id IS NOT DISTINCT FROM OLD.journal_entry_id
        AND NEW.account_id IS NOT DISTINCT FROM OLD.account_id
        AND NEW.side IS NOT DISTINCT FROM OLD.side
        AND NEW.amount_cents IS NOT DISTINCT FROM OLD.amount_cents
        AND NEW.memo IS NOT DISTINCT FROM OLD.memo
        AND NEW.position IS NOT DISTINCT FROM OLD.position
        AND NEW.created_at IS NOT DISTINCT FROM OLD.created_at
        AND NEW.contact_id IS DISTINCT FROM OLD.contact_id;

    FOR target_id IN
        SELECT DISTINCT v FROM unnest(ARRAY[old_entry, new_entry]) AS v WHERE v IS NOT NULL ORDER BY v
    LOOP
        SELECT status INTO parent_status FROM journal_entries WHERE id = target_id;
        IF parent_status IS NOT NULL AND parent_status <> 'draft' THEN
            IF contact_only_update AND parent_status IN ('posted', 'reversed') THEN
                CONTINUE;
            END IF;
            RAISE EXCEPTION 'cannot modify lines of a % journal entry', parent_status
                USING ERRCODE = 'check_violation';
        END IF;
    END LOOP;

    IF TG_OP = 'DELETE' THEN RETURN OLD; ELSE RETURN NEW; END IF;
END $$;

-- Only bump parent edit_revision on draft entries; posted/reversed entries are
-- immutable except for their own contact_id/reversal transitions.
CREATE OR REPLACE FUNCTION journal_lines_bump_entry_revision() RETURNS trigger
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
        UPDATE journal_entries
        SET edit_revision = edit_revision + 1
        WHERE id = target_id
          AND status = 'draft';
    END LOOP;

    IF TG_OP = 'DELETE' THEN RETURN OLD; ELSE RETURN NEW; END IF;
END $$;

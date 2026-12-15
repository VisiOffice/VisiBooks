-- Issue #18: Linked journal adjustments.
--
-- Adds durable per-company idempotency records (`adjustment_requests`) with
-- tombstone semantics (`ON DELETE SET NULL (journal_entry_id)` when a draft is
-- deleted), enforces linked-adjustment shape on `journal_entries`, and extends
-- `journal_entries_guard_immutable` so an existing adjustment link/reason
-- cannot be changed even while the adjustment is still a draft.

CREATE TABLE adjustment_requests (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    key text NOT NULL CHECK (char_length(key) BETWEEN 1 AND 128 AND key ~ '^[A-Za-z0-9_-]+$'),
    request_digest text NOT NULL CHECK (char_length(btrim(request_digest)) > 0),
    journal_entry_id uuid,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT adjustment_requests_company_key_unique UNIQUE (company_id, key),
    CONSTRAINT adjustment_requests_journal_entry_fk FOREIGN KEY (company_id, journal_entry_id)
        REFERENCES journal_entries (company_id, id) ON DELETE SET NULL (journal_entry_id)
);

CREATE INDEX adjustment_requests_journal_entry
    ON adjustment_requests (company_id, journal_entry_id)
    WHERE journal_entry_id IS NOT NULL;

SELECT visibooks_enable_rls('adjustment_requests');

-- Linked adjustments must always be manual adjusting normal entries with a
-- non-blank reason (1-2000 chars), and non-linked entries must not carry an
-- orphan adjustment_reason.
ALTER TABLE journal_entries
    ADD CONSTRAINT journal_entries_linked_adjustment_shape CHECK (
        (adjusts_entry_id IS NULL AND adjustment_reason IS NULL)
        OR (
            adjusts_entry_id IS NOT NULL
            AND source = 'manual'
            AND entry_type = 'adjusting'
            AND kind = 'normal'
            AND adjustment_reason IS NOT NULL
            AND char_length(btrim(adjustment_reason)) BETWEEN 1 AND 2000
        )
    );

-- Extend the latest journal_entries_guard_immutable() (from #21 csv_uploads)
-- so linked adjustment drafts cannot mutate adjusts_entry_id, adjustment_reason,
-- source, entry_type, or kind once linked.
CREATE OR REPLACE FUNCTION journal_entries_guard_immutable() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    opening_replace_allowed boolean;
    has_other_posted boolean;
BEGIN
    opening_replace_allowed := current_setting('visibooks.allow_opening_replace', true) = 'on';

    IF TG_OP = 'DELETE' THEN
        IF OLD.status <> 'draft' THEN
            IF OLD.kind = 'opening' AND OLD.status = 'posted' AND opening_replace_allowed THEN
                SELECT EXISTS (
                    SELECT 1 FROM journal_entries
                    WHERE company_id = OLD.company_id
                      AND id <> OLD.id
                      AND status IN ('posted', 'reversed')
                ) INTO has_other_posted;

                IF has_other_posted THEN
                    RAISE EXCEPTION 'opening journal entry is locked while other posted entries exist'
                        USING ERRCODE = 'check_violation';
                END IF;
                RETURN OLD;
            END IF;

            RAISE EXCEPTION 'posted or reversed journal entries cannot be deleted'
                USING ERRCODE = 'check_violation';
        END IF;
        RETURN OLD;
    END IF;

    IF OLD.status = 'draft' THEN
        IF OLD.adjusts_entry_id IS NOT NULL THEN
            IF NEW.adjusts_entry_id IS DISTINCT FROM OLD.adjusts_entry_id
                OR NEW.adjustment_reason IS DISTINCT FROM OLD.adjustment_reason
            THEN
                RAISE EXCEPTION 'adjustment link and reason are immutable'
                    USING ERRCODE = 'check_violation';
            END IF;
            IF NEW.source <> 'manual' OR NEW.entry_type <> 'adjusting' OR NEW.kind <> 'normal' THEN
                RAISE EXCEPTION 'linked adjustment must remain a manual adjusting normal entry'
                    USING ERRCODE = 'check_violation';
            END IF;
        END IF;
        RETURN NEW;
    END IF;

    IF OLD.status = 'posted'
        AND OLD.kind = 'opening'
        AND NEW.kind = 'opening'
        AND NEW.status = 'draft'
        AND NEW.posted_at IS NULL
        AND opening_replace_allowed
    THEN
        IF NEW.id IS DISTINCT FROM OLD.id
            OR NEW.company_id IS DISTINCT FROM OLD.company_id
            OR NEW.created_at IS DISTINCT FROM OLD.created_at
            OR NEW.reversal_of_id IS DISTINCT FROM OLD.reversal_of_id
            OR NEW.reversed_by_id IS DISTINCT FROM OLD.reversed_by_id
            OR NEW.adjusts_entry_id IS DISTINCT FROM OLD.adjusts_entry_id
            OR NEW.adjustment_reason IS DISTINCT FROM OLD.adjustment_reason
        THEN
            RAISE EXCEPTION 'posted or reversed journal entries are immutable'
                USING ERRCODE = 'check_violation';
        END IF;

        SELECT EXISTS (
            SELECT 1 FROM journal_entries
            WHERE company_id = OLD.company_id
              AND id <> OLD.id
              AND status IN ('posted', 'reversed')
        ) INTO has_other_posted;

        IF has_other_posted THEN
            RAISE EXCEPTION 'opening journal entry is locked while other posted entries exist'
                USING ERRCODE = 'check_violation';
        END IF;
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
        OR NEW.csv_upload_id IS DISTINCT FROM OLD.csv_upload_id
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

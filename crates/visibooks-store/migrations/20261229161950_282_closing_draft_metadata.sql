-- Issue #282: Closing draft staleness metadata on journal_entries.
--
-- Carries `closing_close_date` and `closing_pl_nets_sha256` onto closing
-- journal entry drafts so `journal.post` can recompute the P&L snapshot
-- through `closing_close_date` and refuse with `closing_entry_stale` if
-- income or expense balances changed before posting.
--
-- Extends the latest `journal_entries_guard_immutable()` (from #18
-- adjustment_requests) to keep closing metadata and entry_type immutable once
-- stamped on a closing draft or posted/reversed entry.

ALTER TABLE journal_entries
    ADD COLUMN closing_close_date date,
    ADD COLUMN closing_pl_nets_sha256 text;

ALTER TABLE journal_entries
    ADD CONSTRAINT journal_entries_closing_metadata_shape CHECK (
        (closing_close_date IS NULL AND closing_pl_nets_sha256 IS NULL)
        OR (
            entry_type = 'closing'
            AND closing_close_date IS NOT NULL
            AND closing_pl_nets_sha256 IS NOT NULL
            AND closing_pl_nets_sha256 ~ '^[0-9a-f]{64}$'
        )
    );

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

        IF OLD.closing_close_date IS NOT NULL OR OLD.closing_pl_nets_sha256 IS NOT NULL THEN
            IF NEW.closing_close_date IS DISTINCT FROM OLD.closing_close_date
                OR NEW.closing_pl_nets_sha256 IS DISTINCT FROM OLD.closing_pl_nets_sha256
            THEN
                RAISE EXCEPTION 'closing entry metadata is immutable'
                    USING ERRCODE = 'check_violation';
            END IF;
            IF NEW.entry_type <> 'closing' THEN
                RAISE EXCEPTION 'closing entry must remain a closing entry'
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
            OR NEW.closing_close_date IS DISTINCT FROM OLD.closing_close_date
            OR NEW.closing_pl_nets_sha256 IS DISTINCT FROM OLD.closing_pl_nets_sha256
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
        OR NEW.closing_close_date IS DISTINCT FROM OLD.closing_close_date
        OR NEW.closing_pl_nets_sha256 IS DISTINCT FROM OLD.closing_pl_nets_sha256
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

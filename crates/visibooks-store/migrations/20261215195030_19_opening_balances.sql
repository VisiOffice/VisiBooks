-- Issue #19: Opening balance versions and narrowly scoped opening-entry
-- replacement guard.
--
-- 1. `opening_balance_versions` records an immutable, numbered lineage snapshot
--    on every opening-balance save. Protected by forced RLS and an append-only
--    trigger that refuses deletes and immutable-column edits, permitting only
--    the single active -> superseded/reset lifecycle transition.
-- 2. `journal_entries_guard_immutable` is extended with a narrowly scoped
--    exception for `kind = 'opening'` entries: only while unlocked (no other
--    posted or reversed entry exists in the same company) and only when the
--    command explicitly sets transaction-local `visibooks.allow_opening_replace = 'on'`,
--    a posted opening entry may either transition back to draft (for atomic
--    line replacement and re-posting inside the same transaction) or be deleted
--    (for start-fresh reset). Non-opening posted entries and locked opening
--    entries remain strictly immutable.

CREATE TABLE opening_balance_versions (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    version_number integer NOT NULL CHECK (version_number >= 1),
    ledger_start_date date NOT NULL,
    journal_entry_reference_id uuid,
    source text NOT NULL CHECK (source IN ('manual', 'csv_import', 'qbo_cutover', 'legacy')),
    lifecycle_status text NOT NULL DEFAULT 'active'
        CHECK (lifecycle_status IN ('active', 'superseded', 'reset')),
    created_by uuid REFERENCES people(id),
    ended_by uuid REFERENCES people(id),
    ended_at timestamptz,
    end_reason text,
    supersedes_id uuid,
    snapshot jsonb NOT NULL DEFAULT '{}'::jsonb,
    evidence jsonb NOT NULL DEFAULT '{}'::jsonb,
    created_at timestamptz NOT NULL,

    CONSTRAINT opening_balance_versions_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT opening_balance_versions_company_number_unique UNIQUE (company_id, version_number),
    CONSTRAINT opening_balance_versions_supersedes_fk FOREIGN KEY (company_id, supersedes_id)
        REFERENCES opening_balance_versions (company_id, id),
    CONSTRAINT opening_balance_versions_supersedes_not_self CHECK (
        supersedes_id IS NULL OR supersedes_id <> id
    ),
    CONSTRAINT opening_balance_versions_lifecycle_consistency CHECK (
        (
            lifecycle_status = 'active'
            AND ended_at IS NULL
            AND ended_by IS NULL
            AND end_reason IS NULL
        )
        OR (
            lifecycle_status IN ('superseded', 'reset')
            AND ended_at IS NOT NULL
            AND end_reason IS NOT NULL
            AND length(trim(end_reason)) > 0
        )
    )
);

CREATE UNIQUE INDEX opening_balance_versions_one_active_per_company
    ON opening_balance_versions (company_id)
    WHERE lifecycle_status = 'active';

CREATE INDEX opening_balance_versions_entry_ref
    ON opening_balance_versions (company_id, journal_entry_reference_id)
    WHERE journal_entry_reference_id IS NOT NULL;

CREATE INDEX opening_balance_versions_supersedes
    ON opening_balance_versions (company_id, supersedes_id)
    WHERE supersedes_id IS NOT NULL;

SELECT visibooks_enable_rls('opening_balance_versions');

CREATE FUNCTION opening_balance_versions_append_only() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        RAISE EXCEPTION 'opening_balance_versions are append-only and cannot be deleted'
            USING ERRCODE = 'check_violation';
    END IF;

    IF NEW.id IS DISTINCT FROM OLD.id
        OR NEW.company_id IS DISTINCT FROM OLD.company_id
        OR NEW.version_number IS DISTINCT FROM OLD.version_number
        OR NEW.ledger_start_date IS DISTINCT FROM OLD.ledger_start_date
        OR NEW.journal_entry_reference_id IS DISTINCT FROM OLD.journal_entry_reference_id
        OR NEW.source IS DISTINCT FROM OLD.source
        OR NEW.created_by IS DISTINCT FROM OLD.created_by
        OR NEW.supersedes_id IS DISTINCT FROM OLD.supersedes_id
        OR NEW.snapshot IS DISTINCT FROM OLD.snapshot
        OR NEW.evidence IS DISTINCT FROM OLD.evidence
        OR NEW.created_at IS DISTINCT FROM OLD.created_at
    THEN
        RAISE EXCEPTION 'opening_balance_versions are append-only; immutable fields cannot be modified'
            USING ERRCODE = 'check_violation';
    END IF;

    IF OLD.lifecycle_status = 'active'
        AND NEW.lifecycle_status IN ('superseded', 'reset')
        AND NEW.ended_at IS NOT NULL
        AND NEW.end_reason IS NOT NULL
        AND length(trim(NEW.end_reason)) > 0
    THEN
        RETURN NEW;
    END IF;

    RAISE EXCEPTION 'opening_balance_versions can only transition once from active to superseded or reset'
        USING ERRCODE = 'check_violation';
END $$;

CREATE TRIGGER opening_balance_versions_01_append_only
    BEFORE UPDATE OR DELETE ON opening_balance_versions
    FOR EACH ROW EXECUTE FUNCTION opening_balance_versions_append_only();

-- Narrowly scoped opening-entry replacement exception on journal_entries.
-- All non-opening posted/reversed entries remain strictly immutable; locked
-- opening entries (when any other posted/reversed entry exists) also remain
-- strictly immutable.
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

-- Issue #21: CSV journal import.
--
-- Stores uploaded CSV files (raw bytes in Postgres up to 10 MB until object
-- storage lands in issue #22) and links imported draft/posted journal entries
-- back to their originating upload for provenance.

CREATE TABLE csv_uploads (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    created_by uuid REFERENCES people(id),
    filename text NOT NULL,
    sha256 text NOT NULL,
    byte_size bigint NOT NULL DEFAULT 0 CHECK (byte_size >= 0 AND byte_size <= 10485760),
    raw_csv bytea CHECK (raw_csv IS NULL OR octet_length(raw_csv) <= 10485760),
    row_count integer NOT NULL DEFAULT 0 CHECK (row_count >= 0),
    entry_count integer NOT NULL DEFAULT 0 CHECK (entry_count >= 0),
    imported_count integer NOT NULL DEFAULT 0 CHECK (imported_count >= 0),
    skipped_count integer NOT NULL DEFAULT 0 CHECK (skipped_count >= 0),
    status text NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'imported', 'cancelled')),
    column_mapping jsonb NOT NULL DEFAULT '{}'::jsonb,
    grouping_mode text NOT NULL DEFAULT 'sequential_balance'
        CHECK (grouping_mode IN ('entry_id', 'sequential_balance', 'per_row_pairs', 'by_date')),
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT csv_uploads_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT csv_uploads_company_sha256_unique UNIQUE (company_id, sha256)
);

CREATE INDEX csv_uploads_company_created
    ON csv_uploads (company_id, created_at DESC, id DESC);

SELECT visibooks_enable_rls('csv_uploads');

ALTER TABLE journal_entries
    ADD COLUMN csv_upload_id uuid,
    ADD CONSTRAINT journal_entries_csv_upload_fk
        FOREIGN KEY (company_id, csv_upload_id)
        REFERENCES csv_uploads (company_id, id) ON DELETE RESTRICT;

CREATE INDEX journal_entries_csv_upload
    ON journal_entries (company_id, csv_upload_id)
    WHERE csv_upload_id IS NOT NULL;

-- Extend the posted/reversed immutability guard to also protect csv_upload_id.
-- Same guard as the opening-balance migration (#19), plus csv_upload_id is
-- immutable once an entry is posted.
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

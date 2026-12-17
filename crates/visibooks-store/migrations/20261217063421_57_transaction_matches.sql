-- Issue #57: Transfer matching between feeds and per-company match window setting.
--
-- 1. Adds `transfer_match_window_days` (default 3, 0..=365) to `company_settings`,
--    replacing the legacy Rails `TRANSFER_MATCHER_WINDOW_DAYS` environment variable.
-- 2. Creates `transaction_matches` (company-scoped, forced RLS) to store
--    suggested, confirmed, rejected, and ended transfer pairs canonically
--    (`left_transaction_id < right_transaction_id`) with durable actor/entry
--    lineage and at-most-one-active-match-per-transaction enforcement.

ALTER TABLE company_settings
    ADD COLUMN transfer_match_window_days integer NOT NULL DEFAULT 3
        CHECK (transfer_match_window_days BETWEEN 0 AND 365);

CREATE TABLE transaction_matches (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    left_transaction_id uuid NOT NULL,
    right_transaction_id uuid NOT NULL,
    match_type text NOT NULL DEFAULT 'transfer'
        CHECK (match_type IN ('transfer')),
    status text NOT NULL DEFAULT 'suggested'
        CHECK (status IN ('suggested', 'confirmed', 'rejected', 'ended')),
    journal_entry_id uuid,
    matched_at timestamptz,
    matched_by_kind text CHECK (matched_by_kind IS NULL OR matched_by_kind IN ('person', 'agent', 'system')),
    matched_by_id uuid,
    rejected_at timestamptz,
    rejected_by_kind text CHECK (rejected_by_kind IS NULL OR rejected_by_kind IN ('person', 'agent', 'system')),
    rejected_by_id uuid,
    ended_at timestamptz,
    ended_by_kind text CHECK (ended_by_kind IS NULL OR ended_by_kind IN ('person', 'agent', 'system')),
    ended_by_id uuid,
    end_reason text CHECK (end_reason IS NULL OR length(btrim(end_reason)) > 0),
    created_by_kind text CHECK (created_by_kind IS NULL OR created_by_kind IN ('person', 'agent', 'system')),
    created_by_id uuid,
    mutation_decision_id uuid,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT transaction_matches_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT transaction_matches_canonical_order CHECK (left_transaction_id < right_transaction_id),
    CONSTRAINT transaction_matches_left_txn_fk FOREIGN KEY (company_id, left_transaction_id)
        REFERENCES imported_transactions (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT transaction_matches_right_txn_fk FOREIGN KEY (company_id, right_transaction_id)
        REFERENCES imported_transactions (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT transaction_matches_journal_entry_fk FOREIGN KEY (company_id, journal_entry_id)
        REFERENCES journal_entries (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT transaction_matches_mutation_decision_fk FOREIGN KEY (company_id, mutation_decision_id)
        REFERENCES mutation_decisions (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT transaction_matches_unique_pair UNIQUE (
        company_id, left_transaction_id, right_transaction_id, match_type
    ),
    CONSTRAINT transaction_matches_created_by_consistency CHECK (
        created_by_id IS NULL OR created_by_kind IN ('person', 'agent')
    ),
    CONSTRAINT transaction_matches_matched_by_consistency CHECK (
        matched_by_id IS NULL OR matched_by_kind IN ('person', 'agent')
    ),
    CONSTRAINT transaction_matches_rejected_by_consistency CHECK (
        rejected_by_id IS NULL OR rejected_by_kind IN ('person', 'agent')
    ),
    CONSTRAINT transaction_matches_ended_by_consistency CHECK (
        ended_by_id IS NULL OR ended_by_kind IN ('person', 'agent')
    ),
    CONSTRAINT transaction_matches_status_consistency CHECK (
        (
            status = 'suggested'
            AND journal_entry_id IS NULL
            AND matched_at IS NULL
            AND rejected_at IS NULL
            AND ended_at IS NULL
            AND end_reason IS NULL
        )
        OR (
            status = 'confirmed'
            AND matched_at IS NOT NULL
            AND rejected_at IS NULL
            AND ended_at IS NULL
            AND end_reason IS NULL
        )
        OR (
            status = 'rejected'
            AND journal_entry_id IS NULL
            AND ended_at IS NULL
            AND end_reason IS NULL
        )
        OR (
            status = 'ended'
            AND ended_at IS NOT NULL
            AND end_reason IS NOT NULL
            AND length(btrim(end_reason)) > 0
        )
    )
);

CREATE UNIQUE INDEX transaction_matches_left_active
    ON transaction_matches (company_id, left_transaction_id)
    WHERE status IN ('suggested', 'confirmed');

CREATE UNIQUE INDEX transaction_matches_right_active
    ON transaction_matches (company_id, right_transaction_id)
    WHERE status IN ('suggested', 'confirmed');

CREATE INDEX transaction_matches_company_created
    ON transaction_matches (company_id, created_at DESC, id DESC);

CREATE INDEX transaction_matches_company_status_created
    ON transaction_matches (company_id, status, created_at DESC, id DESC);

CREATE INDEX transaction_matches_company_journal_entry
    ON transaction_matches (company_id, journal_entry_id)
    WHERE journal_entry_id IS NOT NULL;

CREATE INDEX transaction_matches_company_left
    ON transaction_matches (company_id, left_transaction_id);

CREATE INDEX transaction_matches_company_right
    ON transaction_matches (company_id, right_transaction_id);

SELECT visibooks_enable_rls('transaction_matches');

-- Enforces at most one active (suggested or confirmed) match per imported
-- transaction across both `left_transaction_id` and `right_transaction_id`
-- (preventing a transaction from appearing on the left of one active match
-- and the right of another).
CREATE FUNCTION transaction_matches_guard_single_active() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.status IN ('suggested', 'confirmed') THEN
        IF EXISTS (
            SELECT 1
            FROM transaction_matches m
            WHERE m.company_id = NEW.company_id
              AND m.id <> NEW.id
              AND m.status IN ('suggested', 'confirmed')
              AND (
                  m.left_transaction_id IN (NEW.left_transaction_id, NEW.right_transaction_id)
                  OR m.right_transaction_id IN (NEW.left_transaction_id, NEW.right_transaction_id)
              )
        ) THEN
            RAISE EXCEPTION 'imported transaction already belongs to an active transfer match'
                USING ERRCODE = 'unique_violation', CONSTRAINT = 'transaction_matches_one_active_per_txn';
        END IF;
    END IF;
    RETURN NEW;
END $$;

CREATE TRIGGER transaction_matches_01_guard_single_active
    BEFORE INSERT OR UPDATE ON transaction_matches
    FOR EACH ROW EXECUTE FUNCTION transaction_matches_guard_single_active();

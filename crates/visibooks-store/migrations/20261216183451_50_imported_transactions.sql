-- Issue #50: Imported bank/card transactions and durable posting lineage.
--
-- 1. `imported_transactions` stores every row ingested from any feed (CSV,
--    Mercury, Ramp, Stripe FC, Stripe Balance). Protected by forced RLS,
--    composite same-company foreign keys, core-field immutability (with a
--    narrowly scoped, transaction-local sign-flip exception while pending),
--    status-transition enforcement, and delete protection.
-- 2. `transaction_postings` is the append-only lineage of `journal_entry_id`
--    links per imported transaction: never deleted, at most one active link
--    per row (partial unique index), transitioning at most once from `active`
--    to `reversed` or `voided`.

ALTER TABLE feed_accounts
    ADD CONSTRAINT feed_accounts_company_id_unique UNIQUE (company_id, id);

ALTER TABLE feed_accounts
    ADD CONSTRAINT feed_accounts_company_connection_id_unique UNIQUE (company_id, connection_id, id);

CREATE TABLE imported_transactions (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    connection_id uuid NOT NULL,
    feed_account_id uuid NOT NULL,
    external_id text NOT NULL CHECK (
        length(external_id) BETWEEN 1 AND 255 AND btrim(external_id) <> ''
    ),
    posted_on date NOT NULL,
    description text,
    amount_cents bigint NOT NULL,
    currency text NOT NULL DEFAULT 'USD' CHECK (currency = 'USD'),
    raw_payload jsonb NOT NULL DEFAULT '{}'::jsonb,
    memo text,
    contact_id uuid,
    journal_entry_id uuid,
    batch_ref text CHECK (batch_ref IS NULL OR length(btrim(batch_ref)) > 0),
    status text NOT NULL DEFAULT 'pending'
        CHECK (status IN ('pending', 'categorized', 'matched', 'ignored', 'resolved')),
    resolution_type text CHECK (resolution_type IS NULL OR length(btrim(resolution_type)) > 0),
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT imported_transactions_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT imported_transactions_connection_fk FOREIGN KEY (company_id, connection_id)
        REFERENCES connections (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT imported_transactions_feed_account_fk FOREIGN KEY (company_id, connection_id, feed_account_id)
        REFERENCES feed_accounts (company_id, connection_id, id) ON DELETE RESTRICT,
    CONSTRAINT imported_transactions_contact_fk FOREIGN KEY (company_id, contact_id)
        REFERENCES contacts (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT imported_transactions_journal_entry_fk FOREIGN KEY (company_id, journal_entry_id)
        REFERENCES journal_entries (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT imported_transactions_feed_external_unique UNIQUE (feed_account_id, external_id),
    CONSTRAINT imported_transactions_status_entry_consistency CHECK (
        (status IN ('pending', 'ignored') AND journal_entry_id IS NULL)
        OR (status IN ('categorized', 'matched') AND journal_entry_id IS NOT NULL)
        OR status = 'resolved'
    )
);

CREATE INDEX imported_transactions_company_posted
    ON imported_transactions (company_id, posted_on DESC, created_at DESC, id DESC);

CREATE INDEX imported_transactions_company_status_posted
    ON imported_transactions (company_id, status, posted_on DESC, created_at DESC, id DESC);

CREATE INDEX imported_transactions_company_feed_posted
    ON imported_transactions (company_id, feed_account_id, posted_on DESC, id DESC);

CREATE INDEX imported_transactions_company_connection
    ON imported_transactions (company_id, connection_id);

CREATE INDEX imported_transactions_company_journal_entry
    ON imported_transactions (company_id, journal_entry_id)
    WHERE journal_entry_id IS NOT NULL;

CREATE INDEX imported_transactions_company_contact
    ON imported_transactions (company_id, contact_id)
    WHERE contact_id IS NOT NULL;

CREATE INDEX imported_transactions_company_batch_ref
    ON imported_transactions (company_id, batch_ref)
    WHERE batch_ref IS NOT NULL;

SELECT visibooks_enable_rls('imported_transactions');

CREATE TABLE transaction_postings (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    imported_transaction_id uuid NOT NULL,
    journal_entry_id uuid NOT NULL,
    lifecycle_status text NOT NULL DEFAULT 'active'
        CHECK (lifecycle_status IN ('active', 'reversed', 'voided')),
    created_by_kind text CHECK (created_by_kind IS NULL OR created_by_kind IN ('person', 'agent', 'system')),
    created_by_id uuid,
    ended_by_kind text CHECK (ended_by_kind IS NULL OR ended_by_kind IN ('person', 'agent', 'system')),
    ended_by_id uuid,
    ended_at timestamptz,
    end_reason text,
    mutation_decision_id uuid,
    rule_type text CHECK (rule_type IS NULL OR length(btrim(rule_type)) > 0),
    rule_id uuid,
    rule_version integer CHECK (rule_version IS NULL OR rule_version >= 1),
    rule_version_id uuid,
    evidence jsonb NOT NULL DEFAULT '{}'::jsonb,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT transaction_postings_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT transaction_postings_txn_fk FOREIGN KEY (company_id, imported_transaction_id)
        REFERENCES imported_transactions (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT transaction_postings_mutation_decision_fk FOREIGN KEY (company_id, mutation_decision_id)
        REFERENCES mutation_decisions (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT transaction_postings_created_by_consistency CHECK (
        created_by_id IS NULL OR created_by_kind IN ('person', 'agent')
    ),
    CONSTRAINT transaction_postings_ended_by_consistency CHECK (
        ended_by_id IS NULL OR ended_by_kind IN ('person', 'agent')
    ),
    CONSTRAINT transaction_postings_lifecycle_consistency CHECK (
        (
            lifecycle_status = 'active'
            AND ended_at IS NULL
            AND ended_by_kind IS NULL
            AND ended_by_id IS NULL
            AND end_reason IS NULL
        )
        OR (
            lifecycle_status IN ('reversed', 'voided')
            AND ended_at IS NOT NULL
            AND end_reason IS NOT NULL
            AND length(btrim(end_reason)) > 0
        )
    )
);

CREATE UNIQUE INDEX transaction_postings_one_active_per_transaction
    ON transaction_postings (company_id, imported_transaction_id)
    WHERE lifecycle_status = 'active';

CREATE INDEX transaction_postings_transaction
    ON transaction_postings (company_id, imported_transaction_id, created_at ASC, id ASC);

CREATE INDEX transaction_postings_journal_entry
    ON transaction_postings (company_id, journal_entry_id, created_at ASC, id ASC);

CREATE INDEX transaction_postings_mutation_decision
    ON transaction_postings (company_id, mutation_decision_id)
    WHERE mutation_decision_id IS NOT NULL;

SELECT visibooks_enable_rls('transaction_postings');

-- Core imported fields are immutable after import, except an explicit sign flip
-- while pending gated by transaction-local `visibooks.allow_sign_flip = 'on'`.
-- Status transitions must pass through `pending` (no direct categorized ->
-- ignored, matched -> ignored, etc.), and journal_entry_id cannot be swapped in
-- place without unlinking back to pending first.
CREATE FUNCTION imported_transactions_guard_update() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    sign_flip_allowed boolean;
BEGIN
    IF NEW.id IS DISTINCT FROM OLD.id
        OR NEW.company_id IS DISTINCT FROM OLD.company_id
        OR NEW.connection_id IS DISTINCT FROM OLD.connection_id
        OR NEW.feed_account_id IS DISTINCT FROM OLD.feed_account_id
        OR NEW.external_id IS DISTINCT FROM OLD.external_id
        OR NEW.posted_on IS DISTINCT FROM OLD.posted_on
        OR NEW.description IS DISTINCT FROM OLD.description
        OR NEW.currency IS DISTINCT FROM OLD.currency
        OR NEW.created_at IS DISTINCT FROM OLD.created_at
    THEN
        RAISE EXCEPTION 'imported transaction core fields cannot be changed after import'
            USING ERRCODE = 'check_violation', CONSTRAINT = 'imported_transactions_core_immutable';
    END IF;

    IF NEW.amount_cents IS DISTINCT FROM OLD.amount_cents THEN
        sign_flip_allowed := current_setting('visibooks.allow_sign_flip', true) = 'on';
        IF NOT (
            sign_flip_allowed
            AND OLD.status = 'pending'
            AND NEW.status = 'pending'
            AND NEW.amount_cents = -OLD.amount_cents
        ) THEN
            RAISE EXCEPTION 'imported transaction amount_cents cannot be changed after import except via pending sign flip'
                USING ERRCODE = 'check_violation', CONSTRAINT = 'imported_transactions_core_immutable';
        END IF;
    END IF;

    IF NEW.status IS DISTINCT FROM OLD.status THEN
        IF NOT (OLD.status = 'pending' OR NEW.status = 'pending') THEN
            RAISE EXCEPTION 'invalid imported transaction status transition from % to %', OLD.status, NEW.status
                USING ERRCODE = 'check_violation', CONSTRAINT = 'imported_transactions_status_transition';
        END IF;
    ELSIF OLD.status IN ('categorized', 'matched')
        AND NEW.journal_entry_id IS DISTINCT FROM OLD.journal_entry_id
    THEN
        RAISE EXCEPTION 'cannot change journal_entry_id without unlinking back to pending first'
            USING ERRCODE = 'check_violation', CONSTRAINT = 'imported_transactions_status_transition';
    END IF;

    RETURN NEW;
END $$;

CREATE TRIGGER imported_transactions_01_guard_update
    BEFORE UPDATE ON imported_transactions
    FOR EACH ROW EXECUTE FUNCTION imported_transactions_guard_update();

-- Only pending or ignored imported transactions with zero posting history may be deleted.
CREATE FUNCTION imported_transactions_guard_delete() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF OLD.status NOT IN ('pending', 'ignored') THEN
        RAISE EXCEPTION 'only pending or ignored imported transactions can be deleted (found %)', OLD.status
            USING ERRCODE = 'check_violation', CONSTRAINT = 'imported_transactions_delete_guard';
    END IF;

    IF EXISTS (
        SELECT 1
        FROM transaction_postings
        WHERE company_id = OLD.company_id
          AND imported_transaction_id = OLD.id
    ) THEN
        RAISE EXCEPTION 'imported transactions with posting history cannot be deleted'
            USING ERRCODE = 'check_violation', CONSTRAINT = 'imported_transactions_delete_has_postings';
    END IF;

    RETURN OLD;
END $$;

CREATE TRIGGER imported_transactions_02_guard_delete
    BEFORE DELETE ON imported_transactions
    FOR EACH ROW EXECUTE FUNCTION imported_transactions_guard_delete();

-- Ensure every newly opened posting link points to an existing same-company
-- journal entry, while still permitting deletion of an unlinked draft journal
-- entry without erasing historical voided posting links.
CREATE FUNCTION transaction_postings_check_entry_exists() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF NOT EXISTS (
        SELECT 1
        FROM journal_entries
        WHERE company_id = NEW.company_id
          AND id = NEW.journal_entry_id
    ) THEN
        RAISE EXCEPTION 'transaction_postings references nonexistent journal entry %', NEW.journal_entry_id
            USING ERRCODE = 'foreign_key_violation', CONSTRAINT = 'transaction_postings_journal_entry_fk';
    END IF;
    RETURN NEW;
END $$;

CREATE TRIGGER transaction_postings_01_check_entry_exists
    BEFORE INSERT ON transaction_postings
    FOR EACH ROW EXECUTE FUNCTION transaction_postings_check_entry_exists();

-- Posting links are append-only: never deleted, immutable fields never change,
-- and lifecycle_status transitions at most once from active -> reversed | voided.
CREATE FUNCTION transaction_postings_append_only() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        RAISE EXCEPTION 'transaction_postings are append-only and cannot be deleted'
            USING ERRCODE = 'check_violation', CONSTRAINT = 'transaction_postings_append_only';
    END IF;

    IF NEW.id IS DISTINCT FROM OLD.id
        OR NEW.company_id IS DISTINCT FROM OLD.company_id
        OR NEW.imported_transaction_id IS DISTINCT FROM OLD.imported_transaction_id
        OR NEW.journal_entry_id IS DISTINCT FROM OLD.journal_entry_id
        OR NEW.created_by_kind IS DISTINCT FROM OLD.created_by_kind
        OR NEW.created_by_id IS DISTINCT FROM OLD.created_by_id
        OR NEW.mutation_decision_id IS DISTINCT FROM OLD.mutation_decision_id
        OR NEW.rule_type IS DISTINCT FROM OLD.rule_type
        OR NEW.rule_id IS DISTINCT FROM OLD.rule_id
        OR NEW.rule_version IS DISTINCT FROM OLD.rule_version
        OR NEW.rule_version_id IS DISTINCT FROM OLD.rule_version_id
        OR NEW.evidence IS DISTINCT FROM OLD.evidence
        OR NEW.created_at IS DISTINCT FROM OLD.created_at
    THEN
        RAISE EXCEPTION 'transaction_postings are append-only; immutable fields cannot be modified'
            USING ERRCODE = 'check_violation', CONSTRAINT = 'transaction_postings_append_only';
    END IF;

    IF OLD.lifecycle_status = 'active'
        AND NEW.lifecycle_status IN ('reversed', 'voided')
        AND NEW.ended_at IS NOT NULL
        AND NEW.end_reason IS NOT NULL
        AND length(btrim(NEW.end_reason)) > 0
    THEN
        RETURN NEW;
    END IF;

    RAISE EXCEPTION 'transaction_postings can only transition once from active to reversed or voided'
        USING ERRCODE = 'check_violation', CONSTRAINT = 'transaction_postings_append_only';
END $$;

CREATE TRIGGER transaction_postings_02_append_only
    BEFORE UPDATE OR DELETE ON transaction_postings
    FOR EACH ROW EXECUTE FUNCTION transaction_postings_append_only();

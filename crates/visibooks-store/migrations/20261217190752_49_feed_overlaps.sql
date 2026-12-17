-- Issue #49: CSV-to-live feed overlap review decisions and persisted overlap holds.
--
-- 1. `feed_overlap_decisions` stores one human review decision (`keep` or
--    `exclude`) per incoming live-feed transaction, with an optional
--    `original_transaction_id` (nullified if the CSV original is later deleted)
--    and optional `actor_id` (nullified if the person is later deleted).
--    Constraints enforce:
--    - at most one decision per incoming transaction,
--    - at most one `exclude` decision claiming any given original transaction,
--    - `keep` never carries an original, and `exclude` never points to itself.
-- 2. `feed_overlap_holds` and `feed_overlap_candidates` persist per-row overlap
--    state (`held`, `kept`, or `dirty`) so post-import automation and overlap
--    previews never recompute every candidate set across every feed on each call.
-- 3. Triggers on `imported_transactions`, `feed_accounts`, and
--    `feed_overlap_decisions` keep `feed_overlap_holds` and
--    `feed_overlap_candidates` incrementally in sync within the same company-
--    scoped transaction.

CREATE TABLE feed_overlap_decisions (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    incoming_transaction_id uuid NOT NULL,
    original_transaction_id uuid,
    actor_id uuid REFERENCES people(id) ON DELETE SET NULL,
    decision text NOT NULL CHECK (decision IN ('keep', 'exclude')),
    snapshot_digest text NOT NULL CHECK (snapshot_digest ~ '^[0-9a-f]{64}$'),
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT feed_overlap_decisions_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT feed_overlap_decisions_incoming_fk FOREIGN KEY (company_id, incoming_transaction_id)
        REFERENCES imported_transactions (company_id, id) ON DELETE CASCADE,
    CONSTRAINT feed_overlap_decisions_original_fk FOREIGN KEY (company_id, original_transaction_id)
        REFERENCES imported_transactions (company_id, id) ON DELETE SET NULL (original_transaction_id),
    CONSTRAINT feed_overlap_decisions_valid CHECK (
        (decision = 'keep' AND original_transaction_id IS NULL)
        OR (
            decision = 'exclude'
            AND (
                original_transaction_id IS NULL
                OR original_transaction_id <> incoming_transaction_id
            )
        )
    )
);

CREATE UNIQUE INDEX feed_overlap_decisions_incoming_unique
    ON feed_overlap_decisions (company_id, incoming_transaction_id);

CREATE UNIQUE INDEX feed_overlap_decisions_original_excluded_unique
    ON feed_overlap_decisions (company_id, original_transaction_id)
    WHERE decision = 'exclude' AND original_transaction_id IS NOT NULL;

CREATE INDEX feed_overlap_decisions_actor
    ON feed_overlap_decisions (company_id, actor_id)
    WHERE actor_id IS NOT NULL;

SELECT visibooks_enable_rls('feed_overlap_decisions');

CREATE TABLE feed_overlap_holds (
    company_id uuid NOT NULL REFERENCES companies(id),
    incoming_transaction_id uuid NOT NULL,
    feed_account_id uuid NOT NULL,
    account_id uuid NOT NULL,
    hold_status text NOT NULL DEFAULT 'held'
        CHECK (hold_status IN ('held', 'kept', 'dirty')),
    evidence_digest text CHECK (evidence_digest IS NULL OR evidence_digest ~ '^[0-9a-f]{64}$'),
    updated_at timestamptz NOT NULL,

    PRIMARY KEY (company_id, incoming_transaction_id),
    CONSTRAINT feed_overlap_holds_incoming_fk FOREIGN KEY (company_id, incoming_transaction_id)
        REFERENCES imported_transactions (company_id, id) ON DELETE CASCADE,
    CONSTRAINT feed_overlap_holds_feed_fk FOREIGN KEY (company_id, feed_account_id)
        REFERENCES feed_accounts (company_id, id) ON DELETE CASCADE,
    CONSTRAINT feed_overlap_holds_account_fk FOREIGN KEY (company_id, account_id)
        REFERENCES accounts (company_id, id) ON DELETE CASCADE,
    CONSTRAINT feed_overlap_holds_kept_requires_digest CHECK (
        hold_status <> 'kept' OR evidence_digest IS NOT NULL
    )
);

CREATE INDEX feed_overlap_holds_company_status
    ON feed_overlap_holds (company_id, hold_status);

CREATE INDEX feed_overlap_holds_company_feed
    ON feed_overlap_holds (company_id, feed_account_id);

CREATE INDEX feed_overlap_holds_company_account
    ON feed_overlap_holds (company_id, account_id);

SELECT visibooks_enable_rls('feed_overlap_holds');

CREATE TABLE feed_overlap_candidates (
    company_id uuid NOT NULL REFERENCES companies(id),
    incoming_transaction_id uuid NOT NULL,
    candidate_transaction_id uuid NOT NULL,

    PRIMARY KEY (company_id, incoming_transaction_id, candidate_transaction_id),
    CONSTRAINT feed_overlap_candidates_hold_fk FOREIGN KEY (company_id, incoming_transaction_id)
        REFERENCES feed_overlap_holds (company_id, incoming_transaction_id) ON DELETE CASCADE,
    CONSTRAINT feed_overlap_candidates_candidate_fk FOREIGN KEY (company_id, candidate_transaction_id)
        REFERENCES imported_transactions (company_id, id) ON DELETE CASCADE,
    CONSTRAINT feed_overlap_candidates_distinct CHECK (
        incoming_transaction_id <> candidate_transaction_id
    )
);

CREATE INDEX feed_overlap_candidates_company_candidate
    ON feed_overlap_candidates (company_id, candidate_transaction_id);

SELECT visibooks_enable_rls('feed_overlap_candidates');

CREATE INDEX imported_transactions_overlap_lookup
    ON imported_transactions (company_id, feed_account_id, amount_cents, currency, posted_on)
    WHERE status <> 'ignored' OR resolution_type = 'pre_ledger';

-- Recomputes the persisted hold and candidate list for a single live-feed
-- transaction row within `p_company_id`.
CREATE FUNCTION visibooks_refresh_overlap_hold_for_incoming(
    p_company_id uuid,
    p_incoming_id uuid
) RETURNS void
LANGUAGE plpgsql AS $$
DECLARE
    v_feed_account_id uuid;
    v_account_id uuid;
    v_provider text;
    v_status text;
    v_journal_entry_id uuid;
    v_amount_cents bigint;
    v_currency text;
    v_posted_on date;
    v_updated_at timestamptz;
    v_cand_ids uuid[];
    v_has_keep boolean;
    v_hold_status text;
BEGIN
    SELECT t.feed_account_id,
           fa.account_id,
           c.provider,
           t.status,
           t.journal_entry_id,
           t.amount_cents,
           t.currency,
           t.posted_on,
           t.updated_at
      INTO v_feed_account_id,
           v_account_id,
           v_provider,
           v_status,
           v_journal_entry_id,
           v_amount_cents,
           v_currency,
           v_posted_on,
           v_updated_at
    FROM imported_transactions t
    JOIN feed_accounts fa
      ON fa.company_id = t.company_id
     AND fa.id = t.feed_account_id
    JOIN connections c
      ON c.company_id = t.company_id
     AND c.id = t.connection_id
    WHERE t.company_id = p_company_id
      AND t.id = p_incoming_id;

    IF NOT FOUND
       OR v_provider = 'csv'
       OR v_account_id IS NULL
       OR v_status <> 'pending'
       OR v_journal_entry_id IS NOT NULL
    THEN
        DELETE FROM feed_overlap_holds
        WHERE company_id = p_company_id
          AND incoming_transaction_id = p_incoming_id;
        RETURN;
    END IF;

    SELECT array_agg(orig.id ORDER BY orig.posted_on ASC, orig.id ASC)
      INTO v_cand_ids
    FROM imported_transactions orig
    JOIN feed_accounts orig_fa
      ON orig_fa.company_id = orig.company_id
     AND orig_fa.id = orig.feed_account_id
    JOIN connections orig_c
      ON orig_c.company_id = orig.company_id
     AND orig_c.id = orig.connection_id
    WHERE orig.company_id = p_company_id
      AND orig_c.provider = 'csv'
      AND orig_fa.account_id = v_account_id
      AND orig.amount_cents = v_amount_cents
      AND orig.currency = v_currency
      AND orig.posted_on BETWEEN (v_posted_on - 3) AND (v_posted_on + 3)
      AND (orig.status <> 'ignored' OR orig.resolution_type = 'pre_ledger')
      AND orig.id <> p_incoming_id
      AND NOT EXISTS (
          SELECT 1
          FROM feed_overlap_decisions d
          WHERE d.company_id = p_company_id
            AND d.decision = 'exclude'
            AND d.original_transaction_id = orig.id
            AND d.incoming_transaction_id <> p_incoming_id
      );

    IF v_cand_ids IS NULL OR cardinality(v_cand_ids) = 0 THEN
        DELETE FROM feed_overlap_holds
        WHERE company_id = p_company_id
          AND incoming_transaction_id = p_incoming_id;
        RETURN;
    END IF;

    SELECT EXISTS (
        SELECT 1
        FROM feed_overlap_decisions d
        WHERE d.company_id = p_company_id
          AND d.incoming_transaction_id = p_incoming_id
          AND d.decision = 'keep'
    ) INTO v_has_keep;

    v_hold_status := CASE WHEN v_has_keep THEN 'dirty' ELSE 'held' END;

    INSERT INTO feed_overlap_holds (
        company_id,
        incoming_transaction_id,
        feed_account_id,
        account_id,
        hold_status,
        evidence_digest,
        updated_at
    )
    VALUES (
        p_company_id,
        p_incoming_id,
        v_feed_account_id,
        v_account_id,
        v_hold_status,
        NULL,
        v_updated_at
    )
    ON CONFLICT (company_id, incoming_transaction_id) DO UPDATE
    SET feed_account_id = EXCLUDED.feed_account_id,
        account_id = EXCLUDED.account_id,
        hold_status = EXCLUDED.hold_status,
        evidence_digest = NULL,
        updated_at = EXCLUDED.updated_at;

    DELETE FROM feed_overlap_candidates
    WHERE company_id = p_company_id
      AND incoming_transaction_id = p_incoming_id
      AND NOT (candidate_transaction_id = ANY(v_cand_ids));

    INSERT INTO feed_overlap_candidates (
        company_id,
        incoming_transaction_id,
        candidate_transaction_id
    )
    SELECT p_company_id, p_incoming_id, cand_id
    FROM unnest(v_cand_ids) AS cand_id
    ON CONFLICT (company_id, incoming_transaction_id, candidate_transaction_id) DO NOTHING;
END $$;

-- Refreshes every live-feed hold potentially affected by a CSV transaction row.
CREATE FUNCTION visibooks_refresh_overlap_holds_for_csv_row(
    p_company_id uuid,
    p_csv_txn_id uuid,
    p_account_id uuid,
    p_amount_cents bigint,
    p_currency text,
    p_posted_on date
) RETURNS void
LANGUAGE plpgsql AS $$
DECLARE
    v_live_id uuid;
BEGIN
    FOR v_live_id IN
        SELECT DISTINCT live_id
        FROM (
            SELECT c.incoming_transaction_id AS live_id
            FROM feed_overlap_candidates c
            WHERE c.company_id = p_company_id
              AND c.candidate_transaction_id = p_csv_txn_id
            UNION
            SELECT t.id AS live_id
            FROM imported_transactions t
            JOIN feed_accounts fa
              ON fa.company_id = t.company_id
             AND fa.id = t.feed_account_id
            JOIN connections conn
              ON conn.company_id = t.company_id
             AND conn.id = t.connection_id
            WHERE p_account_id IS NOT NULL
              AND t.company_id = p_company_id
              AND conn.provider <> 'csv'
              AND fa.account_id = p_account_id
              AND t.status = 'pending'
              AND t.journal_entry_id IS NULL
              AND t.amount_cents = p_amount_cents
              AND t.currency = p_currency
              AND t.posted_on BETWEEN (p_posted_on - 3) AND (p_posted_on + 3)
        ) affected
        ORDER BY live_id ASC
    LOOP
        PERFORM visibooks_refresh_overlap_hold_for_incoming(p_company_id, v_live_id);
    END LOOP;
END $$;

CREATE FUNCTION imported_transactions_sync_overlap_holds() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    v_provider text;
    v_account_id uuid;
BEGIN
    IF TG_OP = 'DELETE' THEN
        SELECT c.provider, fa.account_id
          INTO v_provider, v_account_id
        FROM feed_accounts fa
        JOIN connections c
          ON c.company_id = fa.company_id
         AND c.id = fa.connection_id
        WHERE fa.company_id = OLD.company_id
          AND fa.id = OLD.feed_account_id;

        IF v_provider = 'csv' THEN
            PERFORM visibooks_refresh_overlap_holds_for_csv_row(
                OLD.company_id,
                OLD.id,
                v_account_id,
                OLD.amount_cents,
                OLD.currency,
                OLD.posted_on
            );
        END IF;
        RETURN OLD;
    END IF;

    SELECT c.provider, fa.account_id
      INTO v_provider, v_account_id
    FROM feed_accounts fa
    JOIN connections c
      ON c.company_id = fa.company_id
     AND c.id = fa.connection_id
    WHERE fa.company_id = NEW.company_id
      AND fa.id = NEW.feed_account_id;

    IF v_provider IS NULL THEN
        RETURN NEW;
    END IF;

    IF v_provider <> 'csv' THEN
        IF NEW.status <> 'pending' OR NEW.journal_entry_id IS NOT NULL OR v_account_id IS NULL THEN
            DELETE FROM feed_overlap_holds
            WHERE company_id = NEW.company_id
              AND incoming_transaction_id = NEW.id;
        ELSE
            PERFORM visibooks_refresh_overlap_hold_for_incoming(NEW.company_id, NEW.id);
        END IF;
    ELSE
        IF TG_OP = 'INSERT' THEN
            IF v_account_id IS NOT NULL
               AND (NEW.status <> 'ignored' OR NEW.resolution_type = 'pre_ledger')
            THEN
                PERFORM visibooks_refresh_overlap_holds_for_csv_row(
                    NEW.company_id,
                    NEW.id,
                    v_account_id,
                    NEW.amount_cents,
                    NEW.currency,
                    NEW.posted_on
                );
            END IF;
        ELSE
            PERFORM visibooks_refresh_overlap_holds_for_csv_row(
                NEW.company_id,
                NEW.id,
                v_account_id,
                NEW.amount_cents,
                NEW.currency,
                NEW.posted_on
            );
        END IF;
    END IF;

    RETURN NEW;
END $$;

CREATE TRIGGER imported_transactions_03_sync_overlap_holds
    AFTER INSERT OR UPDATE OR DELETE ON imported_transactions
    FOR EACH ROW EXECUTE FUNCTION imported_transactions_sync_overlap_holds();

CREATE FUNCTION feed_accounts_sync_overlap_holds() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    v_provider text;
    v_live_id uuid;
BEGIN
    IF NEW.account_id IS NOT DISTINCT FROM OLD.account_id THEN
        RETURN NEW;
    END IF;

    SELECT c.provider
      INTO v_provider
    FROM connections c
    WHERE c.company_id = NEW.company_id
      AND c.id = NEW.connection_id;

    IF v_provider IS NULL THEN
        RETURN NEW;
    END IF;

    IF v_provider <> 'csv' THEN
        DELETE FROM feed_overlap_holds
        WHERE company_id = NEW.company_id
          AND feed_account_id = NEW.id;

        IF NEW.account_id IS NOT NULL THEN
            FOR v_live_id IN
                SELECT t.id
                FROM imported_transactions t
                WHERE t.company_id = NEW.company_id
                  AND t.feed_account_id = NEW.id
                  AND t.status = 'pending'
                  AND t.journal_entry_id IS NULL
                  AND EXISTS (
                      SELECT 1
                      FROM imported_transactions orig
                      JOIN feed_accounts orig_fa
                        ON orig_fa.company_id = orig.company_id
                       AND orig_fa.id = orig.feed_account_id
                      JOIN connections orig_c
                        ON orig_c.company_id = orig.company_id
                       AND orig_c.id = orig.connection_id
                      WHERE orig.company_id = NEW.company_id
                        AND orig_c.provider = 'csv'
                        AND orig_fa.account_id = NEW.account_id
                        AND orig.amount_cents = t.amount_cents
                        AND orig.currency = t.currency
                        AND orig.posted_on BETWEEN (t.posted_on - 3) AND (t.posted_on + 3)
                        AND (orig.status <> 'ignored' OR orig.resolution_type = 'pre_ledger')
                  )
                ORDER BY t.id ASC
            LOOP
                PERFORM visibooks_refresh_overlap_hold_for_incoming(NEW.company_id, v_live_id);
            END LOOP;
        END IF;
    ELSE
        FOR v_live_id IN
            SELECT DISTINCT live_id
            FROM (
                SELECT h.incoming_transaction_id AS live_id
                FROM feed_overlap_holds h
                WHERE OLD.account_id IS NOT NULL
                  AND h.company_id = NEW.company_id
                  AND h.account_id = OLD.account_id
                UNION
                SELECT t.id AS live_id
                FROM imported_transactions t
                JOIN feed_accounts live_fa
                  ON live_fa.company_id = t.company_id
                 AND live_fa.id = t.feed_account_id
                JOIN connections live_c
                  ON live_c.company_id = t.company_id
                 AND live_c.id = t.connection_id
                WHERE NEW.account_id IS NOT NULL
                  AND t.company_id = NEW.company_id
                  AND live_c.provider <> 'csv'
                  AND live_fa.account_id = NEW.account_id
                  AND t.status = 'pending'
                  AND t.journal_entry_id IS NULL
                  AND EXISTS (
                      SELECT 1
                      FROM imported_transactions csv_t
                      WHERE csv_t.company_id = NEW.company_id
                        AND csv_t.feed_account_id = NEW.id
                        AND csv_t.amount_cents = t.amount_cents
                        AND csv_t.currency = t.currency
                        AND csv_t.posted_on BETWEEN (t.posted_on - 3) AND (t.posted_on + 3)
                        AND (csv_t.status <> 'ignored' OR csv_t.resolution_type = 'pre_ledger')
                  )
            ) affected
            ORDER BY live_id ASC
        LOOP
            PERFORM visibooks_refresh_overlap_hold_for_incoming(NEW.company_id, v_live_id);
        END LOOP;
    END IF;

    RETURN NEW;
END $$;

CREATE TRIGGER feed_accounts_02_sync_overlap_holds
    AFTER UPDATE OF account_id ON feed_accounts
    FOR EACH ROW EXECUTE FUNCTION feed_accounts_sync_overlap_holds();

CREATE FUNCTION feed_overlap_decisions_sync_holds() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    v_other_live_id uuid;
    v_orig_account_id uuid;
    v_orig_amount_cents bigint;
    v_orig_currency text;
    v_orig_posted_on date;
    v_released_orig_id uuid;
    v_claimed_orig_id uuid;
    v_company_id uuid;
BEGIN
    v_company_id := CASE WHEN TG_OP = 'DELETE' THEN OLD.company_id ELSE NEW.company_id END;

    -- 1. If an exclusion released a previously claimed original, re-expose that
    --    original to any matching pending live rows.
    IF (TG_OP = 'DELETE' AND OLD.decision = 'exclude' AND OLD.original_transaction_id IS NOT NULL)
       OR (
           TG_OP = 'UPDATE'
           AND OLD.decision = 'exclude'
           AND OLD.original_transaction_id IS NOT NULL
           AND (NEW.decision <> 'exclude' OR NEW.original_transaction_id IS DISTINCT FROM OLD.original_transaction_id)
       )
    THEN
        v_released_orig_id := OLD.original_transaction_id;
        SELECT fa.account_id, t.amount_cents, t.currency, t.posted_on
          INTO v_orig_account_id, v_orig_amount_cents, v_orig_currency, v_orig_posted_on
        FROM imported_transactions t
        JOIN feed_accounts fa
          ON fa.company_id = t.company_id
         AND fa.id = t.feed_account_id
        WHERE t.company_id = v_company_id
          AND t.id = v_released_orig_id;

        IF FOUND THEN
            PERFORM visibooks_refresh_overlap_holds_for_csv_row(
                v_company_id,
                v_released_orig_id,
                v_orig_account_id,
                v_orig_amount_cents,
                v_orig_currency,
                v_orig_posted_on
            );
        END IF;
    END IF;

    -- 2. If an exclusion claimed an original, remove it from every other live
    --    row's candidate list and refresh their holds.
    IF TG_OP IN ('INSERT', 'UPDATE')
       AND NEW.decision = 'exclude'
       AND NEW.original_transaction_id IS NOT NULL
    THEN
        v_claimed_orig_id := NEW.original_transaction_id;
        FOR v_other_live_id IN
            SELECT c.incoming_transaction_id
            FROM feed_overlap_candidates c
            WHERE c.company_id = v_company_id
              AND c.candidate_transaction_id = v_claimed_orig_id
              AND c.incoming_transaction_id <> NEW.incoming_transaction_id
            ORDER BY c.incoming_transaction_id ASC
        LOOP
            PERFORM visibooks_refresh_overlap_hold_for_incoming(v_company_id, v_other_live_id);
        END LOOP;
    END IF;

    -- 3. Update the incoming row's own hold state.
    IF TG_OP = 'DELETE' THEN
        PERFORM visibooks_refresh_overlap_hold_for_incoming(OLD.company_id, OLD.incoming_transaction_id);
        RETURN OLD;
    END IF;

    IF NEW.decision = 'keep' THEN
        UPDATE feed_overlap_holds
        SET hold_status = CASE
                WHEN evidence_digest = NEW.snapshot_digest THEN 'kept'
                ELSE 'dirty'
            END,
            updated_at = NEW.updated_at
        WHERE company_id = NEW.company_id
          AND incoming_transaction_id = NEW.incoming_transaction_id;

        IF NOT FOUND THEN
            PERFORM visibooks_refresh_overlap_hold_for_incoming(NEW.company_id, NEW.incoming_transaction_id);
        END IF;
    ELSE
        DELETE FROM feed_overlap_holds
        WHERE company_id = NEW.company_id
          AND incoming_transaction_id = NEW.incoming_transaction_id;
    END IF;

    RETURN NEW;
END $$;

CREATE TRIGGER feed_overlap_decisions_01_sync_holds
    AFTER INSERT OR DELETE OR UPDATE OF decision, original_transaction_id, snapshot_digest
    ON feed_overlap_decisions
    FOR EACH ROW EXECUTE FUNCTION feed_overlap_decisions_sync_holds();

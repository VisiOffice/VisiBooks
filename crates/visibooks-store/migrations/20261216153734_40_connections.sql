-- Issue #40: Bank connections, encrypted credentials, feed accounts, and
-- cross-company global link uniqueness.
--
-- Every company-owned table (`connections`, `connection_credentials`,
-- `feed_accounts`) carries `company_id` and forced row-level security.
-- `feed_account_links` is a minimal global uniqueness registry keyed by
-- `(provider, external_account_id)` with no `company_id` so the same provider
-- account cannot be linked twice across companies without disclosing anything
-- about the owning company.

CREATE TABLE connections (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    name text NOT NULL CHECK (length(name) BETWEEN 1 AND 200 AND btrim(name) <> ''),
    provider text NOT NULL CHECK (provider IN ('csv', 'stripe_fc', 'mercury', 'ramp', 'stripe_balance')),
    status text NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'disabled', 'error', 'pending_data')),
    external_ref text CHECK (
        external_ref IS NULL
        OR (length(external_ref) BETWEEN 1 AND 255 AND btrim(external_ref) <> '')
    ),
    last_synced_at timestamptz,
    last_error text,
    features jsonb NOT NULL DEFAULT '{"feed": true}'::jsonb CHECK (jsonb_typeof(features) = 'object'),
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT connections_company_id_unique UNIQUE (company_id, id)
);

CREATE UNIQUE INDEX connections_company_external_ref_unique
    ON connections (company_id, external_ref)
    WHERE external_ref IS NOT NULL;

CREATE UNIQUE INDEX connections_one_csv_per_company
    ON connections (company_id)
    WHERE provider = 'csv';

CREATE INDEX connections_company_provider
    ON connections (company_id, provider);

CREATE FUNCTION connections_guard_immutable_fields() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.provider <> OLD.provider THEN
        RAISE EXCEPTION 'connection provider cannot be changed' USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.company_id <> OLD.company_id THEN
        RAISE EXCEPTION 'connection company_id cannot be changed' USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END $$;

CREATE TRIGGER connections_guard_immutable_fields
    BEFORE UPDATE ON connections
    FOR EACH ROW EXECUTE FUNCTION connections_guard_immutable_fields();

SELECT visibooks_enable_rls('connections');

-- Encrypted provider credentials, stored separately from connection metadata so
-- ordinary queries never touch ciphertext. Plaintext never enters Postgres.
CREATE TABLE connection_credentials (
    connection_id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    ciphertext bytea NOT NULL CHECK (octet_length(ciphertext) > 0),
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT connection_credentials_connection_fk FOREIGN KEY (company_id, connection_id)
        REFERENCES connections (company_id, id)
        ON DELETE CASCADE
);

SELECT visibooks_enable_rls('connection_credentials');

CREATE TABLE feed_accounts (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    connection_id uuid NOT NULL,
    external_account_id text NOT NULL CHECK (
        length(external_account_id) BETWEEN 1 AND 255 AND btrim(external_account_id) <> ''
    ),
    account_id uuid,
    name text NOT NULL CHECK (length(name) BETWEEN 1 AND 200 AND btrim(name) <> ''),
    kind text NOT NULL CHECK (kind IN ('bank', 'credit_card')),
    mask text CHECK (mask IS NULL OR length(mask) <= 32),
    currency text NOT NULL DEFAULT 'USD' CHECK (currency = 'USD'),
    balance_cents bigint,
    balance_as_of timestamptz,
    balance_error text,
    reconnected_at timestamptz,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT feed_accounts_connection_fk FOREIGN KEY (company_id, connection_id)
        REFERENCES connections (company_id, id)
        ON DELETE CASCADE,
    CONSTRAINT feed_accounts_account_fk FOREIGN KEY (company_id, account_id)
        REFERENCES accounts (company_id, id),
    CONSTRAINT feed_accounts_connection_external_unique UNIQUE (connection_id, external_account_id)
);

CREATE INDEX feed_accounts_company_connection
    ON feed_accounts (company_id, connection_id);

CREATE INDEX feed_accounts_company_account
    ON feed_accounts (company_id, account_id)
    WHERE account_id IS NOT NULL;

-- Bank feeds map only to asset accounts; credit card feeds only to liability accounts.
CREATE FUNCTION feed_accounts_check_account_type() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    v_account_type text;
BEGIN
    IF NEW.account_id IS NULL THEN
        RETURN NEW;
    END IF;

    SELECT account_type INTO v_account_type
    FROM accounts
    WHERE id = NEW.account_id AND company_id = NEW.company_id;

    IF v_account_type IS NULL THEN
        -- Let the composite foreign key report the missing/cross-company account.
        RETURN NEW;
    END IF;

    IF NEW.kind = 'bank' AND v_account_type <> 'asset' THEN
        RAISE EXCEPTION 'bank feed account must map to an asset account'
            USING ERRCODE = 'check_violation', CONSTRAINT = 'feed_accounts_kind_account_type';
    END IF;

    IF NEW.kind = 'credit_card' AND v_account_type <> 'liability' THEN
        RAISE EXCEPTION 'credit_card feed account must map to a liability account'
            USING ERRCODE = 'check_violation', CONSTRAINT = 'feed_accounts_kind_account_type';
    END IF;

    RETURN NEW;
END $$;

CREATE TRIGGER feed_accounts_check_account_type
    BEFORE INSERT OR UPDATE OF account_id, kind ON feed_accounts
    FOR EACH ROW EXECUTE FUNCTION feed_accounts_check_account_type();

-- Keep the feed/account-type invariant intact if a mapped GL account's type is edited later.
CREATE FUNCTION accounts_guard_mapped_feed_kind() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.account_type = OLD.account_type THEN
        RETURN NEW;
    END IF;

    IF EXISTS (
        SELECT 1
        FROM feed_accounts
        WHERE company_id = NEW.company_id
          AND account_id = NEW.id
          AND (
              (kind = 'bank' AND NEW.account_type <> 'asset')
              OR (kind = 'credit_card' AND NEW.account_type <> 'liability')
          )
    ) THEN
        RAISE EXCEPTION 'cannot change account_type while mapped to an incompatible feed account'
            USING ERRCODE = 'check_violation', CONSTRAINT = 'feed_accounts_kind_account_type';
    END IF;

    RETURN NEW;
END $$;

CREATE TRIGGER accounts_guard_mapped_feed_kind
    BEFORE UPDATE OF account_type ON accounts
    FOR EACH ROW EXECUTE FUNCTION accounts_guard_mapped_feed_kind();

SELECT visibooks_enable_rls('feed_accounts');

-- Global cross-company uniqueness registry for provider account ids.
-- Intentionally has no `company_id` and no RLS: it stores only the opaque
-- `(provider, external_account_id) -> feed_account_id` claim so concurrent
-- links across companies cannot both succeed, without revealing which company
-- owns an existing link.
CREATE TABLE feed_account_links (
    provider text NOT NULL CHECK (provider IN ('csv', 'stripe_fc', 'mercury', 'ramp', 'stripe_balance')),
    external_account_id text NOT NULL CHECK (
        length(external_account_id) BETWEEN 1 AND 255 AND btrim(external_account_id) <> ''
    ),
    feed_account_id uuid NOT NULL UNIQUE REFERENCES feed_accounts(id) ON DELETE CASCADE,
    PRIMARY KEY (provider, external_account_id)
);

CREATE FUNCTION feed_accounts_sync_global_link() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    v_provider text;
BEGIN
    IF TG_OP = 'UPDATE'
       AND NEW.connection_id = OLD.connection_id
       AND NEW.external_account_id = OLD.external_account_id
    THEN
        RETURN NEW;
    END IF;

    SELECT provider INTO STRICT v_provider
    FROM connections
    WHERE id = NEW.connection_id AND company_id = NEW.company_id;

    -- Serialize concurrent links for the same (provider, external_account_id)
    -- across all companies for the duration of this transaction.
    PERFORM pg_advisory_xact_lock(
        hashtextextended('visibooks-feed-link:' || v_provider || ':' || NEW.external_account_id, 0)
    );

    IF TG_OP = 'INSERT' THEN
        INSERT INTO feed_account_links (provider, external_account_id, feed_account_id)
        VALUES (v_provider, NEW.external_account_id, NEW.id);
    ELSE
        UPDATE feed_account_links
        SET provider = v_provider,
            external_account_id = NEW.external_account_id
        WHERE feed_account_id = NEW.id;
    END IF;

    RETURN NEW;
END $$;

CREATE TRIGGER feed_accounts_sync_global_link
    AFTER INSERT OR UPDATE OF connection_id, external_account_id ON feed_accounts
    FOR EACH ROW EXECUTE FUNCTION feed_accounts_sync_global_link();

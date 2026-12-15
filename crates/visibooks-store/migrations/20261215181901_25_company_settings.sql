-- Issue #25: Company-wide settings and receipt inbox tokens.
--
-- `company_settings` holds only company-wide ledger, AI and agent-pause
-- settings (one row per company, created lazily on first write). Feature-
-- specific settings (receivables, Stripe, payroll, etc.) belong to their own
-- tables when those features land.
--
-- `inbox_tokens` keeps each receipt inbox token (readable by the company so the
-- address can be shown again) and its SHA-256 hash for inbound lookups. Forced RLS isolates both tables by
-- `company_id`; `inbox_tokens` also has a narrow SELECT-only policy so inbound
-- email routing (`company_for_inbox_token`) can resolve an exact active token
-- hash to its company without scanning every company.

CREATE TABLE company_settings (
    company_id uuid PRIMARY KEY REFERENCES companies(id),
    default_basis text NOT NULL DEFAULT 'accrual' CHECK (default_basis IN ('accrual', 'cash')),
    books_kept_elsewhere boolean NOT NULL DEFAULT false,
    ai_enabled boolean NOT NULL DEFAULT false,
    ai_categorization_enabled boolean NOT NULL DEFAULT false,
    ai_narratives_enabled boolean NOT NULL DEFAULT false,
    agents_paused boolean NOT NULL DEFAULT false,
    agents_paused_by uuid REFERENCES people(id),
    agents_paused_at timestamptz,
    segmentation_enabled boolean NOT NULL DEFAULT false,
    require_full_classification boolean NOT NULL DEFAULT false,
    ledger_start_date date,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT company_settings_agents_paused_consistency CHECK (
        (NOT agents_paused AND agents_paused_at IS NULL AND agents_paused_by IS NULL)
        OR (agents_paused AND agents_paused_at IS NOT NULL)
    )
);

SELECT visibooks_enable_rls('company_settings');

CREATE TABLE inbox_tokens (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    token_hash bytea NOT NULL UNIQUE,
    -- The token itself, so the company can read its receipts address again. It only
    -- lets someone send documents into the inbox; lookups go by token_hash.
    token text,
    created_by uuid REFERENCES people(id),
    created_at timestamptz NOT NULL,
    revoked_at timestamptz
);

CREATE UNIQUE INDEX inbox_tokens_one_active_per_company
    ON inbox_tokens (company_id)
    WHERE revoked_at IS NULL;

SELECT visibooks_enable_rls('inbox_tokens');

CREATE POLICY inbox_token_hash_lookup ON inbox_tokens
    FOR SELECT
    USING (
        CASE
            WHEN current_setting('visibooks.inbox_token_hash', true) ~ '^[0-9a-f]{64}$'
            THEN token_hash = decode(current_setting('visibooks.inbox_token_hash', true), 'hex')
                 AND revoked_at IS NULL
            ELSE false
        END
    );

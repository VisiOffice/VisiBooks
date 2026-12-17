-- Issue #52: Categorization rules and immutable content-addressed rule versions.
--
-- 1. `categorization_rules` matches pending imported bank/card transactions by
--    case-insensitive description substring, optional feed account, and
--    absolute-amount rules (`any`, `equals`, `between`) to categorize or ignore
--    them. Company-scoped with forced RLS; never deleted (deactivated instead).
--    Personal-ledger `assign` rules belong to Phase 5 and are intentionally
--    omitted here.
-- 2. `rule_versions` stores immutable, content-addressed snapshots of every
--    rule definition (SHA-256 of canonical JSON). Version numbers increment
--    only when the digest changes. Postings (`transaction_postings.rule_version_id`)
--    and rule-ignore events point at the exact version applied.

CREATE TABLE categorization_rules (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    name text NOT NULL CHECK (length(btrim(name)) > 0),
    description_pattern text NOT NULL CHECK (length(btrim(description_pattern)) > 0),
    rule_action text NOT NULL DEFAULT 'categorize'
        CHECK (rule_action IN ('categorize', 'ignore')),
    amount_match text NOT NULL DEFAULT 'any'
        CHECK (amount_match IN ('any', 'equals', 'between')),
    amount_value_cents bigint,
    amount_max_cents bigint,
    category_account_id uuid,
    feed_account_id uuid,
    contact_id uuid,
    active boolean NOT NULL DEFAULT true,
    auto_apply boolean NOT NULL DEFAULT false,
    applied_count integer NOT NULL DEFAULT 0 CHECK (applied_count >= 0),
    current_rule_version_id uuid,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT categorization_rules_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT categorization_rules_category_account_fk FOREIGN KEY (company_id, category_account_id)
        REFERENCES accounts (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT categorization_rules_feed_account_fk FOREIGN KEY (company_id, feed_account_id)
        REFERENCES feed_accounts (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT categorization_rules_contact_fk FOREIGN KEY (company_id, contact_id)
        REFERENCES contacts (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT categorization_rules_action_category_consistency CHECK (
        (rule_action = 'categorize' AND category_account_id IS NOT NULL)
        OR (rule_action = 'ignore' AND category_account_id IS NULL)
    ),
    CONSTRAINT categorization_rules_amount_match_consistency CHECK (
        (
            amount_match = 'any'
            AND amount_value_cents IS NULL
            AND amount_max_cents IS NULL
        )
        OR (
            amount_match = 'equals'
            AND amount_value_cents IS NOT NULL
            AND amount_value_cents >= 0
            AND amount_max_cents IS NULL
        )
        OR (
            amount_match = 'between'
            AND (amount_value_cents IS NOT NULL OR amount_max_cents IS NOT NULL)
            AND (amount_value_cents IS NULL OR amount_value_cents >= 0)
            AND (amount_max_cents IS NULL OR amount_max_cents >= 0)
            AND (
                amount_value_cents IS NULL
                OR amount_max_cents IS NULL
                OR amount_value_cents <= amount_max_cents
            )
        )
    )
);

CREATE INDEX categorization_rules_company_created
    ON categorization_rules (company_id, created_at DESC, id DESC);

CREATE INDEX categorization_rules_company_auto_apply
    ON categorization_rules (company_id, created_at ASC, id ASC)
    WHERE active = true AND auto_apply = true;

CREATE INDEX categorization_rules_company_feed_account
    ON categorization_rules (company_id, feed_account_id)
    WHERE feed_account_id IS NOT NULL;

CREATE INDEX categorization_rules_company_category_account
    ON categorization_rules (company_id, category_account_id)
    WHERE category_account_id IS NOT NULL;

CREATE INDEX categorization_rules_company_contact
    ON categorization_rules (company_id, contact_id)
    WHERE contact_id IS NOT NULL;

SELECT visibooks_enable_rls('categorization_rules');

CREATE FUNCTION categorization_rules_no_delete() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'categorization_rules cannot be deleted; deactivate instead'
        USING ERRCODE = 'check_violation', CONSTRAINT = 'categorization_rules_no_delete';
END $$;

CREATE TRIGGER categorization_rules_01_no_delete
    BEFORE DELETE ON categorization_rules
    FOR EACH ROW EXECUTE FUNCTION categorization_rules_no_delete();

CREATE TABLE rule_versions (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    rule_id uuid NOT NULL,
    version_number integer NOT NULL CHECK (version_number >= 1),
    definition_sha256 text NOT NULL CHECK (definition_sha256 ~ '^[0-9a-f]{64}$'),
    snapshot jsonb NOT NULL DEFAULT '{}'::jsonb,
    evidence jsonb NOT NULL DEFAULT '{}'::jsonb,
    source text NOT NULL CHECK (length(btrim(source)) > 0),
    created_by uuid REFERENCES people(id),
    created_at timestamptz NOT NULL,

    CONSTRAINT rule_versions_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT rule_versions_rule_fk FOREIGN KEY (company_id, rule_id)
        REFERENCES categorization_rules (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT rule_versions_number_unique UNIQUE (company_id, rule_id, version_number),
    CONSTRAINT rule_versions_sha_unique UNIQUE (company_id, rule_id, definition_sha256)
);

CREATE INDEX rule_versions_rule_number
    ON rule_versions (company_id, rule_id, version_number DESC, id DESC);

SELECT visibooks_enable_rls('rule_versions');

CREATE FUNCTION rule_versions_immutable() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'rule_versions are immutable and append-only'
        USING ERRCODE = 'check_violation', CONSTRAINT = 'rule_versions_immutable';
END $$;

CREATE TRIGGER rule_versions_01_immutable
    BEFORE UPDATE OR DELETE ON rule_versions
    FOR EACH ROW EXECUTE FUNCTION rule_versions_immutable();

ALTER TABLE categorization_rules
    ADD CONSTRAINT categorization_rules_current_version_fk
        FOREIGN KEY (company_id, current_rule_version_id)
        REFERENCES rule_versions (company_id, id)
        DEFERRABLE INITIALLY DEFERRED;

CREATE INDEX transaction_postings_rule_version
    ON transaction_postings (company_id, rule_version_id)
    WHERE rule_version_id IS NOT NULL;

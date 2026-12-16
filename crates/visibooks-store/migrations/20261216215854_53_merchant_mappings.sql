-- Issue #53: Merchant memory mappings.
--
-- Company-scoped merchant memory keyed on `(company_id, normalized_merchant_name)`,
-- isolated by forced row-level security. Stores learned and manually curated
-- contact/account defaults, usage/override counters, confidence score, and
-- actor/timestamp provenance for creation, last use, last override, and
-- last auto-apply.

CREATE TABLE merchant_mappings (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    normalized_merchant_name text NOT NULL CHECK (
        length(btrim(normalized_merchant_name)) BETWEEN 1 AND 255
    ),
    contact_id uuid,
    default_account_id uuid,
    use_count integer NOT NULL DEFAULT 1 CHECK (use_count >= 0),
    override_count integer NOT NULL DEFAULT 0 CHECK (override_count >= 0),
    confidence_score double precision NOT NULL DEFAULT 1.0 CHECK (
        confidence_score >= 0.0 AND confidence_score <= 1.0
    ),
    last_used_at timestamptz,
    last_override_at timestamptz,
    last_auto_applied_at timestamptz,
    created_by_kind text CHECK (
        created_by_kind IS NULL OR created_by_kind IN ('person', 'agent', 'system')
    ),
    created_by_id uuid,
    last_used_by_kind text CHECK (
        last_used_by_kind IS NULL OR last_used_by_kind IN ('person', 'agent', 'system')
    ),
    last_used_by_id uuid,
    last_override_by_kind text CHECK (
        last_override_by_kind IS NULL OR last_override_by_kind IN ('person', 'agent', 'system')
    ),
    last_override_by_id uuid,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT merchant_mappings_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT merchant_mappings_company_name_unique UNIQUE (company_id, normalized_merchant_name),
    CONSTRAINT merchant_mappings_contact_fk FOREIGN KEY (company_id, contact_id)
        REFERENCES contacts (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT merchant_mappings_default_account_fk FOREIGN KEY (company_id, default_account_id)
        REFERENCES accounts (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT merchant_mappings_created_by_consistency CHECK (
        created_by_id IS NULL OR created_by_kind IN ('person', 'agent')
    ),
    CONSTRAINT merchant_mappings_last_used_by_consistency CHECK (
        last_used_by_id IS NULL OR last_used_by_kind IN ('person', 'agent')
    ),
    CONSTRAINT merchant_mappings_last_override_by_consistency CHECK (
        last_override_by_id IS NULL OR last_override_by_kind IN ('person', 'agent')
    )
);

CREATE INDEX merchant_mappings_company_usage
    ON merchant_mappings (company_id, use_count DESC, last_used_at DESC NULLS LAST, id DESC);

CREATE INDEX merchant_mappings_company_contact
    ON merchant_mappings (company_id, contact_id)
    WHERE contact_id IS NOT NULL;

CREATE INDEX merchant_mappings_company_default_account
    ON merchant_mappings (company_id, default_account_id)
    WHERE default_account_id IS NOT NULL;

SELECT visibooks_enable_rls('merchant_mappings');

-- Issue #125: Company insurance policies and policy documents.
--
-- 1. `company_policies` stores the company's own insurance policies (not vendor
--    COIs). Drafts allow blank fields (no placeholder values); non-draft
--    statuses (`active`, `expired`, `cancelled`) require policy_type,
--    carrier_name, policy_number, effective_date, expiration_date, and a
--    positive annual_premium_cents. `policy_number` is unique per company when
--    present. Personal-ledger rule links wait for #61 (SEAM(#61)).
-- 2. `company_policy_documents` stores uploaded policy documents per policy
--    with SHA-256 uniqueness scoped to `(company_id, company_policy_id, sha256)`
--    and content-addressed blob keys. Extraction columns are preserved for
--    Rails import and future AI extraction (SEAM(#105)).

CREATE TABLE company_policies (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    policy_type text CHECK (
        policy_type IS NULL OR policy_type IN (
            'general_liability',
            'commercial_auto',
            'professional_liability',
            'directors_officers',
            'commercial_property',
            'workers_compensation',
            'umbrella_excess',
            'cyber_liability',
            'epli',
            'business_interruption',
            'commercial_crime',
            'inland_marine',
            'key_person_life',
            'bop',
            'other'
        )
    ),
    status text NOT NULL DEFAULT 'draft' CHECK (
        status IN ('draft', 'active', 'expired', 'cancelled')
    ),
    carrier_name text CHECK (carrier_name IS NULL OR length(btrim(carrier_name)) > 0),
    carrier_am_best_rating text,
    admitted boolean,
    surplus_lines_state text,
    broker_name text,
    broker_email text,
    broker_phone text,
    agency_name text,
    policy_number text CHECK (policy_number IS NULL OR length(btrim(policy_number)) > 0),
    prior_policy_number text,
    effective_date date,
    expiration_date date,
    annual_premium_cents bigint CHECK (annual_premium_cents IS NULL OR annual_premium_cents > 0),
    base_premium_cents bigint CHECK (base_premium_cents IS NULL OR base_premium_cents >= 0),
    taxes_and_fees_cents bigint CHECK (taxes_and_fees_cents IS NULL OR taxes_and_fees_cents >= 0),
    total_premium_cents bigint CHECK (total_premium_cents IS NULL OR total_premium_cents > 0),
    payment_frequency text NOT NULL DEFAULT 'annual' CHECK (
        payment_frequency IN ('annual', 'semi_annual', 'quarterly', 'monthly')
    ),
    minimum_earned_millipercent integer CHECK (
        minimum_earned_millipercent IS NULL
        OR (minimum_earned_millipercent >= 0 AND minimum_earned_millipercent <= 100000)
    ),
    deductible_cents bigint CHECK (deductible_cents IS NULL OR deductible_cents >= 0),
    per_occurrence_limit_cents bigint CHECK (per_occurrence_limit_cents IS NULL OR per_occurrence_limit_cents >= 0),
    aggregate_limit_cents bigint CHECK (aggregate_limit_cents IS NULL OR aggregate_limit_cents >= 0),
    limits jsonb NOT NULL DEFAULT '{}'::jsonb CHECK (jsonb_typeof(limits) = 'object'),
    endorsements jsonb NOT NULL DEFAULT '[]'::jsonb CHECK (jsonb_typeof(endorsements) = 'array'),
    exclusions jsonb NOT NULL DEFAULT '[]'::jsonb CHECK (jsonb_typeof(exclusions) = 'array'),
    locations jsonb NOT NULL DEFAULT '[]'::jsonb CHECK (jsonb_typeof(locations) = 'array'),
    class_codes jsonb NOT NULL DEFAULT '[]'::jsonb CHECK (jsonb_typeof(class_codes) = 'array'),
    premium_taxes jsonb NOT NULL DEFAULT '[]'::jsonb CHECK (jsonb_typeof(premium_taxes) = 'array'),
    named_insureds text,
    notes text,
    charge_pattern text CHECK (
        charge_pattern IS NULL OR length(btrim(charge_pattern)) >= 4
    ),
    expense_account_id uuid,
    prepaid_account_id uuid,
    company_rule_id uuid,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT company_policies_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT company_policies_dates_order CHECK (
        effective_date IS NULL
        OR expiration_date IS NULL
        OR expiration_date > effective_date
    ),
    CONSTRAINT company_policies_non_draft_complete CHECK (
        status = 'draft'
        OR (
            policy_type IS NOT NULL
            AND carrier_name IS NOT NULL
            AND policy_number IS NOT NULL
            AND effective_date IS NOT NULL
            AND expiration_date IS NOT NULL
            AND annual_premium_cents IS NOT NULL
        )
    ),
    CONSTRAINT company_policies_expense_account_fk FOREIGN KEY (company_id, expense_account_id)
        REFERENCES accounts (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT company_policies_prepaid_account_fk FOREIGN KEY (company_id, prepaid_account_id)
        REFERENCES accounts (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT company_policies_company_rule_fk FOREIGN KEY (company_id, company_rule_id)
        REFERENCES categorization_rules (company_id, id) ON DELETE RESTRICT
);

CREATE UNIQUE INDEX company_policies_company_policy_number
    ON company_policies (company_id, policy_number)
    WHERE policy_number IS NOT NULL;

CREATE INDEX company_policies_company_expiration
    ON company_policies (company_id, expiration_date ASC NULLS LAST, id ASC);

CREATE INDEX company_policies_company_status
    ON company_policies (company_id, status);

CREATE INDEX company_policies_company_type
    ON company_policies (company_id, policy_type);

CREATE INDEX company_policies_company_rule
    ON company_policies (company_id, company_rule_id)
    WHERE company_rule_id IS NOT NULL;

SELECT visibooks_enable_rls('company_policies');

CREATE TABLE company_policy_documents (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    company_policy_id uuid NOT NULL,
    kind text NOT NULL DEFAULT 'other' CHECK (
        kind IN (
            'other',
            'proposal',
            'binder',
            'declaration_page',
            'full_policy',
            'endorsement',
            'certificate_of_insurance',
            'application',
            'cancellation_notice',
            'renewal_notice',
            'audit_worksheet',
            'invoice'
        )
    ),
    filename text NOT NULL CHECK (length(filename) BETWEEN 1 AND 255),
    content_type text NOT NULL CHECK (
        content_type IN (
            'application/pdf',
            'image/png',
            'image/jpeg'
        )
    ),
    file_size_bytes bigint NOT NULL CHECK (file_size_bytes > 0 AND file_size_bytes <= 52428800),
    sha256 text NOT NULL CHECK (sha256 ~ '^[0-9a-f]{64}$'),
    blob_key text NOT NULL CHECK (length(blob_key) > 0),
    label text,
    extraction_result jsonb,
    extraction_method text,
    extraction_version integer,
    extraction_duration_ms integer,
    archived_at timestamptz,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT company_policy_documents_policy_fk FOREIGN KEY (company_id, company_policy_id)
        REFERENCES company_policies (company_id, id) ON DELETE CASCADE,
    CONSTRAINT company_policy_documents_policy_sha256_unique UNIQUE (company_id, company_policy_id, sha256)
);

CREATE INDEX company_policy_documents_company_policy
    ON company_policy_documents (company_id, company_policy_id, created_at DESC, id DESC);

CREATE INDEX company_policy_documents_company_blob_key
    ON company_policy_documents (company_id, blob_key);

SELECT visibooks_enable_rls('company_policy_documents');

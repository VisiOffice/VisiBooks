-- Issue #69: Tax rates.
--
-- Company-scoped tax rates isolated by forced RLS.
--
-- Unit: `rate_millipercent` is thousandths of a percent (1% = 1000, 8.25% = 8250,
-- 8.875% = 8875, 100% = 100_000); basis points cannot hold three-decimal rates.
-- Legacy Rails used the same scale under the misleading name `rate_bps`;
-- `visibooks-import-rails` copies the value unchanged.
--
-- Defaults: at most one active default per company per side (`sales` and `purchase`).
-- A rate with `kind = 'both'` applies to both sides and therefore occupies BOTH
-- default slots, preventing ambiguity with a single-side default on either side.
-- Archiving a rate clears `is_default` (enforced by `tax_rates_archived_not_default`).

CREATE TABLE tax_rates (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    name text NOT NULL CHECK (length(trim(name)) BETWEEN 1 AND 200),
    rate_millipercent integer NOT NULL CHECK (rate_millipercent >= 0),
    kind text NOT NULL DEFAULT 'sales' CHECK (kind IN ('sales', 'purchase', 'both')),
    recoverable boolean NOT NULL DEFAULT false,
    collected_account_id uuid,
    reclaimable_account_id uuid,
    is_default boolean NOT NULL DEFAULT false,
    archived_at timestamptz,
    source text CHECK (source IS NULL OR length(trim(source)) > 0),
    external_id text CHECK (external_id IS NULL OR length(trim(external_id)) > 0),
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT tax_rates_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT tax_rates_company_name_rate_unique UNIQUE (company_id, name, rate_millipercent),
    CONSTRAINT tax_rates_recoverable_purchase_only CHECK (
        NOT recoverable OR kind IN ('purchase', 'both')
    ),
    CONSTRAINT tax_rates_reclaimable_account_required CHECK (
        NOT recoverable OR reclaimable_account_id IS NOT NULL
    ),
    CONSTRAINT tax_rates_archived_not_default CHECK (
        archived_at IS NULL OR NOT is_default
    ),
    CONSTRAINT tax_rates_collected_account_fk FOREIGN KEY (company_id, collected_account_id)
        REFERENCES accounts (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT tax_rates_reclaimable_account_fk FOREIGN KEY (company_id, reclaimable_account_id)
        REFERENCES accounts (company_id, id)
        ON DELETE RESTRICT
);

CREATE INDEX tax_rates_company_name
    ON tax_rates (company_id, lower(name), name, rate_millipercent, id);

CREATE INDEX tax_rates_company_kind_active
    ON tax_rates (company_id, kind)
    WHERE archived_at IS NULL;

CREATE INDEX tax_rates_collected_account
    ON tax_rates (company_id, collected_account_id)
    WHERE collected_account_id IS NOT NULL;

CREATE INDEX tax_rates_reclaimable_account
    ON tax_rates (company_id, reclaimable_account_id)
    WHERE reclaimable_account_id IS NOT NULL;

-- At most one active default per company for sales (covers `sales` and `both`).
CREATE UNIQUE INDEX tax_rates_default_sales_unique
    ON tax_rates (company_id)
    WHERE is_default AND archived_at IS NULL AND kind IN ('sales', 'both');

-- At most one active default per company for purchases (covers `purchase` and `both`).
CREATE UNIQUE INDEX tax_rates_default_purchase_unique
    ON tax_rates (company_id)
    WHERE is_default AND archived_at IS NULL AND kind IN ('purchase', 'both');

-- External identity uniqueness: unique per (company, source, external_id) when
-- source is set, and unique per (company, external_id) when source is NULL.
CREATE UNIQUE INDEX tax_rates_company_source_external_id_unique
    ON tax_rates (company_id, source, external_id)
    WHERE external_id IS NOT NULL AND source IS NOT NULL;

CREATE UNIQUE INDEX tax_rates_company_external_id_no_source_unique
    ON tax_rates (company_id, external_id)
    WHERE external_id IS NOT NULL AND source IS NULL;

SELECT visibooks_enable_rls('tax_rates');

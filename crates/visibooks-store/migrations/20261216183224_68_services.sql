-- Issue #68: Services catalog (what a company sells).
--
-- Company-scoped sales catalog isolated by forced RLS. Deliberately separate
-- from inventory items (stock on the balance sheet).
--
-- NOTE on `default_tax_rate_id`: tax rates are being built in parallel in
-- issue #69, so there is intentionally no foreign key on `default_tax_rate_id`
-- yet. Once both #68 and #69 are on main, add:
--   ALTER TABLE services
--       ADD CONSTRAINT services_default_tax_rate_fk
--       FOREIGN KEY (company_id, default_tax_rate_id)
--       REFERENCES tax_rates (company_id, id)
--       ON DELETE SET NULL (default_tax_rate_id);

CREATE TABLE services (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    name text NOT NULL CHECK (length(trim(name)) BETWEEN 1 AND 200),
    description text CHECK (description IS NULL OR length(trim(description)) > 0),
    default_unit_price_cents bigint CHECK (default_unit_price_cents IS NULL OR default_unit_price_cents >= 0),
    revenue_account_id uuid,
    -- No FK yet: tax_rates table lands in issue #69 (parallel branch).
    default_tax_rate_id uuid,
    source text CHECK (source IS NULL OR length(trim(source)) > 0),
    external_id text CHECK (external_id IS NULL OR length(trim(external_id)) > 0),
    archived_at timestamptz,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT services_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT services_revenue_account_fk FOREIGN KEY (company_id, revenue_account_id)
        REFERENCES accounts (company_id, id)
        ON DELETE SET NULL (revenue_account_id)
);

-- Service names are unique per company (case-insensitive).
CREATE UNIQUE INDEX services_company_lower_name_unique
    ON services (company_id, lower(name));

CREATE INDEX services_company_active_name
    ON services (company_id, lower(name), name, id)
    WHERE archived_at IS NULL;

CREATE INDEX services_revenue_account
    ON services (company_id, revenue_account_id)
    WHERE revenue_account_id IS NOT NULL;

CREATE INDEX services_default_tax_rate
    ON services (company_id, default_tax_rate_id)
    WHERE default_tax_rate_id IS NOT NULL;

-- External identity uniqueness: unique per (company, source, external_id) when
-- source is set, and unique per (company, external_id) when source is NULL.
CREATE UNIQUE INDEX services_company_source_external_id_unique
    ON services (company_id, source, external_id)
    WHERE external_id IS NOT NULL AND source IS NOT NULL;

CREATE UNIQUE INDEX services_company_external_id_no_source_unique
    ON services (company_id, external_id)
    WHERE external_id IS NOT NULL AND source IS NULL;

-- Enforce that any referenced revenue_account_id points to a revenue account
-- in the same company.
CREATE FUNCTION services_require_revenue_account() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    acct_type text;
BEGIN
    IF NEW.revenue_account_id IS NULL THEN
        RETURN NEW;
    END IF;

    SELECT account_type INTO acct_type
    FROM accounts
    WHERE company_id = NEW.company_id
      AND id = NEW.revenue_account_id;

    IF acct_type IS NULL OR acct_type <> 'revenue' THEN
        RAISE EXCEPTION 'services.revenue_account_id must reference a revenue account'
            USING ERRCODE = 'check_violation',
                  CONSTRAINT = 'services_revenue_account_must_be_revenue';
    END IF;

    RETURN NEW;
END;
$$;

CREATE TRIGGER services_require_revenue_account_trigger
    BEFORE INSERT OR UPDATE OF revenue_account_id ON services
    FOR EACH ROW
    EXECUTE FUNCTION services_require_revenue_account();

SELECT visibooks_enable_rls('services');

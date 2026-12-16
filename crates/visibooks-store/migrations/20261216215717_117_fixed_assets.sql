-- Issue #117: Fixed assets register, activation, and derived depreciation history.
--
-- Company-scoped with forced row-level security. Every account, contact, loan,
-- journal entry, and parent asset FK includes `company_id` so cross-company
-- references are impossible at the database level.
--
-- Disposed and written-off assets are immutable via trigger (allowing only
-- `vendor_contact_id`-only reassignment during `contact.merge`, matching
-- `journal_entries_guard_immutable` and `journal_lines_guard_immutable`).

CREATE TABLE fixed_assets (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    asset_number text NOT NULL CHECK (length(trim(asset_number)) BETWEEN 1 AND 64),
    name text NOT NULL CHECK (length(trim(name)) BETWEEN 1 AND 200),
    description text CHECK (description IS NULL OR length(description) <= 5000),
    status text NOT NULL DEFAULT 'draft'
        CHECK (status IN ('draft', 'active', 'disposed', 'written_off')),
    category text NOT NULL DEFAULT 'equipment'
        CHECK (category IN (
            'equipment', 'vehicle', 'building', 'land',
            'improvement', 'furniture', 'technology', 'other'
        )),
    acquisition_source text NOT NULL DEFAULT 'cash'
        CHECK (acquisition_source IN ('cash', 'bill', 'loan_financed', 'opening_balance')),
    cost_cents bigint NOT NULL CHECK (cost_cents > 0),
    salvage_value_cents bigint NOT NULL DEFAULT 0
        CHECK (salvage_value_cents >= 0 AND salvage_value_cents <= cost_cents),
    life_months integer CHECK (life_months IS NULL OR life_months > 0),
    depreciation_method text NOT NULL DEFAULT 'straight_line'
        CHECK (depreciation_method IN ('straight_line', 'no_depreciation')),
    placed_in_service_date date,
    depreciation_start_date date,
    depreciation_end_date date,
    last_depreciation_posted_on date,
    asset_account_id uuid NOT NULL,
    accum_depr_account_id uuid,
    expense_account_id uuid,
    gain_loss_account_id uuid,
    in_service_journal_entry_id uuid,
    disposal_journal_entry_id uuid,
    disposal_date date,
    disposal_method text
        CHECK (disposal_method IS NULL OR disposal_method IN ('sale', 'scrap', 'donation', 'trade_in')),
    disposal_proceeds_cents bigint
        CHECK (disposal_proceeds_cents IS NULL OR disposal_proceeds_cents >= 0),
    opening_accum_depreciation_cents bigint
        CHECK (opening_accum_depreciation_cents IS NULL OR opening_accum_depreciation_cents >= 0),
    opening_date date,
    capitalization_confirmed_at timestamptz,
    activated_at timestamptz,
    serial_number text CHECK (serial_number IS NULL OR length(serial_number) <= 200),
    location text CHECK (location IS NULL OR length(location) <= 200),
    assigned_to text CHECK (assigned_to IS NULL OR length(assigned_to) <= 200),
    vendor_contact_id uuid,
    warranty_start date,
    warranty_end date,
    insurance_policy_number text
        CHECK (insurance_policy_number IS NULL OR length(insurance_policy_number) <= 200),
    loan_id uuid,
    parent_asset_id uuid,
    -- Seam for #86 (bills): add composite FK to bills(company_id, id) once bills exist.
    purchase_bill_id uuid,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT fixed_assets_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT fixed_assets_company_number_unique UNIQUE (company_id, asset_number),
    CONSTRAINT fixed_assets_land_no_depreciation CHECK (
        category <> 'land' OR depreciation_method = 'no_depreciation'
    ),
    CONSTRAINT fixed_assets_depreciable_life_required CHECK (
        depreciation_method <> 'straight_line' OR (life_months IS NOT NULL AND life_months > 0)
    ),
    CONSTRAINT fixed_assets_opening_balance_fields CHECK (
        acquisition_source <> 'opening_balance'
        OR (opening_accum_depreciation_cents IS NOT NULL AND opening_date IS NOT NULL)
    ),
    CONSTRAINT fixed_assets_opening_accum_within_depreciable_base CHECK (
        opening_accum_depreciation_cents IS NULL
        OR opening_accum_depreciation_cents <= cost_cents - salvage_value_cents
    ),
    CONSTRAINT fixed_assets_no_self_parent CHECK (
        parent_asset_id IS NULL OR parent_asset_id <> id
    ),
    CONSTRAINT fixed_assets_warranty_dates CHECK (
        warranty_start IS NULL OR warranty_end IS NULL OR warranty_end >= warranty_start
    ),
    CONSTRAINT fixed_assets_asset_account_fk FOREIGN KEY (company_id, asset_account_id)
        REFERENCES accounts (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT fixed_assets_accum_depr_account_fk FOREIGN KEY (company_id, accum_depr_account_id)
        REFERENCES accounts (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT fixed_assets_expense_account_fk FOREIGN KEY (company_id, expense_account_id)
        REFERENCES accounts (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT fixed_assets_gain_loss_account_fk FOREIGN KEY (company_id, gain_loss_account_id)
        REFERENCES accounts (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT fixed_assets_in_service_je_fk FOREIGN KEY (company_id, in_service_journal_entry_id)
        REFERENCES journal_entries (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT fixed_assets_disposal_je_fk FOREIGN KEY (company_id, disposal_journal_entry_id)
        REFERENCES journal_entries (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT fixed_assets_vendor_contact_fk FOREIGN KEY (company_id, vendor_contact_id)
        REFERENCES contacts (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT fixed_assets_loan_fk FOREIGN KEY (company_id, loan_id)
        REFERENCES loans (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT fixed_assets_parent_asset_fk FOREIGN KEY (company_id, parent_asset_id)
        REFERENCES fixed_assets (company_id, id) ON DELETE RESTRICT
);

CREATE INDEX fixed_assets_company_status
    ON fixed_assets (company_id, status, created_at DESC, id DESC);

CREATE INDEX fixed_assets_company_category
    ON fixed_assets (company_id, category, asset_number);

CREATE INDEX fixed_assets_company_parent
    ON fixed_assets (company_id, parent_asset_id)
    WHERE parent_asset_id IS NOT NULL;

CREATE INDEX fixed_assets_company_loan
    ON fixed_assets (company_id, loan_id)
    WHERE loan_id IS NOT NULL;

CREATE INDEX fixed_assets_company_vendor_contact
    ON fixed_assets (company_id, vendor_contact_id)
    WHERE vendor_contact_id IS NOT NULL;

CREATE OR REPLACE FUNCTION fixed_assets_guard_immutable() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    vendor_only_update boolean;
BEGIN
    IF OLD.status IN ('disposed', 'written_off') THEN
        IF TG_OP = 'DELETE' THEN
            RAISE EXCEPTION 'cannot delete a % fixed asset', OLD.status
                USING ERRCODE = 'check_violation';
        END IF;

        -- Allow vendor_contact_id-only reassignment (plus updated_at) for contact.merge.
        vendor_only_update := NEW.id IS NOT DISTINCT FROM OLD.id
            AND NEW.company_id IS NOT DISTINCT FROM OLD.company_id
            AND NEW.asset_number IS NOT DISTINCT FROM OLD.asset_number
            AND NEW.name IS NOT DISTINCT FROM OLD.name
            AND NEW.description IS NOT DISTINCT FROM OLD.description
            AND NEW.status IS NOT DISTINCT FROM OLD.status
            AND NEW.category IS NOT DISTINCT FROM OLD.category
            AND NEW.acquisition_source IS NOT DISTINCT FROM OLD.acquisition_source
            AND NEW.cost_cents IS NOT DISTINCT FROM OLD.cost_cents
            AND NEW.salvage_value_cents IS NOT DISTINCT FROM OLD.salvage_value_cents
            AND NEW.life_months IS NOT DISTINCT FROM OLD.life_months
            AND NEW.depreciation_method IS NOT DISTINCT FROM OLD.depreciation_method
            AND NEW.placed_in_service_date IS NOT DISTINCT FROM OLD.placed_in_service_date
            AND NEW.depreciation_start_date IS NOT DISTINCT FROM OLD.depreciation_start_date
            AND NEW.depreciation_end_date IS NOT DISTINCT FROM OLD.depreciation_end_date
            AND NEW.last_depreciation_posted_on IS NOT DISTINCT FROM OLD.last_depreciation_posted_on
            AND NEW.asset_account_id IS NOT DISTINCT FROM OLD.asset_account_id
            AND NEW.accum_depr_account_id IS NOT DISTINCT FROM OLD.accum_depr_account_id
            AND NEW.expense_account_id IS NOT DISTINCT FROM OLD.expense_account_id
            AND NEW.gain_loss_account_id IS NOT DISTINCT FROM OLD.gain_loss_account_id
            AND NEW.in_service_journal_entry_id IS NOT DISTINCT FROM OLD.in_service_journal_entry_id
            AND NEW.disposal_journal_entry_id IS NOT DISTINCT FROM OLD.disposal_journal_entry_id
            AND NEW.disposal_date IS NOT DISTINCT FROM OLD.disposal_date
            AND NEW.disposal_method IS NOT DISTINCT FROM OLD.disposal_method
            AND NEW.disposal_proceeds_cents IS NOT DISTINCT FROM OLD.disposal_proceeds_cents
            AND NEW.opening_accum_depreciation_cents IS NOT DISTINCT FROM OLD.opening_accum_depreciation_cents
            AND NEW.opening_date IS NOT DISTINCT FROM OLD.opening_date
            AND NEW.capitalization_confirmed_at IS NOT DISTINCT FROM OLD.capitalization_confirmed_at
            AND NEW.activated_at IS NOT DISTINCT FROM OLD.activated_at
            AND NEW.serial_number IS NOT DISTINCT FROM OLD.serial_number
            AND NEW.location IS NOT DISTINCT FROM OLD.location
            AND NEW.assigned_to IS NOT DISTINCT FROM OLD.assigned_to
            AND NEW.warranty_start IS NOT DISTINCT FROM OLD.warranty_start
            AND NEW.warranty_end IS NOT DISTINCT FROM OLD.warranty_end
            AND NEW.insurance_policy_number IS NOT DISTINCT FROM OLD.insurance_policy_number
            AND NEW.loan_id IS NOT DISTINCT FROM OLD.loan_id
            AND NEW.parent_asset_id IS NOT DISTINCT FROM OLD.parent_asset_id
            AND NEW.purchase_bill_id IS NOT DISTINCT FROM OLD.purchase_bill_id
            AND NEW.created_at IS NOT DISTINCT FROM OLD.created_at
            AND NEW.vendor_contact_id IS DISTINCT FROM OLD.vendor_contact_id;

        IF NOT vendor_only_update THEN
            RAISE EXCEPTION 'cannot modify a % fixed asset', OLD.status
                USING ERRCODE = 'check_violation';
        END IF;
    END IF;

    IF TG_OP = 'DELETE' THEN RETURN OLD; ELSE RETURN NEW; END IF;
END $$;

CREATE TRIGGER fixed_assets_guard_immutable
    BEFORE UPDATE OR DELETE ON fixed_assets
    FOR EACH ROW EXECUTE FUNCTION fixed_assets_guard_immutable();

-- Durable link between each fixed asset and each posted monthly depreciation
-- journal entry. One row per asset per schedule period / month guarantees
-- idempotent depreciation posting without a separate recurring-entry template.
CREATE TABLE fixed_asset_depreciations (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    fixed_asset_id uuid NOT NULL,
    period_number integer NOT NULL CHECK (period_number >= 1),
    depreciation_date date NOT NULL,
    amount_cents bigint NOT NULL CHECK (amount_cents > 0),
    journal_entry_id uuid NOT NULL,
    created_at timestamptz NOT NULL,

    CONSTRAINT fixed_asset_depreciations_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT fixed_asset_depreciations_asset_fk FOREIGN KEY (company_id, fixed_asset_id)
        REFERENCES fixed_assets (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT fixed_asset_depreciations_je_fk FOREIGN KEY (company_id, journal_entry_id)
        REFERENCES journal_entries (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT fixed_asset_depreciations_asset_period_unique UNIQUE (fixed_asset_id, period_number),
    CONSTRAINT fixed_asset_depreciations_asset_date_unique UNIQUE (fixed_asset_id, depreciation_date),
    CONSTRAINT fixed_asset_depreciations_je_unique UNIQUE (journal_entry_id)
);

CREATE INDEX fixed_asset_depreciations_company_asset
    ON fixed_asset_depreciations (company_id, fixed_asset_id, period_number);

SELECT visibooks_enable_rls('fixed_assets');
SELECT visibooks_enable_rls('fixed_asset_depreciations');

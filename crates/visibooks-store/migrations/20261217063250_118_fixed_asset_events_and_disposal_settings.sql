-- Issue #118: Fixed asset disposal default gain/loss account setting and asset
-- lifecycle events (`fixed_asset_events`).
--
-- Company-scoped with forced row-level security. Every foreign key to fixed
-- assets, contacts, accounts, and journal entries includes `company_id` so
-- cross-company references are impossible at the database level.

ALTER TABLE company_settings
    ADD COLUMN default_gain_loss_account_id uuid,
    ADD CONSTRAINT company_settings_default_gain_loss_account_fk
        FOREIGN KEY (company_id, default_gain_loss_account_id)
        REFERENCES accounts (company_id, id) ON DELETE RESTRICT;

CREATE TABLE fixed_asset_events (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    fixed_asset_id uuid NOT NULL,
    event_type text NOT NULL CHECK (event_type IN (
        'install',
        'maintenance',
        'repair',
        'inspection',
        'move',
        'warranty_claim',
        'disposal'
    )),
    event_date date NOT NULL,
    cost_cents bigint CHECK (cost_cents IS NULL OR cost_cents > 0),
    vendor_contact_id uuid,
    journal_entry_id uuid,
    location text CHECK (location IS NULL OR length(location) <= 200),
    notes text CHECK (notes IS NULL OR length(notes) <= 5000),
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT fixed_asset_events_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT fixed_asset_events_asset_fk FOREIGN KEY (company_id, fixed_asset_id)
        REFERENCES fixed_assets (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT fixed_asset_events_vendor_contact_fk FOREIGN KEY (company_id, vendor_contact_id)
        REFERENCES contacts (company_id, id) ON DELETE RESTRICT,
    -- Deleting a drafted cost entry unlinks it so the cost can be recorded again;
    -- posted entries are never deleted (they are reversed), so history stays.
    CONSTRAINT fixed_asset_events_je_fk FOREIGN KEY (company_id, journal_entry_id)
        REFERENCES journal_entries (company_id, id) ON DELETE SET NULL (journal_entry_id)
);

CREATE INDEX fixed_asset_events_company_asset_date
    ON fixed_asset_events (company_id, fixed_asset_id, event_date DESC, created_at DESC, id DESC);

CREATE INDEX fixed_asset_events_company_vendor_contact
    ON fixed_asset_events (company_id, vendor_contact_id)
    WHERE vendor_contact_id IS NOT NULL;

CREATE INDEX fixed_asset_events_company_je
    ON fixed_asset_events (company_id, journal_entry_id)
    WHERE journal_entry_id IS NOT NULL;

SELECT visibooks_enable_rls('fixed_asset_events');

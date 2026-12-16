-- Issue #66: Contacts (shared customer and vendor records).
--
-- One company-scoped table serves customers, vendors, and dual-sided contacts,
-- isolated by forced RLS. Deliberately omits Rails `vendor_settings`,
-- insurance columns, and `ap_owner` (Payvy boundary, phase 4), and defines no
-- default on `contact_type` so callers must specify the side explicitly.

CREATE TABLE contacts (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    name text NOT NULL CHECK (length(trim(name)) BETWEEN 1 AND 200),
    contact_type text NOT NULL CHECK (contact_type IN ('customer', 'vendor', 'both')),
    email text CHECK (email IS NULL OR length(trim(email)) > 0),
    email_recipients text[] NOT NULL DEFAULT '{}'::text[],
    phone text CHECK (phone IS NULL OR length(trim(phone)) > 0),
    billing_address jsonb NOT NULL DEFAULT '{}'::jsonb CHECK (jsonb_typeof(billing_address) = 'object'),
    tax_id text CHECK (tax_id IS NULL OR length(trim(tax_id)) > 0),
    is_1099_eligible boolean NOT NULL DEFAULT false,
    default_expense_account_id uuid,
    source text CHECK (source IS NULL OR length(trim(source)) > 0),
    external_id text CHECK (external_id IS NULL OR length(trim(external_id)) > 0),
    archived_at timestamptz,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT contacts_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT contacts_default_expense_account_fk FOREIGN KEY (company_id, default_expense_account_id)
        REFERENCES accounts (company_id, id)
        ON DELETE SET NULL (default_expense_account_id)
);

CREATE INDEX contacts_company_name
    ON contacts (company_id, lower(name), name, id);

CREATE INDEX contacts_company_type_active
    ON contacts (company_id, contact_type)
    WHERE archived_at IS NULL;

CREATE INDEX contacts_company_1099
    ON contacts (company_id)
    WHERE is_1099_eligible = true;

-- External identity uniqueness: unique per (company, source, external_id) when
-- source is set, and unique per (company, external_id) when source is NULL.
-- Two distinct sources may share an external_id value within the same company.
CREATE UNIQUE INDEX contacts_company_source_external_id_unique
    ON contacts (company_id, source, external_id)
    WHERE external_id IS NOT NULL AND source IS NOT NULL;

CREATE UNIQUE INDEX contacts_company_external_id_no_source_unique
    ON contacts (company_id, external_id)
    WHERE external_id IS NOT NULL AND source IS NULL;

SELECT visibooks_enable_rls('contacts');

-- Wire foreign keys from existing ledger contact_id columns to contacts(id),
-- enforcing same-company ownership and preventing deletion of contacts in use.
ALTER TABLE journal_entries
    ADD CONSTRAINT journal_entries_contact_fk
    FOREIGN KEY (company_id, contact_id)
    REFERENCES contacts (company_id, id)
    ON DELETE RESTRICT;

ALTER TABLE journal_lines
    ADD CONSTRAINT journal_lines_contact_fk
    FOREIGN KEY (company_id, contact_id)
    REFERENCES contacts (company_id, id)
    ON DELETE RESTRICT;

ALTER TABLE recurring_entry_lines
    ADD CONSTRAINT recurring_entry_lines_contact_fk
    FOREIGN KEY (company_id, contact_id)
    REFERENCES contacts (company_id, id)
    ON DELETE RESTRICT;

CREATE INDEX recurring_entry_lines_contact
    ON recurring_entry_lines (company_id, contact_id)
    WHERE contact_id IS NOT NULL;

-- Issue #101: Sender address to vendor resolution.
--
-- Two company-scoped tables, both protected by forced RLS:
-- 1. `contact_sender_addresses`: learned inbound sending email addresses per
--    contact (unique per `(company_id, address, contact_id)`). Participates in
--    `contact.merge` via `CONTACT_REFERENCES` (de-duplicated on `address`).
-- 2. `sender_forwarders`: per-company forwarder email addresses that never
--    resolve to a single vendor. Populated manually by admins (`manual`) or
--    automatically when one address is learned for two or more distinct
--    vendors (`auto_multi_vendor`).

CREATE TABLE contact_sender_addresses (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    contact_id uuid NOT NULL,
    address text NOT NULL CHECK (
        address = lower(btrim(address)) AND length(address) BETWEEN 3 AND 254
    ),
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT contact_sender_addresses_company_address_contact_unique
        UNIQUE (company_id, address, contact_id),
    CONSTRAINT contact_sender_addresses_contact_fk
        FOREIGN KEY (company_id, contact_id)
        REFERENCES contacts (company_id, id)
        ON DELETE RESTRICT
);

CREATE INDEX contact_sender_addresses_company_address
    ON contact_sender_addresses (company_id, address);

CREATE INDEX contact_sender_addresses_company_contact
    ON contact_sender_addresses (company_id, contact_id);

SELECT visibooks_enable_rls('contact_sender_addresses');

CREATE TABLE sender_forwarders (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    address text NOT NULL CHECK (
        address = lower(btrim(address)) AND length(address) BETWEEN 3 AND 254
    ),
    source text NOT NULL DEFAULT 'manual' CHECK (source IN ('manual', 'auto_multi_vendor')),
    note text CHECK (note IS NULL OR length(note) <= 500),
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT sender_forwarders_company_address_unique
        UNIQUE (company_id, address)
);

CREATE INDEX sender_forwarders_company_address
    ON sender_forwarders (company_id, address);

SELECT visibooks_enable_rls('sender_forwarders');

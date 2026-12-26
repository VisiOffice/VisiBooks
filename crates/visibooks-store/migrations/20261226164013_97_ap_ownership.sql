-- Issue #97: Per-vendor AP ownership (`visibooks` default, `payvy`) on contacts
-- and the company's Payvy inbound email destination on `company_settings`.
--
-- Both tables already enforce per-company forced RLS (`contacts` and
-- `company_settings`). Ordinary contact updates and `settings.update` never
-- touch these columns; they are mutated atomically through
-- `contact.set_ap_ownership`.

ALTER TABLE contacts
    ADD COLUMN ap_owner text NOT NULL DEFAULT 'visibooks'
        CHECK (ap_owner IN ('visibooks', 'payvy'));

ALTER TABLE company_settings
    ADD COLUMN payvy_inbound_address text NULL;

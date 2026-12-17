-- Issue #71: Invoice posting, gapless numbering sequences, and receivables
-- posting account settings.
--
-- 1. `invoice_sequences`: one row per company (created lazily on first blank
--    invoice post or imported from Rails `books_invoice_sequences`), locked
--    `FOR UPDATE` during posting so numbering is gapless under concurrency.
--    Credit-note fields (`cn_prefix`, `cn_next_number`) are reserved for #73.
-- 2. `company_settings`: explicit account links for Accounts Receivable,
--    Tax Payable, Sales Discounts, and Default Revenue so posting never
--    silently creates accounts on the fly.

CREATE TABLE invoice_sequences (
    company_id uuid PRIMARY KEY REFERENCES companies(id),
    prefix text NOT NULL DEFAULT 'INV-' CHECK (length(trim(prefix)) BETWEEN 1 AND 32),
    next_number integer NOT NULL DEFAULT 1 CHECK (next_number > 0),
    cn_prefix text NOT NULL DEFAULT 'CN-' CHECK (length(trim(cn_prefix)) BETWEEN 1 AND 32),
    cn_next_number integer NOT NULL DEFAULT 1 CHECK (cn_next_number > 0),
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL
);

SELECT visibooks_enable_rls('invoice_sequences');

ALTER TABLE company_settings
    ADD COLUMN ar_account_id uuid,
    ADD COLUMN tax_payable_account_id uuid,
    ADD COLUMN sales_discounts_account_id uuid,
    ADD COLUMN default_revenue_account_id uuid,
    ADD CONSTRAINT company_settings_ar_account_fk
        FOREIGN KEY (company_id, ar_account_id)
        REFERENCES accounts (company_id, id)
        ON DELETE RESTRICT,
    ADD CONSTRAINT company_settings_tax_payable_account_fk
        FOREIGN KEY (company_id, tax_payable_account_id)
        REFERENCES accounts (company_id, id)
        ON DELETE RESTRICT,
    ADD CONSTRAINT company_settings_sales_discounts_account_fk
        FOREIGN KEY (company_id, sales_discounts_account_id)
        REFERENCES accounts (company_id, id)
        ON DELETE RESTRICT,
    ADD CONSTRAINT company_settings_default_revenue_account_fk
        FOREIGN KEY (company_id, default_revenue_account_id)
        REFERENCES accounts (company_id, id)
        ON DELETE RESTRICT;

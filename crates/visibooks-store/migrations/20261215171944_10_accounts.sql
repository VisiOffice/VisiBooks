-- Issue #10: Chart of accounts.
--
-- Every company has its own chart of accounts, isolated by forced RLS.
-- Balances are not cached here (see issue #10 "Don't carry over"): they are
-- computed from posted journal lines when issue #16 lands.

CREATE TABLE accounts (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    number text NOT NULL CHECK (length(number) BETWEEN 1 AND 50),
    name text NOT NULL CHECK (length(name) BETWEEN 1 AND 200),
    account_type text NOT NULL CHECK (account_type IN ('asset', 'liability', 'equity', 'revenue', 'expense')),
    sub_type text,
    normal_balance text NOT NULL CHECK (normal_balance IN ('debit', 'credit')),
    active boolean NOT NULL DEFAULT true,
    cash_flow_category text CHECK (
        cash_flow_category IS NULL
        OR cash_flow_category IN ('operating', 'investing', 'financing')
    ),
    is_1099_reportable boolean NOT NULL DEFAULT false,
    parent_id uuid,
    counterparty_company_id uuid REFERENCES companies(id),
    faces_owner boolean NOT NULL DEFAULT false,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT accounts_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT accounts_company_number_unique UNIQUE (company_id, number),
    CONSTRAINT accounts_parent_fk FOREIGN KEY (company_id, parent_id)
        REFERENCES accounts (company_id, id)
        ON DELETE SET NULL (parent_id),
    CONSTRAINT accounts_parent_not_self CHECK (parent_id IS NULL OR parent_id <> id),
    CONSTRAINT accounts_sub_type_for_type CHECK (
        sub_type IS NULL
        OR (account_type = 'asset' AND sub_type IN (
            'cash', 'bank', 'accounts_receivable', 'inventory', 'prepaid',
            'fixed_asset', 'intangible', 'contra_asset', 'clearing', 'other_asset'
        ))
        OR (account_type = 'liability' AND sub_type IN (
            'accounts_payable', 'credit_card', 'payroll', 'tax_payable',
            'short_term_loan', 'long_term_loan', 'other_liability'
        ))
        OR (account_type = 'equity' AND sub_type IN (
            'owners_equity', 'contributions', 'draws', 'retained_earnings'
        ))
        OR (account_type = 'revenue' AND sub_type IN (
            'income', 'other_income'
        ))
        OR (account_type = 'expense' AND sub_type IN (
            'cogs', 'inventory_adjustment', 'payroll', 'rent', 'software',
            'marketing', 'professional_fees', 'interest', 'tax', 'other_expense'
        ))
    ),
    CONSTRAINT accounts_intercompany_exclusive CHECK (
        NOT (faces_owner AND counterparty_company_id IS NOT NULL)
    ),
    CONSTRAINT accounts_intercompany_not_self CHECK (
        counterparty_company_id IS NULL OR counterparty_company_id <> company_id
    )
);

-- At most one Accounts Payable control account per company.
CREATE UNIQUE INDEX accounts_unique_ap_per_company
    ON accounts (company_id)
    WHERE sub_type = 'accounts_payable';

CREATE INDEX accounts_parent
    ON accounts (company_id, parent_id)
    WHERE parent_id IS NOT NULL;

CREATE INDEX accounts_counterparty
    ON accounts (company_id, counterparty_company_id)
    WHERE counterparty_company_id IS NOT NULL;

SELECT visibooks_enable_rls('accounts');

-- Issue #287: Beancount ledger export format and statement/feed balance checks.
--
-- 1. `ledger_exports.format`: distinguishes ZIP archive exports (`archive`)
--    from single-file UTF-8 Beancount exports (`beancount`).
-- 2. `balance_checks`: records expected closing balances reported by statements,
--    CSV uploads, or feed syncs for mapped bank/card accounts. Checks are
--    recorded observations only — never posted to the ledger — and are compared
--    against the posted ledger balance at `check_date` by the invariant runner
--    and `report.exceptions`. Protected by forced row-level security.

ALTER TABLE ledger_exports
    ADD COLUMN format text NOT NULL DEFAULT 'archive'
    CHECK (format IN ('archive', 'beancount'));

CREATE TABLE balance_checks (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    account_id uuid NOT NULL,
    check_date date NOT NULL,
    expected_cents bigint NOT NULL,
    source text NOT NULL CHECK (source IN ('statement', 'feed_sync', 'csv_upload')),
    source_id uuid,
    feed_account_id uuid REFERENCES feed_accounts(id) ON DELETE SET NULL,
    note text CHECK (note IS NULL OR length(note) <= 1000),
    created_by uuid REFERENCES people(id),
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT balance_checks_account_fk FOREIGN KEY (company_id, account_id)
        REFERENCES accounts (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT balance_checks_company_account_date_source_unique
        UNIQUE (company_id, account_id, check_date, source)
);

CREATE INDEX balance_checks_company_account_date
    ON balance_checks (company_id, account_id, check_date DESC, created_at DESC, id DESC);

CREATE INDEX balance_checks_company_date
    ON balance_checks (company_id, check_date DESC, id DESC);

SELECT visibooks_enable_rls('balance_checks');

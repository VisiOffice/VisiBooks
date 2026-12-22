-- Issue #95: Durable, reusable Payvy idempotency receipts (bills in #95;
-- reused by vendor payments with kind = 'vendor_payment' in #96).
--
-- Company-scoped and isolated by forced row-level security.

CREATE TABLE payvy_receipts (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    kind text NOT NULL CHECK (kind IN ('bill', 'vendor_payment')),
    external_id text NOT NULL CHECK (
        length(external_id) BETWEEN 1 AND 200
        AND external_id ~ '^[A-Za-z0-9:_-]+$'
    ),
    body_hash text NOT NULL CHECK (
        length(body_hash) = 64
        AND body_hash ~ '^[0-9a-f]{64}$'
    ),
    resource_id uuid,
    bank_account_id uuid,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT payvy_receipts_company_kind_external_id_unique
        UNIQUE (company_id, kind, external_id),
    CONSTRAINT payvy_receipts_bank_account_fk
        FOREIGN KEY (company_id, bank_account_id)
        REFERENCES accounts (company_id, id)
        ON DELETE RESTRICT
);

CREATE UNIQUE INDEX payvy_receipts_company_kind_resource_unique
    ON payvy_receipts (company_id, kind, resource_id)
    WHERE resource_id IS NOT NULL;

SELECT visibooks_enable_rls('payvy_receipts');

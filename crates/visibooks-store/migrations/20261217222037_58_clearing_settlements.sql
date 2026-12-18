-- Issue #58: Payment clearing (undeposited funds) settlements.
--
-- Records one row per settled payment linking an imported bank transaction to
-- the customer (or vendor, SEAM(#88)) payment whose clearing balance it settles.
-- Unique per payment at the database level so a payment can only reach the bank
-- once.

CREATE TABLE clearing_settlements (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    imported_transaction_id uuid NOT NULL,
    payment_kind text NOT NULL CHECK (payment_kind IN ('customer', 'vendor')),
    payment_id uuid,
    -- SEAM(#88): populated when settling vendor payments once `vendor_payments`
    -- lands. Add FK (company_id, vendor_payment_id) REFERENCES vendor_payments
    -- (company_id, id) ON DELETE RESTRICT in #88/#89.
    vendor_payment_id uuid,
    amount_cents bigint NOT NULL CHECK (amount_cents > 0),
    created_by_kind text
        CHECK (created_by_kind IS NULL OR created_by_kind IN ('person', 'agent', 'system')),
    created_by_id uuid,
    mutation_decision_id uuid,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT clearing_settlements_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT clearing_settlements_imported_transaction_fk FOREIGN KEY (company_id, imported_transaction_id)
        REFERENCES imported_transactions (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT clearing_settlements_payment_fk FOREIGN KEY (company_id, payment_id)
        REFERENCES payments (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT clearing_settlements_mutation_decision_fk FOREIGN KEY (company_id, mutation_decision_id)
        REFERENCES mutation_decisions (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT clearing_settlements_payment_kind_target CHECK (
        (payment_kind = 'customer' AND payment_id IS NOT NULL AND vendor_payment_id IS NULL)
        OR (payment_kind = 'vendor' AND vendor_payment_id IS NOT NULL AND payment_id IS NULL)
    ),
    CONSTRAINT clearing_settlements_created_by_consistency CHECK (
        created_by_id IS NULL OR created_by_kind IN ('person', 'agent')
    )
);

CREATE UNIQUE INDEX clearing_settlements_company_customer_payment_unique
    ON clearing_settlements (company_id, payment_id)
    WHERE payment_kind = 'customer' AND payment_id IS NOT NULL;

CREATE UNIQUE INDEX clearing_settlements_company_vendor_payment_unique
    ON clearing_settlements (company_id, vendor_payment_id)
    WHERE payment_kind = 'vendor' AND vendor_payment_id IS NOT NULL;

CREATE INDEX clearing_settlements_company_imported_transaction
    ON clearing_settlements (company_id, imported_transaction_id);

CREATE INDEX clearing_settlements_company_mutation_decision
    ON clearing_settlements (company_id, mutation_decision_id)
    WHERE mutation_decision_id IS NOT NULL;

SELECT visibooks_enable_rls('clearing_settlements');

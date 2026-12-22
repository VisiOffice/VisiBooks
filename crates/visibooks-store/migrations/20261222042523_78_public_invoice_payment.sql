-- Issue #78: Public invoice page and online payment via Stripe Connect.
--
-- 1. Narrow SELECT-only RLS policy on `invoices` so unauthenticated public
--    invoice routes (`/public/invoices/:token/...` and `/public/pay/:token/...`)
--    can resolve an exact `payment_token` to its `(id, company_id)` in an
--    unscoped transaction without ever disabling RLS broadly.
--    `invoices.payment_token` and its unique index already exist from #70.
-- 2. Unique partial index on `payments (company_id, processor, processor_id)`
--    so concurrent Stripe Checkout webhooks can never create two payments for
--    one checkout session.

CREATE POLICY invoices_payment_token_lookup ON invoices
    FOR SELECT
    USING (
        NULLIF(current_setting('visibooks.payment_token', true), '') IS NOT NULL
        AND payment_token = current_setting('visibooks.payment_token', true)
    );

CREATE UNIQUE INDEX payments_company_processor_id_unique
    ON payments (company_id, processor, processor_id)
    WHERE processor IS NOT NULL AND processor_id IS NOT NULL;

-- Issue #59: Stripe Connect payout settlement processing fee account setting.
--
-- `company_settings.processing_fee_account_id`: optional company-level expense
-- account used when booking unbooked payment processing fees or Stripe-assessed
-- payout fees (`stripe_fee`, `stripe_fx_fee`). When unset, settlement falls
-- back to the first active expense account whose name contains "processing fee"
-- (never auto-created).
--
-- SEAM(#77): Per-company Stripe Connect account IDs and encrypted OAuth
-- credentials land with Stripe Connect onboarding (#77).

ALTER TABLE company_settings
    ADD COLUMN processing_fee_account_id uuid,
    ADD CONSTRAINT company_settings_processing_fee_account_fk
        FOREIGN KEY (company_id, processing_fee_account_id)
        REFERENCES accounts (company_id, id)
        ON DELETE RESTRICT;

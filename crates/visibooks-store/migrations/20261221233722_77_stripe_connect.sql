-- Issue #77: Stripe Connect onboarding settings and webhook event deduplication.
--
-- Adds per-company Stripe Connect settings to `company_settings`:
--   - `stripe_connect_account_id`: connected Standard account ID (`acct_...`),
--     unique across companies when set.
--   - `stripe_connect_onboarded_at`: timestamp when Stripe first reported
--     `charges_enabled = true`.
--   - `online_payments_enabled`: whether invoice online payments are active
--     (default false; cannot be true without a connected account ID).
--   - `accepted_payment_methods`: non-empty subset of `card` / `ach`
--     (default `['card']`).
--
-- Resolves the database side of SEAM(#77) from
-- `20261221020312_59_processing_fee_account.sql` (`payment_clearing_account_id`
-- and `processing_fee_account_id` already exist and are reused).
--
-- Adds a narrow SELECT-only RLS policy on `company_settings` so inbound Stripe
-- Connect webhooks (`account.application.deauthorized`) can resolve an exact
-- connected account ID to its company in an unscoped transaction, plus an
-- installation-wide `processed_stripe_events` table for webhook idempotency.

ALTER TABLE company_settings
    ADD COLUMN stripe_connect_account_id text,
    ADD COLUMN stripe_connect_onboarded_at timestamptz,
    ADD COLUMN online_payments_enabled boolean NOT NULL DEFAULT false,
    ADD COLUMN accepted_payment_methods text[] NOT NULL DEFAULT ARRAY['card']::text[],
    ADD CONSTRAINT company_settings_stripe_connect_account_nonempty CHECK (
        stripe_connect_account_id IS NULL OR length(btrim(stripe_connect_account_id)) > 0
    ),
    ADD CONSTRAINT company_settings_stripe_connect_consistency CHECK (
        stripe_connect_account_id IS NOT NULL
        OR (stripe_connect_onboarded_at IS NULL AND NOT online_payments_enabled)
    ),
    ADD CONSTRAINT company_settings_accepted_payment_methods_valid CHECK (
        cardinality(accepted_payment_methods) >= 1
        AND accepted_payment_methods <@ ARRAY['card', 'ach']::text[]
    );

CREATE UNIQUE INDEX company_settings_stripe_connect_account_unique
    ON company_settings (stripe_connect_account_id)
    WHERE stripe_connect_account_id IS NOT NULL;

CREATE POLICY company_settings_stripe_account_lookup ON company_settings
    FOR SELECT
    USING (
        NULLIF(current_setting('visibooks.stripe_connect_account_id', true), '') IS NOT NULL
        AND stripe_connect_account_id = current_setting('visibooks.stripe_connect_account_id', true)
    );

-- Installation-wide dedupe table for inbound Stripe Connect webhooks.
-- Intentionally has no company_id (and no per-company RLS) because a webhook
-- event ID is globally unique across Stripe and may reference an account that
-- is already disconnected or belongs to any company.
CREATE TABLE processed_stripe_events (
    event_id text PRIMARY KEY,
    event_type text NOT NULL,
    stripe_account_id text,
    processed_at timestamptz NOT NULL
);

CREATE INDEX processed_stripe_events_processed_at
    ON processed_stripe_events (processed_at);

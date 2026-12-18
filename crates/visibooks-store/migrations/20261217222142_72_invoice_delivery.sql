-- Issue #72: Invoice PDF and email delivery, outbox, shared daily email cap,
-- and auto_send_on_post company setting.
--
-- 1. `email_outbox`: forced-RLS audit table recording every outbound books
--    email attempt (kind, recipients, subject, related record, status, error,
--    and provider message ID for future SES webhook correlation — SEAM(#78)).
-- 2. `email_daily_counts`: single forced-RLS counter per (company_id, sent_date)
--    shared across every email kind (invoices, reminders, credit notes,
--    receipts, statements), replacing Rails' duplicated volatile cache counters.
-- 3. `invoices.last_send_status` & `invoices.last_send_error`: surface
--    auto-send outcomes (especially `daily_cap`) directly on the invoice
--    instead of swallowing them silently.
-- 4. `company_settings.auto_send_on_post`: boolean flag (default false until a
--    live mail transport is wired under SEAM(#72-ses)).

CREATE TABLE email_outbox (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    kind text NOT NULL CHECK (length(trim(kind)) BETWEEN 1 AND 64),
    recipients text[] NOT NULL DEFAULT '{}',
    from_address text NOT NULL CHECK (length(trim(from_address)) > 0),
    subject text NOT NULL,
    related_record_type text CHECK (
        related_record_type IS NULL OR length(trim(related_record_type)) BETWEEN 1 AND 64
    ),
    related_record_id uuid,
    status text NOT NULL CHECK (status IN ('pending', 'sent', 'failed', 'skipped_daily_cap')),
    error text,
    provider_message_id text,
    sent_at timestamptz,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL
);

CREATE INDEX email_outbox_company_created
    ON email_outbox (company_id, created_at DESC, id DESC);

CREATE INDEX email_outbox_company_related
    ON email_outbox (company_id, related_record_type, related_record_id)
    WHERE related_record_id IS NOT NULL;

-- SEAM(#78): SES delivery webhooks correlate back via provider_message_id.
CREATE INDEX email_outbox_provider_message_id
    ON email_outbox (provider_message_id)
    WHERE provider_message_id IS NOT NULL;

SELECT visibooks_enable_rls('email_outbox');

CREATE TABLE email_daily_counts (
    company_id uuid NOT NULL REFERENCES companies(id),
    sent_date date NOT NULL,
    sent_count integer NOT NULL DEFAULT 0 CHECK (sent_count >= 0),
    updated_at timestamptz NOT NULL,
    PRIMARY KEY (company_id, sent_date)
);

SELECT visibooks_enable_rls('email_daily_counts');

ALTER TABLE invoices
    ADD COLUMN last_send_status text CHECK (
        last_send_status IS NULL OR last_send_status IN ('sent', 'daily_cap', 'no_recipients', 'failed')
    ),
    ADD COLUMN last_send_error text;

ALTER TABLE company_settings
    ADD COLUMN auto_send_on_post boolean NOT NULL DEFAULT false;

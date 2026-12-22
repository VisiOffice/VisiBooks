-- Issue #72 (SEAM(#72-ses)): Live AWS SES delivery, crash-safe outbox
-- claiming/retries, SES delivery tracking, SNS event deduplication, and
-- installation-wide bounce/complaint suppression.
--
-- 1. `email_outbox`:
--    - Expand `status` to include `'sending'` so a worker atomically claims
--      a row and records the attempt BEFORE calling SES; a crash between the
--      provider call and final commit leaves the row in `'sending'` rather
--      than `'pending'`, preventing duplicate sends.
--    - Add retry/backoff columns (`attempts`, `max_attempts`, `last_attempt_at`,
--      `next_attempt_at`, `payload`, `sent_date`, `auto_send`, `attach_pdf`).
--    - Add asynchronous SES delivery tracking columns (`delivery_status`,
--      `delivered_at`, `bounced_at`, `complained_at`, `last_event_type`,
--      `last_event_at`).
--    - Add narrow SELECT-only RLS policies for webhook lookup by exact
--      `provider_message_id` and background due-retry discovery.
-- 2. `email_suppressions` (installation-wide, intentionally no `company_id`):
--    AWS SES bounce/complaint reputation and sender identity are global to
--    the VisiBooks installation's SES account. Storing only normalized
--    lowercase addresses plus SES reason/metadata protects every company's
--    deliverability without leaking tenant-specific records.
-- 3. `processed_sns_events` (installation-wide, intentionally no `company_id`):
--    Deduplicates inbound AWS SNS notifications by globally unique `MessageId`
--    (same pattern as `processed_stripe_events`).

ALTER TABLE email_outbox
    DROP CONSTRAINT email_outbox_status_check,
    ADD CONSTRAINT email_outbox_status_check CHECK (
        status IN ('pending', 'sending', 'sent', 'failed', 'skipped_daily_cap')
    ),
    ADD COLUMN attempts integer NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    ADD COLUMN max_attempts integer NOT NULL DEFAULT 5 CHECK (max_attempts >= 1),
    ADD COLUMN last_attempt_at timestamptz,
    ADD COLUMN next_attempt_at timestamptz,
    ADD COLUMN payload jsonb,
    ADD COLUMN sent_date date,
    ADD COLUMN auto_send boolean NOT NULL DEFAULT false,
    ADD COLUMN attach_pdf boolean NOT NULL DEFAULT false,
    ADD COLUMN delivery_status text CHECK (
        delivery_status IS NULL OR delivery_status IN ('delivered', 'bounced', 'complained', 'rejected')
    ),
    ADD COLUMN delivered_at timestamptz,
    ADD COLUMN bounced_at timestamptz,
    ADD COLUMN complained_at timestamptz,
    ADD COLUMN last_event_type text,
    ADD COLUMN last_event_at timestamptz;

CREATE INDEX email_outbox_due_pending
    ON email_outbox (next_attempt_at, id)
    WHERE status = 'pending' AND payload IS NOT NULL;

CREATE POLICY email_outbox_provider_message_id_lookup ON email_outbox
    FOR SELECT
    USING (
        NULLIF(current_setting('visibooks.email_provider_message_id', true), '') IS NOT NULL
        AND provider_message_id = current_setting('visibooks.email_provider_message_id', true)
    );

CREATE POLICY email_outbox_due_worker_lookup ON email_outbox
    FOR SELECT
    USING (
        current_setting('visibooks.outbox_worker', true) = '1'
        AND status = 'pending'
        AND payload IS NOT NULL
    );

-- Installation-wide suppression list for hard bounces and spam complaints.
-- Intentionally has no company_id because SES sending reputation is shared
-- across the installation and no tenant metadata is stored here.
CREATE TABLE email_suppressions (
    email_lower text PRIMARY KEY CHECK (
        length(btrim(email_lower)) BETWEEN 3 AND 254
        AND email_lower = lower(btrim(email_lower))
    ),
    reason text NOT NULL CHECK (reason IN ('hard_bounce', 'complaint')),
    bounce_type text,
    bounce_subtype text,
    complaint_type text,
    provider_message_id text,
    suppressed_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL
);

CREATE INDEX email_suppressions_suppressed_at
    ON email_suppressions (suppressed_at DESC);

-- Installation-wide dedupe table for inbound AWS SNS webhooks.
CREATE TABLE processed_sns_events (
    message_id text PRIMARY KEY,
    topic_arn text,
    message_type text NOT NULL,
    processed_at timestamptz NOT NULL
);

CREATE INDEX processed_sns_events_processed_at
    ON processed_sns_events (processed_at);

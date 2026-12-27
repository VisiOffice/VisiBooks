-- Issue #111: Notification preferences, delivery log, per-user mobile push
-- tokens, crash-safe push outbox, and email outbox notification context.
--
-- 1. `notification_settings` (company-scoped, forced RLS):
--    Per-(company, person) master email switch (`email_enabled`, default true)
--    and `digest_frequency` ('off' | 'daily' | 'weekly', default 'off', stored
--    only for SEAM(#126)).
-- 2. `notification_preferences` (company-scoped, forced RLS):
--    Keyed by `(company_id, person_id, notification_type, channel)` — replacing
--    Rails' per-type boolean columns on `users`. Absent rows fall back to the
--    fixed domain catalogue defaults.
-- 3. `notification_deliveries` (company-scoped, forced RLS):
--    Records each recipient's outcome (`sent` | `skipped` | `failed`) with
--    optional reason, JSON metadata, and outbox/push-queue correlation IDs.
-- 4. `device_push_tokens` (per-user, intentionally no `company_id`):
--    Expo mobile push tokens registered by a signed-in person. A physical
--    device's token is globally unique so signing into a new user transfers
--    ownership rather than notifying the previous user.
-- 5. `push_outbox` (company-scoped, forced RLS):
--    Crash-safe mobile push queue with atomic `pending -> sending` claims and
--    exponential backoff retries, mirroring `email_outbox`.
-- 6. `email_outbox.notification_context`:
--    Optional JSON metadata carried on notification emails so post-commit and
--    background retry delivery writes final `notification_deliveries` rows.

CREATE TABLE notification_settings (
    company_id uuid NOT NULL REFERENCES companies(id) ON DELETE CASCADE,
    person_id uuid NOT NULL REFERENCES people(id) ON DELETE CASCADE,
    email_enabled boolean NOT NULL DEFAULT true,
    digest_frequency text NOT NULL DEFAULT 'off' CHECK (
        digest_frequency IN ('off', 'daily', 'weekly')
    ),
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,
    PRIMARY KEY (company_id, person_id)
);

SELECT visibooks_enable_rls('notification_settings');

CREATE TABLE notification_preferences (
    company_id uuid NOT NULL REFERENCES companies(id) ON DELETE CASCADE,
    person_id uuid NOT NULL REFERENCES people(id) ON DELETE CASCADE,
    notification_type text NOT NULL CHECK (
        notification_type IN (
            'recon_invalidated',
            'period_closed',
            'period_reopened',
            'weekly_health',
            'payment_initiated',
            'payment_failed',
            'invoice_paid',
            'invoice_overdue'
        )
    ),
    channel text NOT NULL CHECK (channel IN ('email', 'push')),
    enabled boolean NOT NULL,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,
    PRIMARY KEY (company_id, person_id, notification_type, channel)
);

CREATE INDEX notification_preferences_company_type_channel
    ON notification_preferences (company_id, notification_type, channel);

SELECT visibooks_enable_rls('notification_preferences');

CREATE TABLE notification_deliveries (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id) ON DELETE CASCADE,
    person_id uuid NOT NULL REFERENCES people(id) ON DELETE CASCADE,
    notification_type text NOT NULL CHECK (
        notification_type IN (
            'recon_invalidated',
            'period_closed',
            'period_reopened',
            'weekly_health',
            'payment_initiated',
            'payment_failed',
            'invoice_paid',
            'invoice_overdue'
        )
    ),
    channel text NOT NULL CHECK (channel IN ('email', 'push')),
    outcome text NOT NULL CHECK (outcome IN ('sent', 'skipped', 'failed')),
    reason text,
    metadata jsonb NOT NULL DEFAULT '{}'::jsonb,
    outbox_id uuid,
    push_queue_id uuid,
    created_at timestamptz NOT NULL
);

CREATE INDEX notification_deliveries_company_created
    ON notification_deliveries (company_id, created_at DESC, id DESC);

CREATE INDEX notification_deliveries_company_type_created
    ON notification_deliveries (company_id, notification_type, created_at DESC, id DESC);

CREATE INDEX notification_deliveries_person_type_created
    ON notification_deliveries (company_id, person_id, notification_type, created_at DESC);

SELECT visibooks_enable_rls('notification_deliveries');

-- Per-user device push tokens (no company_id; a person's mobile device receives
-- push notifications across every company where they hold the needed permission).
CREATE TABLE device_push_tokens (
    id uuid PRIMARY KEY,
    person_id uuid NOT NULL REFERENCES people(id) ON DELETE CASCADE,
    token text NOT NULL UNIQUE CHECK (length(btrim(token)) BETWEEN 1 AND 255),
    platform text CHECK (platform IS NULL OR platform IN ('ios', 'android', 'web')),
    device_name text CHECK (device_name IS NULL OR length(device_name) <= 120),
    registered_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL
);

CREATE INDEX device_push_tokens_person_id
    ON device_push_tokens (person_id, registered_at DESC, id DESC);

CREATE TABLE push_outbox (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id) ON DELETE CASCADE,
    person_id uuid NOT NULL REFERENCES people(id) ON DELETE CASCADE,
    notification_type text NOT NULL CHECK (
        notification_type IN ('invoice_paid', 'invoice_overdue')
    ),
    title text NOT NULL,
    body text NOT NULL,
    data jsonb NOT NULL DEFAULT '{}'::jsonb,
    metadata jsonb NOT NULL DEFAULT '{}'::jsonb,
    related_record_type text CHECK (
        related_record_type IS NULL OR length(btrim(related_record_type)) BETWEEN 1 AND 64
    ),
    related_record_id uuid,
    status text NOT NULL DEFAULT 'pending' CHECK (
        status IN ('pending', 'sending', 'sent', 'failed')
    ),
    attempts integer NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    max_attempts integer NOT NULL DEFAULT 5 CHECK (max_attempts >= 1),
    last_attempt_at timestamptz,
    next_attempt_at timestamptz,
    error text,
    sent_at timestamptz,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL
);

CREATE INDEX push_outbox_company_created
    ON push_outbox (company_id, created_at DESC, id DESC);

CREATE INDEX push_outbox_due_pending
    ON push_outbox (next_attempt_at, id)
    WHERE status = 'pending';

SELECT visibooks_enable_rls('push_outbox');

CREATE POLICY push_outbox_due_worker_lookup ON push_outbox
    FOR SELECT
    USING (
        current_setting('visibooks.push_outbox_worker', true) = '1'
        AND status IN ('pending', 'sending')
    );

ALTER TABLE email_outbox
    ADD COLUMN notification_context jsonb;

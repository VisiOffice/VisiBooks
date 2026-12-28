-- Issue #126: Daily/weekly books digest emails, reply audit log, and worker
-- discovery for opted-in users.
--
-- RLS shape for `digest_emails`:
-- A single daily/weekly digest email intentionally spans EVERY company a user
-- can view, so `digest_emails` is owned by `person_id` rather than a single
-- `company_id` (`outbox_company_id` names the anchor company used when
-- enqueueing outbound digest / reply-result emails into `email_outbox`).
--
-- `digest_emails` has FORCED row-level security keyed by `person_id`:
-- 1. `digest_emails_person_isolation` (FOR ALL):
--    Rows are visible and writable ONLY when transaction-local
--    `visibooks.current_person_id` equals `person_id`. Unscoped transactions
--    and other people see zero rows.
-- 2. `digest_emails_reply_token_lookup` (FOR SELECT):
--    Allows inbound reply intake (`digest_reply::receive`) to resolve ONE row
--    by exact SHA-256 hex digest of its `reply_token` via transaction-local
--    `visibooks.digest_reply_token_hash`, without seeing any other rows.
-- 3. `digest_emails_settings_token_lookup` (FOR SELECT):
--    Allows the public settings page (`GET/POST /public/books/digest/{token}`)
--    to resolve ONE row by exact SHA-256 hex digest of its signed
--    `settings_token` via transaction-local
--    `visibooks.digest_settings_token_hash`.
--
-- Narrow SELECT-only worker policy on `notification_settings`:
-- `notification_settings_digest_worker_lookup` lets the background daily digest
-- worker discover opted-in `(company_id, person_id, digest_frequency)` rows
-- when transaction-local `visibooks.digest_worker = '1'`.

CREATE TABLE digest_emails (
    id uuid PRIMARY KEY,
    person_id uuid NOT NULL REFERENCES people(id) ON DELETE CASCADE,
    outbox_company_id uuid NOT NULL REFERENCES companies(id) ON DELETE CASCADE,
    frequency text NOT NULL CHECK (frequency IN ('daily', 'weekly')),
    covers_from timestamptz NOT NULL,
    covers_to timestamptz NOT NULL,
    items jsonb NOT NULL DEFAULT '[]'::jsonb CHECK (jsonb_typeof(items) = 'array'),
    replies jsonb NOT NULL DEFAULT '[]'::jsonb CHECK (jsonb_typeof(replies) = 'array'),
    transaction_count integer NOT NULL DEFAULT 0 CHECK (transaction_count >= 0),
    question_count integer NOT NULL DEFAULT 0 CHECK (question_count >= 0),
    settings_token_hash bytea NOT NULL UNIQUE CHECK (octet_length(settings_token_hash) = 32),
    reply_token_hash bytea NOT NULL UNIQUE CHECK (octet_length(reply_token_hash) = 32),
    sent_at timestamptz,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT digest_emails_window_order CHECK (covers_to >= covers_from),
    CONSTRAINT digest_emails_distinct_tokens CHECK (settings_token_hash <> reply_token_hash)
);

CREATE INDEX digest_emails_person_sent_covers_to
    ON digest_emails (person_id, covers_to DESC, id DESC)
    WHERE sent_at IS NOT NULL;

CREATE INDEX digest_emails_person_created
    ON digest_emails (person_id, created_at DESC, id DESC);

ALTER TABLE digest_emails ENABLE ROW LEVEL SECURITY;
ALTER TABLE digest_emails FORCE ROW LEVEL SECURITY;

CREATE POLICY digest_emails_person_isolation ON digest_emails
    FOR ALL
    USING (person_id = NULLIF(current_setting('visibooks.current_person_id', true), '')::uuid)
    WITH CHECK (person_id = NULLIF(current_setting('visibooks.current_person_id', true), '')::uuid);

CREATE POLICY digest_emails_reply_token_lookup ON digest_emails
    FOR SELECT
    USING (
        NULLIF(current_setting('visibooks.digest_reply_token_hash', true), '') IS NOT NULL
        AND encode(reply_token_hash, 'hex') = current_setting('visibooks.digest_reply_token_hash', true)
    );

CREATE POLICY digest_emails_settings_token_lookup ON digest_emails
    FOR SELECT
    USING (
        NULLIF(current_setting('visibooks.digest_settings_token_hash', true), '') IS NOT NULL
        AND encode(settings_token_hash, 'hex') = current_setting('visibooks.digest_settings_token_hash', true)
    );

CREATE POLICY notification_settings_digest_worker_lookup ON notification_settings
    FOR SELECT
    USING (
        current_setting('visibooks.digest_worker', true) = '1'
        AND email_enabled = true
        AND digest_frequency IN ('daily', 'weekly')
    );

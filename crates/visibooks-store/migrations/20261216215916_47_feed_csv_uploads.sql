-- Issue #47: Bank CSV upload into a feed.
--
-- Tracks preview and confirm sessions for bank/card CSV exports uploaded to a
-- feed account. Protected by forced RLS and composite same-company foreign keys.
--
-- Unlike Rails (which kept one row per (owner, feed_account, sha256) and
-- silently reset an imported upload back to `previewed` on re-upload), at most
-- one active `previewed` session exists per (feed_account_id, sha256).
-- Re-uploading an already-imported file creates a new `previewed` session
-- linked to the earlier upload via `prior_upload_id`, preserving the original
-- imported session's confirm_digest, counts, and normalized artifact intact.

CREATE TABLE feed_csv_uploads (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    feed_account_id uuid NOT NULL,
    created_by uuid REFERENCES people(id),
    prior_upload_id uuid,
    csv_blob_key text CHECK (csv_blob_key IS NULL OR length(btrim(csv_blob_key)) > 0),
    filename text NOT NULL CHECK (length(btrim(filename)) BETWEEN 1 AND 255),
    sha256 text NOT NULL CHECK (sha256 ~ '^[0-9a-f]{64}$'),
    byte_size bigint NOT NULL DEFAULT 0 CHECK (byte_size >= 0 AND byte_size <= 10485760),
    status text NOT NULL DEFAULT 'previewed'
        CHECK (status IN ('previewed', 'imported', 'cancelled')),
    column_mapping jsonb NOT NULL DEFAULT '{}'::jsonb,
    row_count integer NOT NULL DEFAULT 0 CHECK (row_count >= 0),
    imported_count integer NOT NULL DEFAULT 0 CHECK (imported_count >= 0),
    duplicate_count integer NOT NULL DEFAULT 0 CHECK (duplicate_count >= 0),
    error_count integer NOT NULL DEFAULT 0 CHECK (error_count >= 0),
    min_date date,
    max_date date,
    confirm_digest text CHECK (confirm_digest IS NULL OR confirm_digest ~ '^[0-9a-f]{64}$'),
    normalized_sha256 text CHECK (normalized_sha256 IS NULL OR normalized_sha256 ~ '^[0-9a-f]{64}$'),
    normalized_blob_key text CHECK (normalized_blob_key IS NULL OR length(btrim(normalized_blob_key)) > 0),
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT feed_csv_uploads_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT feed_csv_uploads_feed_account_fk FOREIGN KEY (company_id, feed_account_id)
        REFERENCES feed_accounts (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT feed_csv_uploads_prior_upload_fk FOREIGN KEY (company_id, prior_upload_id)
        REFERENCES feed_csv_uploads (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT feed_csv_uploads_not_self_prior CHECK (prior_upload_id IS NULL OR prior_upload_id <> id),
    CONSTRAINT feed_csv_uploads_date_order CHECK (min_date IS NULL OR max_date IS NULL OR min_date <= max_date)
);

-- At most one active `previewed` session per (feed_account, sha256).
CREATE UNIQUE INDEX feed_csv_uploads_feed_sha256_previewed_unique
    ON feed_csv_uploads (feed_account_id, sha256)
    WHERE status = 'previewed';

CREATE INDEX feed_csv_uploads_company_feed_created
    ON feed_csv_uploads (company_id, feed_account_id, created_at DESC, id DESC);

CREATE INDEX feed_csv_uploads_company_feed_imported_created
    ON feed_csv_uploads (company_id, feed_account_id, created_at DESC, id DESC)
    WHERE status = 'imported' AND min_date IS NOT NULL;

CREATE INDEX feed_csv_uploads_company_created
    ON feed_csv_uploads (company_id, created_at DESC, id DESC);

SELECT visibooks_enable_rls('feed_csv_uploads');

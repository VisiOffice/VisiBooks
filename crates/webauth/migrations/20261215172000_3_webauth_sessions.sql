-- Opaque browser sessions for webauth. Not company-scoped; no RLS.
CREATE TABLE IF NOT EXISTS webauth_sessions (
    id text PRIMARY KEY,
    issuer text NOT NULL,
    subject text NOT NULL,
    email text NOT NULL,
    name text NOT NULL DEFAULT '',
    sid text NOT NULL DEFAULT '',
    created_at timestamptz NOT NULL,
    expires_at timestamptz NOT NULL
);

CREATE INDEX IF NOT EXISTS webauth_sessions_expires_at_idx
    ON webauth_sessions (expires_at);

CREATE INDEX IF NOT EXISTS webauth_sessions_issuer_sid_idx
    ON webauth_sessions (issuer, sid) WHERE sid <> '';

CREATE INDEX IF NOT EXISTS webauth_sessions_issuer_subject_idx
    ON webauth_sessions (issuer, subject);

-- Store the optional app-access claim snapshot on webauth sessions.
ALTER TABLE webauth_sessions ADD COLUMN IF NOT EXISTS apps text[];

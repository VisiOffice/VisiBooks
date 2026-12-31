-- Issue #292: Per-company opt-in list for optional ledger invariant checks.
--
-- Optional checks (currently `unused_accounts`) are off by default for every
-- company and must be opted into via `settings.update`.
--
-- Adding a NOT NULL column with a constant default (`'{}'::text[]`) is a
-- schema-only DDL change in Postgres: every existing `company_settings` row
-- automatically inherits the empty default without any DML backfill under
-- FORCE ROW LEVEL SECURITY.

ALTER TABLE company_settings
    ADD COLUMN enabled_optional_checks text[] NOT NULL DEFAULT '{}'::text[];

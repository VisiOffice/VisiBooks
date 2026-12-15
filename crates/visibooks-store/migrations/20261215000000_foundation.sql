-- Foundation: people, companies, access, the event log and confirm tokens.
--
-- Tenancy: every table holding a company's books has `company_id` and
-- row-level security, enabled with `SELECT visibooks_enable_rls('<table>')`.
-- A transaction from `Store::begin(company_id)` sets `visibooks.company_id`;
-- with it unset (or reset to empty by a pooled connection), those tables
-- return no rows. The app role is not a
-- superuser and cannot bypass RLS, and FORCE applies it to the table owner.
--
-- Access tables (people, companies, grants, agent_keys) have no RLS: they are
-- how a request finds its company, and store code always filters them by the
-- person, key hash or company id explicitly.

CREATE FUNCTION visibooks_enable_rls(tbl regclass) RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
    EXECUTE format('ALTER TABLE %s ENABLE ROW LEVEL SECURITY', tbl);
    EXECUTE format('ALTER TABLE %s FORCE ROW LEVEL SECURITY', tbl);
    EXECUTE format(
        'CREATE POLICY company_isolation ON %s
            USING (company_id = NULLIF(current_setting(''visibooks.company_id'', true), '''')::uuid)
            WITH CHECK (company_id = NULLIF(current_setting(''visibooks.company_id'', true), '''')::uuid)',
        tbl
    );
END $$;

-- A person, known by suite identity (issuer, subject). Never keyed on email.
CREATE TABLE people (
    id uuid PRIMARY KEY,
    issuer text NOT NULL,
    subject text NOT NULL,
    email text NOT NULL,
    name text NOT NULL DEFAULT '',
    created_at timestamptz NOT NULL,
    UNIQUE (issuer, subject)
);

-- A set of books.
CREATE TABLE companies (
    id uuid PRIMARY KEY,
    name text NOT NULL CHECK (length(name) BETWEEN 1 AND 200),
    base_currency text NOT NULL DEFAULT 'USD' CHECK (base_currency ~ '^[A-Z]{3}$'),
    fiscal_year_start_month smallint NOT NULL DEFAULT 1 CHECK (fiscal_year_start_month BETWEEN 1 AND 12),
    created_at timestamptz NOT NULL
);

-- A person's role on a company.
CREATE TABLE grants (
    company_id uuid NOT NULL REFERENCES companies(id),
    person_id uuid NOT NULL REFERENCES people(id),
    role text NOT NULL CHECK (role IN ('viewer', 'accountant', 'admin', 'owner')),
    created_at timestamptz NOT NULL,
    PRIMARY KEY (company_id, person_id)
);
CREATE INDEX grants_person ON grants (person_id);

-- An agent's API key for one company. Only the SHA-256 of the secret is kept.
CREATE TABLE agent_keys (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    name text NOT NULL,
    key_hash bytea NOT NULL UNIQUE,
    scopes text[] NOT NULL,
    created_by uuid NOT NULL REFERENCES people(id),
    created_at timestamptz NOT NULL,
    revoked_at timestamptz
);

-- The audit trail and change feed. Appended in the same transaction as the
-- write it records; never updated or deleted.
CREATE TABLE events (
    id bigserial PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    kind text NOT NULL,
    entity_id uuid,
    actor_kind text NOT NULL CHECK (actor_kind IN ('person', 'agent', 'system')),
    actor_id uuid,
    command text,
    payload jsonb NOT NULL,
    created_at timestamptz NOT NULL
);
CREATE INDEX events_company ON events (company_id, id DESC);
CREATE INDEX events_entity ON events (company_id, entity_id, id DESC) WHERE entity_id IS NOT NULL;
SELECT visibooks_enable_rls('events');

CREATE FUNCTION events_append_only() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'events are append-only';
END $$;
CREATE TRIGGER events_append_only BEFORE UPDATE OR DELETE ON events
    FOR EACH ROW EXECUTE FUNCTION events_append_only();

-- Confirm tokens that were used, so each commits once.
CREATE TABLE used_confirm_tokens (
    company_id uuid NOT NULL REFERENCES companies(id),
    token_hash bytea NOT NULL,
    command text NOT NULL,
    used_at timestamptz NOT NULL,
    PRIMARY KEY (company_id, token_hash)
);
SELECT visibooks_enable_rls('used_confirm_tokens');

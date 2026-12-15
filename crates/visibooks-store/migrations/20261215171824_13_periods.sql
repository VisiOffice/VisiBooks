-- Accounting periods: date ranges per company that control when entries may post.
--
-- No two periods for the same company may overlap, enforced by a GiST exclusion
-- constraint (`btree_gist` is a trusted extension in Postgres, so the non-superuser
-- app role can install it in any database it owns).
--
-- The `locked` status from Rails was never set by any code path and is omitted.

CREATE EXTENSION IF NOT EXISTS btree_gist;

CREATE TABLE periods (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    name text NOT NULL CHECK (length(name) BETWEEN 1 AND 200),
    start_date date NOT NULL,
    end_date date NOT NULL,
    status text NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'closed')),
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,
    CHECK (end_date >= start_date),
    CONSTRAINT periods_no_overlap EXCLUDE USING gist (
        company_id WITH =,
        daterange(start_date, end_date, '[]') WITH &&
    )
);

CREATE INDEX periods_company_start ON periods (company_id, start_date);
SELECT visibooks_enable_rls('periods');

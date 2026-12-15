-- Issue #12: Segments (reporting dimensions).
--
-- Three company-scoped tables, all protected by forced RLS:
--   1. `segment_types`: up to 5 per company, lowercase code `^[a-z][a-z0-9_]*$`.
--   2. `segments`: code unique within type, optional parent of the same type,
--      active flag, and lifecycle status `open | active | complete | closed`.
--   3. `account_segment_requirements`: unique per `(account, segment_type)`.
--
-- `line_segments` is intentionally omitted until issue #16 (journal entries &
-- lines) lands.

CREATE TABLE segment_types (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    name text NOT NULL CHECK (length(name) BETWEEN 1 AND 200),
    code text NOT NULL CHECK (
        length(code) BETWEEN 1 AND 100
        AND code ~ '^[a-z][a-z0-9_]*$'
    ),
    position integer NOT NULL DEFAULT 0,
    active boolean NOT NULL DEFAULT true,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT segment_types_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT segment_types_company_code_unique UNIQUE (company_id, code)
);

CREATE INDEX segment_types_company_order
    ON segment_types (company_id, position, name);

SELECT visibooks_enable_rls('segment_types');

-- Enforce the 5-segment-type-per-company cap atomically in Postgres, serializing
-- concurrent inserts per company via a transaction-scoped advisory lock.
CREATE FUNCTION segment_types_enforce_max() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_advisory_xact_lock(hashtextextended('segment_types:' || NEW.company_id::text, 0));
    IF (SELECT count(*) FROM segment_types WHERE company_id = NEW.company_id) >= 5 THEN
        RAISE EXCEPTION 'maximum of 5 segment types per company'
            USING ERRCODE = '23514', CONSTRAINT = 'segment_types_max_per_company';
    END IF;
    RETURN NEW;
END $$;

CREATE TRIGGER segment_types_max_per_company
    BEFORE INSERT ON segment_types
    FOR EACH ROW EXECUTE FUNCTION segment_types_enforce_max();

CREATE TABLE segments (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    segment_type_id uuid NOT NULL,
    parent_id uuid,
    name text NOT NULL CHECK (length(name) BETWEEN 1 AND 200),
    code text NOT NULL CHECK (length(code) BETWEEN 1 AND 100),
    active boolean NOT NULL DEFAULT true,
    status text NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'active', 'complete', 'closed')),
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT segments_company_type_id_unique UNIQUE (company_id, segment_type_id, id),
    CONSTRAINT segments_company_type_code_unique UNIQUE (company_id, segment_type_id, code),
    CONSTRAINT segments_type_fk FOREIGN KEY (company_id, segment_type_id)
        REFERENCES segment_types (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT segments_parent_fk FOREIGN KEY (company_id, segment_type_id, parent_id)
        REFERENCES segments (company_id, segment_type_id, id)
        ON DELETE SET NULL (parent_id),
    CONSTRAINT segments_parent_not_self CHECK (parent_id IS NULL OR parent_id <> id)
);

CREATE INDEX segments_company_type_name
    ON segments (company_id, segment_type_id, name);

CREATE INDEX segments_parent
    ON segments (company_id, parent_id)
    WHERE parent_id IS NOT NULL;

SELECT visibooks_enable_rls('segments');

CREATE TABLE account_segment_requirements (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    account_id uuid NOT NULL,
    segment_type_id uuid NOT NULL,
    created_at timestamptz NOT NULL,

    CONSTRAINT account_segment_requirements_unique UNIQUE (company_id, account_id, segment_type_id),
    CONSTRAINT account_segment_requirements_account_fk FOREIGN KEY (company_id, account_id)
        REFERENCES accounts (company_id, id)
        ON DELETE CASCADE,
    CONSTRAINT account_segment_requirements_type_fk FOREIGN KEY (company_id, segment_type_id)
        REFERENCES segment_types (company_id, id)
        ON DELETE CASCADE
);

CREATE INDEX account_segment_requirements_type
    ON account_segment_requirements (company_id, segment_type_id);

SELECT visibooks_enable_rls('account_segment_requirements');

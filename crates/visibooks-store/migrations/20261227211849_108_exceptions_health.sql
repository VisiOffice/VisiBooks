-- Issue #108: Exceptions queue sightings, dismissals/snoozes, and daily health
-- snapshots.
--
-- All three tables are company-scoped and protected by forced row-level
-- security (`visibooks_enable_rls`).
--
-- 1. `exception_sightings`:
--    - Tracks `(company_id, category, resource_type, resource_id)` with
--      `first_seen_at` and `last_seen_at` so ages, repeat offenders, and
--      resolution velocity can be computed without mutating on read.
-- 2. `exception_dismissals`:
--    - Snoozes (until `snooze_until`, default 7 days) or permanently dismisses
--      a `(category, resource_type, resource_id)` pair (or whole category when
--      both resource columns are NULL).
--    - `invalidated_reconciliations` and `out_of_sync_assets` require a
--      non-blank `reason` when `action = 'dismissed'` (enforced both in the
--      domain and at the database boundary).
-- 3. `health_snapshots`:
--    - One daily snapshot per `(company_id, snapshot_date)` recording
--      `health_score` (0..=100), severity counts, per-category counts JSONB,
--      and `overdue_ar_total_cents`.
--    - Narrow SELECT-only RLS policy `health_snapshots_worker_lookup` allows
--      the daily background worker to skip companies already snapshotted today
--      without disabling RLS broadly.

CREATE TABLE exception_sightings (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    category text NOT NULL CHECK (length(btrim(category)) BETWEEN 1 AND 100),
    resource_type text CHECK (resource_type IS NULL OR length(btrim(resource_type)) BETWEEN 1 AND 100),
    resource_id uuid,
    first_seen_at timestamptz NOT NULL,
    last_seen_at timestamptz NOT NULL,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT exception_sightings_resource_pair CHECK ((resource_type IS NULL) = (resource_id IS NULL)),
    CONSTRAINT exception_sightings_seen_order CHECK (last_seen_at >= first_seen_at),
    CONSTRAINT exception_sightings_unique UNIQUE NULLS NOT DISTINCT (company_id, category, resource_type, resource_id)
);

CREATE INDEX exception_sightings_company_last_seen
    ON exception_sightings (company_id, last_seen_at DESC, id DESC);

CREATE INDEX exception_sightings_company_category
    ON exception_sightings (company_id, category, last_seen_at DESC);

SELECT visibooks_enable_rls('exception_sightings');

CREATE TABLE exception_dismissals (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    category text NOT NULL CHECK (length(btrim(category)) BETWEEN 1 AND 100),
    resource_type text CHECK (resource_type IS NULL OR length(btrim(resource_type)) BETWEEN 1 AND 100),
    resource_id uuid,
    action text NOT NULL CHECK (action IN ('snoozed', 'dismissed')),
    reason text CHECK (reason IS NULL OR length(reason) <= 2000),
    snooze_until date,
    created_by_kind text NOT NULL CHECK (created_by_kind IN ('person', 'agent', 'system')),
    created_by_id uuid,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT exception_dismissals_resource_pair CHECK ((resource_type IS NULL) = (resource_id IS NULL)),
    CONSTRAINT exception_dismissals_snooze_consistency CHECK (
        (action = 'snoozed' AND snooze_until IS NOT NULL)
        OR (action = 'dismissed' AND snooze_until IS NULL)
    ),
    CONSTRAINT exception_dismissals_reason_required CHECK (
        action <> 'dismissed'
        OR category NOT IN ('invalidated_reconciliations', 'out_of_sync_assets')
        OR (reason IS NOT NULL AND length(btrim(reason)) > 0)
    ),
    CONSTRAINT exception_dismissals_unique UNIQUE NULLS NOT DISTINCT (company_id, category, resource_type, resource_id)
);

CREATE INDEX exception_dismissals_company_action
    ON exception_dismissals (company_id, action, snooze_until);

CREATE INDEX exception_dismissals_company_created
    ON exception_dismissals (company_id, created_at DESC, id DESC);

SELECT visibooks_enable_rls('exception_dismissals');

CREATE TABLE health_snapshots (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    snapshot_date date NOT NULL,
    health_score integer NOT NULL CHECK (health_score BETWEEN 0 AND 100),
    critical_count integer NOT NULL DEFAULT 0 CHECK (critical_count >= 0),
    warning_count integer NOT NULL DEFAULT 0 CHECK (warning_count >= 0),
    info_count integer NOT NULL DEFAULT 0 CHECK (info_count >= 0),
    total_count integer NOT NULL DEFAULT 0 CHECK (total_count >= 0),
    category_counts jsonb NOT NULL DEFAULT '{}'::jsonb CHECK (jsonb_typeof(category_counts) = 'object'),
    overdue_ar_total_cents bigint NOT NULL DEFAULT 0 CHECK (overdue_ar_total_cents >= 0),
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT health_snapshots_company_date_unique UNIQUE (company_id, snapshot_date)
);

CREATE INDEX health_snapshots_company_date
    ON health_snapshots (company_id, snapshot_date DESC);

SELECT visibooks_enable_rls('health_snapshots');

CREATE POLICY health_snapshots_worker_lookup ON health_snapshots
    FOR SELECT
    USING (current_setting('visibooks.health_snapshot_worker', true) = '1');

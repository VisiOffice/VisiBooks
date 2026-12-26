-- Issue #85: Outbound webhooks for books events.
--
-- All three tables are company-scoped and protected by forced RLS:
-- 1. `webhook_endpoints`:
--    - URL, fixed-catalogue subscribed events, status (active/paused/disabled),
--      optional echo-guard `owner_source`, encrypted signing secret
--      (`secret_ciphertext`), failure counter (`consecutive_failures`,
--      auto-disabled at 10), and `created_after_event_id` so newly created
--      endpoints never replay historical events from before they existed.
--    - Narrow SELECT-only worker RLS policy `webhook_endpoints_worker_lookup`
--      lets the background dispatcher discover companies with active endpoints.
-- 2. `webhook_dispatch_cursors`:
--    - Per-company high-water mark (`last_event_id`) into the append-only
--      `events` log so every books webhook is driven strictly from committed
--      event-log rows.
-- 3. `webhook_deliveries`:
--    - One delivery per `(endpoint, event)` with stable `event_id` (= event-log
--      id), exact serialized `request_body`, claim-before-send status
--      (`pending -> sending -> success|deduplicated|failed|suppressed`),
--      growing-backoff `next_attempt_at`, and optional `redelivery_of_id` for
--      manual redeliveries.
--    - Partial unique index guarantees at most one initial delivery per
--      `(company_id, webhook_endpoint_id, event_log_id, event_type)`.
--    - Narrow SELECT-only worker RLS policy `webhook_deliveries_due_worker_lookup`
--      lets the background worker discover companies with due pending retries.

CREATE TABLE webhook_endpoints (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    url text NOT NULL CHECK (length(btrim(url)) BETWEEN 1 AND 2048),
    description text CHECK (description IS NULL OR length(description) <= 500),
    events text[] NOT NULL CHECK (cardinality(events) >= 1),
    status text NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'paused', 'disabled')),
    owner_source text CHECK (owner_source IS NULL OR length(btrim(owner_source)) BETWEEN 1 AND 100),
    secret_ciphertext bytea NOT NULL,
    consecutive_failures integer NOT NULL DEFAULT 0 CHECK (consecutive_failures >= 0),
    last_delivery_at timestamptz,
    disabled_at timestamptz,
    created_after_event_id bigint NOT NULL DEFAULT 0 CHECK (created_after_event_id >= 0),
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT webhook_endpoints_company_id_unique UNIQUE (company_id, id)
);

CREATE INDEX webhook_endpoints_company_created
    ON webhook_endpoints (company_id, created_at DESC, id DESC);

CREATE INDEX webhook_endpoints_active
    ON webhook_endpoints (company_id)
    WHERE status = 'active';

SELECT visibooks_enable_rls('webhook_endpoints');

CREATE POLICY webhook_endpoints_worker_lookup ON webhook_endpoints
    FOR SELECT
    USING (
        current_setting('visibooks.webhook_worker', true) = '1'
        AND status = 'active'
    );

CREATE TABLE webhook_dispatch_cursors (
    company_id uuid PRIMARY KEY REFERENCES companies(id),
    last_event_id bigint NOT NULL DEFAULT 0 CHECK (last_event_id >= 0),
    updated_at timestamptz NOT NULL
);

SELECT visibooks_enable_rls('webhook_dispatch_cursors');

CREATE TABLE webhook_deliveries (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    webhook_endpoint_id uuid NOT NULL,
    event_log_id bigint,
    event_id text NOT NULL CHECK (length(btrim(event_id)) >= 1),
    event_type text NOT NULL CHECK (length(btrim(event_type)) >= 1),
    request_body text NOT NULL,
    status text NOT NULL DEFAULT 'pending' CHECK (
        status IN ('pending', 'sending', 'success', 'failed', 'deduplicated', 'suppressed')
    ),
    http_status integer,
    response_body text,
    error_message text,
    attempt integer NOT NULL DEFAULT 0 CHECK (attempt >= 0),
    max_attempts integer NOT NULL DEFAULT 4 CHECK (max_attempts >= 1),
    next_attempt_at timestamptz,
    last_attempt_at timestamptz,
    delivered_at timestamptz,
    suppressed_at timestamptz,
    redelivery_of_id uuid,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT webhook_deliveries_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT webhook_deliveries_endpoint_fk FOREIGN KEY (company_id, webhook_endpoint_id)
        REFERENCES webhook_endpoints (company_id, id)
        ON DELETE CASCADE,
    CONSTRAINT webhook_deliveries_redelivery_fk FOREIGN KEY (company_id, redelivery_of_id)
        REFERENCES webhook_deliveries (company_id, id)
        ON DELETE SET NULL
);

CREATE UNIQUE INDEX webhook_deliveries_endpoint_event_unique
    ON webhook_deliveries (company_id, webhook_endpoint_id, event_log_id, event_type)
    WHERE event_log_id IS NOT NULL AND redelivery_of_id IS NULL;

CREATE INDEX webhook_deliveries_endpoint_created
    ON webhook_deliveries (company_id, webhook_endpoint_id, created_at DESC, id DESC);

CREATE INDEX webhook_deliveries_due_pending
    ON webhook_deliveries (company_id, next_attempt_at, id)
    WHERE status = 'pending';

SELECT visibooks_enable_rls('webhook_deliveries');

CREATE POLICY webhook_deliveries_due_worker_lookup ON webhook_deliveries
    FOR SELECT
    USING (
        current_setting('visibooks.webhook_worker', true) = '1'
        AND status = 'pending'
    );

-- Event ids come from one sequence and are assigned when a writer inserts,
-- not when it commits, so a cursor that jumps to the highest VISIBLE id can
-- skip a lower id whose transaction commits a moment later. Every statement
-- that inserts events takes a transaction-scoped SHARED advisory lock keyed by
-- the company before any id is assigned; the dispatcher briefly takes the
-- EXCLUSIVE lock (try only, never waits) to read a safe upper bound: once it
-- holds the lock, every id of this company at or below the current maximum
-- belongs to a transaction that has already committed or rolled back.
CREATE FUNCTION visibooks_events_company_lock_key() RETURNS bigint LANGUAGE sql STABLE AS $$
    SELECT hashtextextended('visibooks_events:' || coalesce(current_setting('visibooks.company_id', true), ''), 0)
$$;

CREATE FUNCTION events_lock_company_writers() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_advisory_xact_lock_shared(visibooks_events_company_lock_key());
    RETURN NULL;
END $$;

CREATE TRIGGER events_lock_company_writers BEFORE INSERT ON events
    FOR EACH STATEMENT EXECUTE FUNCTION events_lock_company_writers();

-- Returns NULL when a writer of this company is still in flight (try again on
-- the next pass), else the highest event id that is safe to scan up to.
CREATE FUNCTION webhook_safe_event_bound() RETURNS bigint LANGUAGE plpgsql VOLATILE AS $$
DECLARE
    k bigint := visibooks_events_company_lock_key();
    bound bigint;
BEGIN
    IF NOT pg_try_advisory_lock(k) THEN
        RETURN NULL;
    END IF;
    BEGIN
        SELECT COALESCE(MAX(id), 0) INTO bound FROM events;
    EXCEPTION WHEN OTHERS THEN
        PERFORM pg_advisory_unlock(k);
        RAISE;
    END;
    PERFORM pg_advisory_unlock(k);
    RETURN bound;
END $$;

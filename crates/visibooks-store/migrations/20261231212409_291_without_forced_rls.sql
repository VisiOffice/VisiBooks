-- Issue #291: Helper functions for running migration backfills across all
-- companies on tables protected by forced row-level security.
--
-- Every table created with `visibooks_enable_rls` has `FORCE ROW LEVEL
-- SECURITY`, and migrations run as the non-bypass app role with no
-- `visibooks.company_id` set. A bare `UPDATE`, `INSERT ... SELECT`, or
-- `DELETE` against such a table silently matches zero rows.
--
-- Use `visibooks_without_forced_rls('<table>', $$ ... $$)` for a single-table
-- backfill, or `visibooks_without_forced_rls_tables(ARRAY['t1', 't2']::regclass[], $$ ... $$)`
-- when the backfill writes one forced-RLS table while reading or joining
-- others. Both functions are `SECURITY INVOKER` (only the table owner can
-- alter row-level security), verify every named table currently has forced RLS,
-- and execute inside a subtransaction so `FORCE ROW LEVEL SECURITY` is
-- guaranteed to be restored in the same transaction even if `stmt` raises an
-- error caught by an outer savepoint or exception handler.

CREATE FUNCTION visibooks_without_forced_rls_tables(
    tbls regclass[],
    stmt text
) RETURNS void
LANGUAGE plpgsql
SECURITY INVOKER AS $$
DECLARE
    lifted regclass[];
    t regclass;
    has_rls boolean;
    has_force boolean;
BEGIN
    IF tbls IS NULL OR cardinality(tbls) = 0 THEN
        RAISE EXCEPTION 'visibooks_without_forced_rls requires at least one table';
    END IF;

    IF array_position(tbls, NULL) IS NOT NULL THEN
        RAISE EXCEPTION 'visibooks_without_forced_rls table entry cannot be null';
    END IF;

    IF stmt IS NULL OR length(btrim(stmt)) = 0 THEN
        RAISE EXCEPTION 'visibooks_without_forced_rls requires a non-empty SQL statement';
    END IF;

    -- Deduplicate and sort by OID for deterministic lock acquisition order.
    SELECT array_agg(DISTINCT u ORDER BY u)
      INTO lifted
    FROM unnest(tbls) AS u;

    FOREACH t IN ARRAY lifted LOOP
        SELECT c.relrowsecurity, c.relforcerowsecurity
          INTO has_rls, has_force
        FROM pg_class c
        WHERE c.oid = t AND c.relkind IN ('r', 'p');

        IF NOT FOUND OR NOT has_rls OR NOT has_force THEN
            RAISE EXCEPTION 'table % does not have forced row-level security enabled', t;
        END IF;
    END LOOP;

    BEGIN
        FOREACH t IN ARRAY lifted LOOP
            EXECUTE format('ALTER TABLE %s NO FORCE ROW LEVEL SECURITY', t);
        END LOOP;

        EXECUTE stmt;

        FOREACH t IN ARRAY lifted LOOP
            EXECUTE format('ALTER TABLE %s FORCE ROW LEVEL SECURITY', t);

            SELECT c.relrowsecurity, c.relforcerowsecurity
              INTO has_rls, has_force
            FROM pg_class c
            WHERE c.oid = t;

            IF NOT has_rls OR NOT has_force THEN
                RAISE EXCEPTION 'table % lost forced row-level security during backfill', t;
            END IF;
        END LOOP;
    EXCEPTION WHEN OTHERS THEN
        -- Subtransaction rollback undid every NO FORCE statement and partial
        -- write above, so FORCE ROW LEVEL SECURITY stays active even if the
        -- caller catches the re-raised exception in the same transaction.
        RAISE;
    END;
END $$;

CREATE FUNCTION visibooks_without_forced_rls(
    tbl regclass,
    stmt text
) RETURNS void
LANGUAGE plpgsql
SECURITY INVOKER AS $$
BEGIN
    IF tbl IS NULL THEN
        RAISE EXCEPTION 'visibooks_without_forced_rls table cannot be null';
    END IF;

    PERFORM visibooks_without_forced_rls_tables(ARRAY[tbl], stmt);
END $$;

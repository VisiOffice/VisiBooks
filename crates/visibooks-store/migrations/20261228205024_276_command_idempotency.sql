-- Issue #276: Generalize `payvy_receipts` to also store command-dispatcher
-- idempotency receipts (`kind = 'command_idempotency'`) scoped per
-- `(company_id, actor, command_name, key)` inside the same transaction as the
-- command.
--
-- 1. Extend `payvy_receipts_kind_check` and `payvy_receipts_external_id_check`
--    for `kind = 'command_idempotency'`. The composite key
--    `<actor_tag>|<command_name>|<key>` fits comfortably within 512 bytes
--    (actor tag <= 43, command name <= 64, key <= 255).
-- 2. Partial index on `(created_at, company_id)` for fast retention discovery
--    and per-company purging of expired `command_idempotency` rows without
--    touching permanent `bill` / `vendor_payment` or `http_idempotency` rows.
-- 3. Narrow SELECT-only RLS policy `payvy_receipts_idempotency_purge_worker_lookup`
--    allowing the background retention worker to discover companies that have
--    expired `command_idempotency` rows before opening a company-scoped
--    transaction to delete them.

ALTER TABLE payvy_receipts
    DROP CONSTRAINT IF EXISTS payvy_receipts_kind_check,
    DROP CONSTRAINT IF EXISTS payvy_receipts_external_id_check;

ALTER TABLE payvy_receipts
    ADD CONSTRAINT payvy_receipts_kind_check
        CHECK (kind IN ('bill', 'vendor_payment', 'http_idempotency', 'command_idempotency')),
    ADD CONSTRAINT payvy_receipts_external_id_check
        CHECK (
            (
                kind = 'command_idempotency'
                AND length(btrim(external_id)) BETWEEN 1 AND 512
            )
            OR (
                kind = 'http_idempotency'
                AND length(btrim(external_id)) BETWEEN 1 AND 255
            )
            OR (
                kind IN ('bill', 'vendor_payment')
                AND length(external_id) BETWEEN 1 AND 200
                AND external_id ~ '^[A-Za-z0-9:_-]+$'
            )
        );

CREATE INDEX payvy_receipts_command_idempotency_created_at
    ON payvy_receipts (created_at, company_id)
    WHERE kind = 'command_idempotency';

CREATE POLICY payvy_receipts_idempotency_purge_worker_lookup ON payvy_receipts
    FOR SELECT
    USING (
        current_setting('visibooks.idempotency_purge_worker', true) = '1'
        AND kind = 'command_idempotency'
    );

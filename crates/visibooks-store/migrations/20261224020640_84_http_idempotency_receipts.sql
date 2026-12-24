-- Issue #84: Generalize `payvy_receipts` to also store HTTP `Idempotency-Key`
-- response caches (`kind = 'http_idempotency'`) for the public v1 API creates.
--
-- Reuses the single `payvy_receipts` table, unique key `(company_id, kind, external_id)`,
-- forced RLS policy, and `claim_receipt` concurrency protocol.
-- `response_status` is constrained to 100..=499 so 5xx responses can never be cached.

ALTER TABLE payvy_receipts
    DROP CONSTRAINT IF EXISTS payvy_receipts_kind_check,
    DROP CONSTRAINT IF EXISTS payvy_receipts_external_id_check;

ALTER TABLE payvy_receipts
    ADD CONSTRAINT payvy_receipts_kind_check
        CHECK (kind IN ('bill', 'vendor_payment', 'http_idempotency')),
    ADD CONSTRAINT payvy_receipts_external_id_check
        CHECK (
            (
                kind = 'http_idempotency'
                AND length(btrim(external_id)) BETWEEN 1 AND 255
            )
            OR (
                kind IN ('bill', 'vendor_payment')
                AND length(external_id) BETWEEN 1 AND 200
                AND external_id ~ '^[A-Za-z0-9:_-]+$'
            )
        ),
    ADD COLUMN request_method text,
    ADD COLUMN request_path text,
    ADD COLUMN response_status smallint
        CHECK (response_status IS NULL OR response_status BETWEEN 100 AND 499),
    ADD COLUMN response_body text;

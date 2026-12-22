-- Issue #242: Record accounting `voided_on` date on all four append-only
-- application tables so cash-basis reports keep a voided application in effect
-- for every date on or after `applied_on` and strictly before `voided_on`, and
-- recognise its reversal on `voided_on` without rewriting closed periods.

-- 1. payment_applications
ALTER TABLE payment_applications
    ADD COLUMN voided_on date;

ALTER TABLE payment_applications DISABLE TRIGGER payment_applications_guard_append_only_trigger;

UPDATE payment_applications
SET voided_on = GREATEST((voided_at AT TIME ZONE 'UTC')::date, applied_on)
WHERE status = 'voided' AND voided_on IS NULL;

ALTER TABLE payment_applications ENABLE TRIGGER payment_applications_guard_append_only_trigger;

ALTER TABLE payment_applications
    DROP CONSTRAINT payment_applications_lifecycle_consistency,
    ADD CONSTRAINT payment_applications_lifecycle_consistency CHECK (
        (
            status = 'active'
            AND voided_at IS NULL
            AND voided_on IS NULL
            AND voided_by_kind IS NULL
            AND voided_by_id IS NULL
            AND void_reason IS NULL
        )
        OR (
            status = 'voided'
            AND voided_at IS NOT NULL
            AND voided_on IS NOT NULL
            AND voided_on >= applied_on
            AND void_reason IS NOT NULL
            AND length(btrim(void_reason)) > 0
        )
    );

CREATE INDEX payment_applications_company_applied_on
    ON payment_applications (company_id, applied_on, id);

-- 2. bill_applications
ALTER TABLE bill_applications
    ADD COLUMN voided_on date;

ALTER TABLE bill_applications DISABLE TRIGGER bill_applications_guard_append_only_trigger;

UPDATE bill_applications
SET voided_on = GREATEST((voided_at AT TIME ZONE 'UTC')::date, applied_on)
WHERE status = 'voided' AND voided_on IS NULL;

ALTER TABLE bill_applications ENABLE TRIGGER bill_applications_guard_append_only_trigger;

ALTER TABLE bill_applications
    DROP CONSTRAINT bill_applications_lifecycle_consistency,
    ADD CONSTRAINT bill_applications_lifecycle_consistency CHECK (
        (
            status = 'active'
            AND voided_at IS NULL
            AND voided_on IS NULL
            AND voided_by_kind IS NULL
            AND voided_by_id IS NULL
            AND void_reason IS NULL
        )
        OR (
            status = 'voided'
            AND voided_at IS NOT NULL
            AND voided_on IS NOT NULL
            AND voided_on >= applied_on
            AND void_reason IS NOT NULL
            AND length(btrim(void_reason)) > 0
        )
    );

CREATE INDEX bill_applications_company_applied_on
    ON bill_applications (company_id, applied_on, id);

-- 3. credit_note_applications
ALTER TABLE credit_note_applications
    ADD COLUMN voided_on date;

ALTER TABLE credit_note_applications DISABLE TRIGGER credit_note_applications_guard_append_only_trigger;

UPDATE credit_note_applications
SET voided_on = GREATEST((voided_at AT TIME ZONE 'UTC')::date, applied_on)
WHERE status = 'voided' AND voided_on IS NULL;

ALTER TABLE credit_note_applications ENABLE TRIGGER credit_note_applications_guard_append_only_trigger;

ALTER TABLE credit_note_applications
    DROP CONSTRAINT credit_note_applications_lifecycle_consistency,
    ADD CONSTRAINT credit_note_applications_lifecycle_consistency CHECK (
        (
            status = 'active'
            AND voided_at IS NULL
            AND voided_on IS NULL
            AND voided_by_kind IS NULL
            AND voided_by_id IS NULL
            AND void_reason IS NULL
        )
        OR (
            status = 'voided'
            AND voided_at IS NOT NULL
            AND voided_on IS NOT NULL
            AND voided_on >= applied_on
            AND void_reason IS NOT NULL
            AND length(btrim(void_reason)) > 0
        )
    );

CREATE INDEX credit_note_applications_company_applied_on
    ON credit_note_applications (company_id, applied_on, id);

-- 4. debit_note_applications
ALTER TABLE debit_note_applications
    ADD COLUMN voided_on date;

ALTER TABLE debit_note_applications DISABLE TRIGGER debit_note_applications_guard_append_only_trigger;

UPDATE debit_note_applications
SET voided_on = GREATEST((voided_at AT TIME ZONE 'UTC')::date, applied_on)
WHERE status = 'voided' AND voided_on IS NULL;

ALTER TABLE debit_note_applications ENABLE TRIGGER debit_note_applications_guard_append_only_trigger;

ALTER TABLE debit_note_applications
    DROP CONSTRAINT debit_note_applications_lifecycle_consistency,
    ADD CONSTRAINT debit_note_applications_lifecycle_consistency CHECK (
        (
            status = 'active'
            AND voided_at IS NULL
            AND voided_on IS NULL
            AND voided_by_kind IS NULL
            AND voided_by_id IS NULL
            AND void_reason IS NULL
        )
        OR (
            status = 'voided'
            AND voided_at IS NOT NULL
            AND voided_on IS NOT NULL
            AND voided_on >= applied_on
            AND void_reason IS NOT NULL
            AND length(btrim(void_reason)) > 0
        )
    );

CREATE INDEX debit_note_applications_company_applied_on
    ON debit_note_applications (company_id, applied_on, id);

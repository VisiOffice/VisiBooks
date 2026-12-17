-- Issue #60: Bank reconciliations and reconciliation items.
--
-- A reconciliation proves a GL bank/cash/card (or feed-backed) account against
-- a bank statement for a period. Both tables are company-scoped and protected
-- by forced RLS.
--
-- Database-level invariants:
--   1. At most one non-voided reconciliation per (company_id, account_id, period_id).
--   2. A journal line can be in at most one active reconciliation item across
--      all non-voided reconciliations (voided reconciliations void all items).
--   3. Inactive (reversed/voided) items keep ended_at and non-blank end_reason,
--      and retain journal_line_reference_id + journal_line_snapshot even when
--      journal_line_id is detached (e.g., on opening balance replacement).
--   4. Invalidated reconciliations always record stale_reason and structured
--      invalidation_reasons; non-invalidated reconciliations keep both cleared.

CREATE TABLE reconciliations (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    account_id uuid NOT NULL,
    period_id uuid NOT NULL REFERENCES periods(id) ON DELETE RESTRICT,
    start_date date NOT NULL,
    end_date date NOT NULL,
    ending_balance_cents bigint NOT NULL DEFAULT 0,
    status text NOT NULL DEFAULT 'draft'
        CHECK (status IN ('draft', 'completed', 'voided', 'invalidated')),
    source_kind text NOT NULL DEFAULT 'manual'
        CHECK (source_kind IN ('manual', 'pdf_statement', 'feed_balance_snapshot')),
    stale_reason text
        CHECK (stale_reason IS NULL OR stale_reason IN ('lines_changed', 'entry_reversed', 'period_reopened')),
    invalidation_reasons jsonb NOT NULL DEFAULT '[]'::jsonb
        CHECK (jsonb_typeof(invalidation_reasons) = 'array'),
    snapshot_at timestamptz,
    snapshot_balance_cents bigint,
    statement_document_id uuid,
    completed_at timestamptz,
    completed_by uuid REFERENCES people(id),
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT reconciliations_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT reconciliations_account_fk FOREIGN KEY (company_id, account_id)
        REFERENCES accounts (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT reconciliations_date_order CHECK (end_date >= start_date),
    CONSTRAINT reconciliations_completed_consistency CHECK (
        status <> 'completed' OR completed_at IS NOT NULL
    ),
    CONSTRAINT reconciliations_invalidation_consistency CHECK (
        (status = 'invalidated' AND stale_reason IS NOT NULL)
        OR (status <> 'invalidated' AND stale_reason IS NULL AND invalidation_reasons = '[]'::jsonb)
    )
);

CREATE UNIQUE INDEX reconciliations_one_non_voided_per_account_period
    ON reconciliations (company_id, account_id, period_id)
    WHERE status <> 'voided';

CREATE INDEX reconciliations_company_account_status
    ON reconciliations (company_id, account_id, status, end_date DESC, id DESC);

CREATE INDEX reconciliations_company_period
    ON reconciliations (company_id, period_id);

SELECT visibooks_enable_rls('reconciliations');

CREATE TABLE reconciliation_items (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    reconciliation_id uuid NOT NULL,
    journal_line_id uuid,
    journal_line_reference_id uuid,
    journal_line_snapshot jsonb NOT NULL DEFAULT '{}'::jsonb,
    cleared_on date,
    lifecycle_status text NOT NULL DEFAULT 'active'
        CHECK (lifecycle_status IN ('active', 'reversed', 'voided')),
    created_by_kind text
        CHECK (created_by_kind IS NULL OR created_by_kind IN ('person', 'agent', 'system')),
    created_by_id uuid,
    ended_by_kind text
        CHECK (ended_by_kind IS NULL OR ended_by_kind IN ('person', 'agent', 'system')),
    ended_by_id uuid,
    ended_at timestamptz,
    end_reason text,
    mutation_decision_id uuid,
    evidence jsonb NOT NULL DEFAULT '{}'::jsonb,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT reconciliation_items_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT reconciliation_items_reconciliation_fk FOREIGN KEY (company_id, reconciliation_id)
        REFERENCES reconciliations (company_id, id) ON DELETE CASCADE,
    CONSTRAINT reconciliation_items_journal_line_fk FOREIGN KEY (company_id, journal_line_id)
        REFERENCES journal_lines (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT reconciliation_items_mutation_decision_fk FOREIGN KEY (company_id, mutation_decision_id)
        REFERENCES mutation_decisions (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT reconciliation_items_active_requires_line CHECK (
        lifecycle_status <> 'active' OR journal_line_id IS NOT NULL
    ),
    CONSTRAINT reconciliation_items_created_by_consistency CHECK (
        created_by_id IS NULL OR created_by_kind IN ('person', 'agent')
    ),
    CONSTRAINT reconciliation_items_ended_by_consistency CHECK (
        ended_by_id IS NULL OR ended_by_kind IN ('person', 'agent')
    ),
    CONSTRAINT reconciliation_items_lifecycle_consistency CHECK (
        (
            lifecycle_status = 'active'
            AND ended_at IS NULL
            AND ended_by_kind IS NULL
            AND ended_by_id IS NULL
            AND end_reason IS NULL
        )
        OR (
            lifecycle_status IN ('reversed', 'voided')
            AND ended_at IS NOT NULL
            AND end_reason IS NOT NULL
            AND length(btrim(end_reason)) > 0
        )
    )
);

-- A journal line can be in at most one active reconciliation item across
-- all completed, invalidated, or draft reconciliations for the company.
CREATE UNIQUE INDEX reconciliation_items_one_active_per_line
    ON reconciliation_items (company_id, journal_line_id)
    WHERE lifecycle_status = 'active' AND journal_line_id IS NOT NULL;

CREATE INDEX reconciliation_items_reconciliation
    ON reconciliation_items (company_id, reconciliation_id, lifecycle_status, created_at ASC, id ASC);

CREATE INDEX reconciliation_items_journal_line
    ON reconciliation_items (company_id, journal_line_id)
    WHERE journal_line_id IS NOT NULL;

CREATE INDEX reconciliation_items_journal_line_ref
    ON reconciliation_items (company_id, journal_line_reference_id)
    WHERE journal_line_reference_id IS NOT NULL;

SELECT visibooks_enable_rls('reconciliation_items');

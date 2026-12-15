-- Issue #20: Recurring journal entries, lines, immutable content-addressed rule
-- versions, and scheduled entries. Also adds `contact_id` to `journal_lines` so
-- recurring line contacts are copied onto posted journal entries.
--
-- Every new table holds company-scoped data protected by forced RLS.

ALTER TABLE journal_lines
    ADD COLUMN contact_id uuid;

CREATE INDEX journal_lines_contact
    ON journal_lines (company_id, contact_id)
    WHERE contact_id IS NOT NULL;

CREATE TABLE recurring_journal_entries (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    name text NOT NULL CHECK (length(trim(name)) > 0),
    memo text,
    status text NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'paused', 'terminated')),
    frequency text NOT NULL CHECK (frequency IN ('monthly', 'quarterly', 'annually')),
    posting_day smallint NOT NULL DEFAULT 1 CHECK (posting_day BETWEEN 1 AND 28),
    start_date date NOT NULL,
    end_date date CHECK (end_date IS NULL OR end_date > start_date),
    entry_type text NOT NULL DEFAULT 'standard' CHECK (entry_type IN ('standard', 'adjusting')),
    schedule_horizon_months smallint NOT NULL DEFAULT 12 CHECK (schedule_horizon_months BETWEEN 1 AND 60),
    source text NOT NULL DEFAULT 'manual' CHECK (source IN ('manual', 'fixed_asset')),
    current_rule_version_id uuid,
    created_by uuid REFERENCES people(id),
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT recurring_journal_entries_company_id_unique UNIQUE (company_id, id)
);

CREATE INDEX recurring_journal_entries_company_status
    ON recurring_journal_entries (company_id, status);

CREATE INDEX recurring_journal_entries_company_created
    ON recurring_journal_entries (company_id, created_at DESC, id DESC);

SELECT visibooks_enable_rls('recurring_journal_entries');

CREATE TABLE recurring_entry_lines (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    recurring_entry_id uuid NOT NULL,
    account_id uuid NOT NULL,
    side text NOT NULL CHECK (side IN ('debit', 'credit')),
    amount_cents bigint NOT NULL CHECK (amount_cents > 0),
    memo text,
    contact_id uuid,
    position integer NOT NULL DEFAULT 0,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT recurring_entry_lines_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT recurring_entry_lines_entry_fk FOREIGN KEY (company_id, recurring_entry_id)
        REFERENCES recurring_journal_entries (company_id, id) ON DELETE CASCADE,
    CONSTRAINT recurring_entry_lines_account_fk FOREIGN KEY (company_id, account_id)
        REFERENCES accounts (company_id, id) ON DELETE RESTRICT
);

CREATE INDEX recurring_entry_lines_entry
    ON recurring_entry_lines (company_id, recurring_entry_id, position, id);

CREATE INDEX recurring_entry_lines_account
    ON recurring_entry_lines (company_id, account_id);

SELECT visibooks_enable_rls('recurring_entry_lines');

CREATE TABLE recurring_rule_versions (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    recurring_entry_id uuid NOT NULL,
    version_number integer NOT NULL CHECK (version_number >= 1),
    definition_sha256 text NOT NULL CHECK (definition_sha256 ~ '^[0-9a-f]{64}$'),
    snapshot jsonb NOT NULL DEFAULT '{}'::jsonb,
    evidence jsonb NOT NULL DEFAULT '{}'::jsonb,
    source text NOT NULL,
    created_by uuid REFERENCES people(id),
    created_at timestamptz NOT NULL,

    CONSTRAINT recurring_rule_versions_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT recurring_rule_versions_entry_fk FOREIGN KEY (company_id, recurring_entry_id)
        REFERENCES recurring_journal_entries (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT recurring_rule_versions_number_unique UNIQUE (company_id, recurring_entry_id, version_number),
    CONSTRAINT recurring_rule_versions_sha_unique UNIQUE (company_id, recurring_entry_id, definition_sha256)
);

CREATE INDEX recurring_rule_versions_entry_number
    ON recurring_rule_versions (company_id, recurring_entry_id, version_number DESC);

SELECT visibooks_enable_rls('recurring_rule_versions');

CREATE FUNCTION recurring_rule_versions_immutable() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'recurring_rule_versions are immutable and append-only'
        USING ERRCODE = 'check_violation';
END $$;

CREATE TRIGGER recurring_rule_versions_01_immutable
    BEFORE UPDATE OR DELETE ON recurring_rule_versions
    FOR EACH ROW EXECUTE FUNCTION recurring_rule_versions_immutable();

ALTER TABLE recurring_journal_entries
    ADD CONSTRAINT recurring_journal_entries_current_version_fk
        FOREIGN KEY (company_id, current_rule_version_id)
        REFERENCES recurring_rule_versions (company_id, id)
        DEFERRABLE INITIALLY DEFERRED;

CREATE TABLE scheduled_entries (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    recurring_entry_id uuid NOT NULL,
    scheduled_date date NOT NULL,
    status text NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'posted', 'skipped')),
    journal_entry_id uuid,
    rule_version_id uuid,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT scheduled_entries_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT scheduled_entries_recurring_fk FOREIGN KEY (company_id, recurring_entry_id)
        REFERENCES recurring_journal_entries (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT scheduled_entries_journal_fk FOREIGN KEY (company_id, journal_entry_id)
        REFERENCES journal_entries (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT scheduled_entries_version_fk FOREIGN KEY (company_id, rule_version_id)
        REFERENCES recurring_rule_versions (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT scheduled_entries_unique_date UNIQUE (company_id, recurring_entry_id, scheduled_date),
    CONSTRAINT scheduled_entries_status_journal_consistency CHECK (
        (status = 'posted' AND journal_entry_id IS NOT NULL)
        OR (status <> 'posted' AND journal_entry_id IS NULL)
    )
);

CREATE UNIQUE INDEX scheduled_entries_journal_unique
    ON scheduled_entries (company_id, journal_entry_id)
    WHERE journal_entry_id IS NOT NULL;

CREATE INDEX scheduled_entries_recurring_date
    ON scheduled_entries (company_id, recurring_entry_id, scheduled_date ASC, id ASC);

CREATE INDEX scheduled_entries_status_date
    ON scheduled_entries (company_id, status, scheduled_date ASC, id ASC);

SELECT visibooks_enable_rls('scheduled_entries');

-- Issue #119: Inventory items and append-only stock movement ledger.
--
-- Both tables are company-scoped and isolated by forced RLS.
--
-- Seams for follow-up issues:
--   - Issue #120 (issue to job, adjust, count) writes movements directly to
--     `inventory_movements` with `source_type = 'journal_entry'` and locks items
--     in id order before reading the shelf.
--   - Bills (#87) and vendor debit notes (#90) will add composite FKs from their
--     line tables to `inventory_items (company_id, id) ON DELETE RESTRICT` and
--     write movements with `source_type = 'bill_line'` / `'debit_note_line'`
--     and `journal_entry_id` pointing at the document's posted journal entry.

CREATE TABLE inventory_items (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    name text NOT NULL CHECK (length(trim(name)) BETWEEN 1 AND 200),
    sku text CHECK (sku IS NULL OR length(trim(sku)) BETWEEN 1 AND 100),
    base_unit text NOT NULL DEFAULT 'each' CHECK (
        length(base_unit) BETWEEN 1 AND 32 AND base_unit = lower(trim(base_unit))
    ),
    default_cost_cents bigint CHECK (default_cost_cents IS NULL OR default_cost_cents >= 0),
    inventory_account_id uuid,
    cogs_account_id uuid,
    active boolean NOT NULL DEFAULT true,
    external_source text CHECK (external_source IS NULL OR length(trim(external_source)) > 0),
    external_id text CHECK (external_id IS NULL OR length(trim(external_id)) > 0),
    external_created_at timestamptz,
    external_updated_at timestamptz,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT inventory_items_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT inventory_items_inventory_account_fk FOREIGN KEY (company_id, inventory_account_id)
        REFERENCES accounts (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT inventory_items_cogs_account_fk FOREIGN KEY (company_id, cogs_account_id)
        REFERENCES accounts (company_id, id)
        ON DELETE RESTRICT
);

-- SKU is optional, and unique per company when present.
CREATE UNIQUE INDEX inventory_items_company_sku_unique
    ON inventory_items (company_id, sku)
    WHERE sku IS NOT NULL;

-- External identity uniqueness: unique per (company, external_source, external_id)
-- when external_source is set, and per (company, external_id) when NULL.
CREATE UNIQUE INDEX inventory_items_company_external_unique
    ON inventory_items (company_id, external_source, external_id)
    WHERE external_source IS NOT NULL AND external_id IS NOT NULL;

CREATE UNIQUE INDEX inventory_items_company_external_id_no_source_unique
    ON inventory_items (company_id, external_id)
    WHERE external_source IS NULL AND external_id IS NOT NULL;

CREATE INDEX inventory_items_company_active_name
    ON inventory_items (company_id, lower(name), name, id)
    WHERE active;

CREATE INDEX inventory_items_company_inventory_account
    ON inventory_items (company_id, inventory_account_id)
    WHERE inventory_account_id IS NOT NULL;

-- Enforce that optional account references have valid accounting types:
--   - inventory_account_id: asset with sub_type in ('inventory', 'other_asset')
--   - cogs_account_id: expense
CREATE FUNCTION inventory_items_validate_accounts() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    acct_type text;
    acct_sub_type text;
BEGIN
    IF NEW.inventory_account_id IS NOT NULL THEN
        SELECT account_type, sub_type INTO acct_type, acct_sub_type
        FROM accounts
        WHERE company_id = NEW.company_id
          AND id = NEW.inventory_account_id;

        IF acct_type IS NULL
           OR acct_type <> 'asset'
           OR acct_sub_type IS NULL
           OR acct_sub_type NOT IN ('inventory', 'other_asset') THEN
            RAISE EXCEPTION 'inventory_items.inventory_account_id must reference an asset account with sub_type inventory or other_asset'
                USING ERRCODE = 'check_violation',
                      CONSTRAINT = 'inventory_items_inventory_account_invalid';
        END IF;
    END IF;

    IF NEW.cogs_account_id IS NOT NULL THEN
        SELECT account_type INTO acct_type
        FROM accounts
        WHERE company_id = NEW.company_id
          AND id = NEW.cogs_account_id;

        IF acct_type IS NULL OR acct_type <> 'expense' THEN
            RAISE EXCEPTION 'inventory_items.cogs_account_id must reference an expense account'
                USING ERRCODE = 'check_violation',
                      CONSTRAINT = 'inventory_items_cogs_account_invalid';
        END IF;
    END IF;

    RETURN NEW;
END;
$$;

CREATE TRIGGER inventory_items_validate_accounts_trigger
    BEFORE INSERT OR UPDATE OF inventory_account_id, cogs_account_id ON inventory_items
    FOR EACH ROW
    EXECUTE FUNCTION inventory_items_validate_accounts();

SELECT visibooks_enable_rls('inventory_items');

-- Append-only stock movement ledger.
CREATE TABLE inventory_movements (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    item_id uuid NOT NULL,
    occurred_on date NOT NULL,
    quantity numeric(12, 4) NOT NULL DEFAULT 0.0000,
    value_cents bigint NOT NULL DEFAULT 0,
    unit_cost_snapshot bigint,
    source_type text NOT NULL CHECK (source_type IN ('journal_entry', 'bill_line', 'debit_note_line')),
    -- Required for journal_entry sources; nullable only during Rails import when
    -- bill_line (#87) or debit_note_line (#90) tables have not yet been imported.
    source_id uuid,
    journal_entry_id uuid,
    segment_id uuid,
    provisional boolean NOT NULL DEFAULT false,
    reversal_of_id uuid,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT inventory_movements_moves_something CHECK (quantity <> 0 OR value_cents <> 0),
    CONSTRAINT inventory_movements_journal_source_id CHECK (
        source_type <> 'journal_entry' OR source_id IS NOT NULL
    ),
    CONSTRAINT inventory_movements_no_self_reversal CHECK (
        reversal_of_id IS NULL OR reversal_of_id <> id
    ),
    CONSTRAINT inventory_movements_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT inventory_movements_item_fk FOREIGN KEY (company_id, item_id)
        REFERENCES inventory_items (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT inventory_movements_journal_entry_fk FOREIGN KEY (company_id, journal_entry_id)
        REFERENCES journal_entries (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT inventory_movements_segment_fk FOREIGN KEY (company_id, segment_id)
        REFERENCES segments (company_id, id)
        ON DELETE RESTRICT,
    CONSTRAINT inventory_movements_reversal_of_fk FOREIGN KEY (company_id, reversal_of_id)
        REFERENCES inventory_movements (company_id, id)
        ON DELETE RESTRICT
);

-- A movement can only be reversed once.
CREATE UNIQUE INDEX inventory_movements_company_reversal_of_unique
    ON inventory_movements (company_id, reversal_of_id)
    WHERE reversal_of_id IS NOT NULL;

CREATE INDEX inventory_movements_company_item_date
    ON inventory_movements (company_id, item_id, occurred_on, id);

CREATE INDEX inventory_movements_company_occurred_on
    ON inventory_movements (company_id, occurred_on);

CREATE INDEX inventory_movements_company_source
    ON inventory_movements (company_id, source_type, source_id)
    WHERE source_id IS NOT NULL;

CREATE INDEX inventory_movements_company_journal_entry
    ON inventory_movements (company_id, journal_entry_id)
    WHERE journal_entry_id IS NOT NULL;

CREATE INDEX inventory_movements_company_provisional
    ON inventory_movements (company_id, item_id, occurred_on)
    WHERE provisional;

-- Movements are append-only: corrections are new movements, never edits or deletes.
CREATE FUNCTION inventory_movements_append_only() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'inventory_movements rows are append-only and cannot be modified or deleted'
        USING ERRCODE = 'check_violation',
              CONSTRAINT = 'inventory_movements_append_only';
END;
$$;

CREATE TRIGGER inventory_movements_append_only_trigger
    BEFORE UPDATE OR DELETE ON inventory_movements
    FOR EACH ROW
    EXECUTE FUNCTION inventory_movements_append_only();

SELECT visibooks_enable_rls('inventory_movements');

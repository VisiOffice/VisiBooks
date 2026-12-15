-- Maps Rails primary keys to VisiBooks UUIDs per company so imports are
-- idempotent and rerunnable, and lineage from old records still resolves.
CREATE TABLE import_id_map (
    company_id uuid NOT NULL REFERENCES companies(id),
    rails_table text NOT NULL,
    rails_id bigint NOT NULL,
    new_id uuid NOT NULL,
    imported_at timestamptz NOT NULL,
    PRIMARY KEY (company_id, rails_table, rails_id)
);
CREATE INDEX import_id_map_new_id ON import_id_map (company_id, rails_table, new_id);
SELECT visibooks_enable_rls('import_id_map');

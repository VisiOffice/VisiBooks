-- Issue #33: Ledger export archives (owner's copy).
--
-- Company-scoped table protected by forced RLS. Records metadata for each
-- generated format-v2 ZIP archive; archive bytes live in blob storage at
-- `blob_key`.

CREATE TABLE ledger_exports (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    format_version integer NOT NULL CHECK (format_version >= 1),
    snapshot_at timestamptz NOT NULL,
    as_of date NOT NULL,
    database_snapshot text NOT NULL CHECK (length(database_snapshot) > 0),
    filename text NOT NULL CHECK (length(filename) BETWEEN 1 AND 255),
    blob_key text NOT NULL UNIQUE CHECK (length(blob_key) > 0),
    sha256 text NOT NULL CHECK (sha256 ~ '^[0-9a-f]{64}$'),
    byte_size bigint NOT NULL CHECK (byte_size > 0),
    uncompressed_bytes bigint NOT NULL CHECK (uncompressed_bytes > 0),
    row_counts jsonb NOT NULL,
    created_by uuid REFERENCES people(id),
    created_at timestamptz NOT NULL
);

CREATE INDEX ledger_exports_company_created
    ON ledger_exports (company_id, created_at DESC, id DESC);

SELECT visibooks_enable_rls('ledger_exports');

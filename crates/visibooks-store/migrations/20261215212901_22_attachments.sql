-- Issue #22: Attachments on ledger records.
--
-- Company-scoped table protected by forced RLS. Blobs are keyed by attachment
-- id (unique `blob_key`) so attaching the same file twice to one record creates
-- independent objects and deleting one never deletes another's blob.

CREATE TABLE attachments (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    record_type text NOT NULL CHECK (record_type IN (
        'journal_entry',
        'imported_transaction',
        'invoice',
        'bill',
        'payment',
        'vendor_payment',
        'credit_note',
        'debit_note'
    )),
    record_id uuid NOT NULL,
    filename text NOT NULL CHECK (length(filename) BETWEEN 1 AND 255),
    content_type text NOT NULL CHECK (content_type IN (
        'application/pdf',
        'image/png',
        'image/jpeg',
        'image/gif',
        'image/webp'
    )),
    file_size_bytes bigint NOT NULL CHECK (file_size_bytes > 0 AND file_size_bytes <= 20971520),
    sha256 text NOT NULL CHECK (sha256 ~ '^[0-9a-f]{64}$'),
    blob_key text NOT NULL UNIQUE CHECK (length(blob_key) > 0),
    uploaded_by uuid REFERENCES people(id),
    created_at timestamptz NOT NULL
);

CREATE INDEX attachments_company_record
    ON attachments (company_id, record_type, record_id, created_at DESC, id DESC);

SELECT visibooks_enable_rls('attachments');

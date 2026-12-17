-- Issue #123: Year-end tax documents (1099, 1098, W-2, W-9, and other) per company and year.
--
-- Company-scoped table protected by forced RLS. Blobs are stored under a
-- company/year/SHA-256 key (`companies/<company_id>/tax_documents/<year>/<sha256>.<ext>`).
-- `blob_key` is intentionally non-unique so uploading the same file twice for a
-- year (or importing duplicate Rails rows) succeeds cleanly; delete removes the
-- blob only once no remaining row in the company references it.

CREATE TABLE tax_documents (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    year integer NOT NULL CHECK (year BETWEEN 2001 AND 2099),
    kind text NOT NULL DEFAULT 'other' CHECK (kind IN (
        'other',
        'form_1099',
        'form_1098',
        'w9',
        'w2'
    )),
    contact_id uuid,
    counterparty text,
    description text,
    filename text NOT NULL CHECK (length(filename) BETWEEN 1 AND 255),
    content_type text NOT NULL CHECK (content_type IN (
        'application/pdf',
        'text/csv',
        'image/jpeg',
        'image/png'
    )),
    file_size_bytes bigint NOT NULL CHECK (file_size_bytes > 0 AND file_size_bytes <= 20971520),
    sha256 text NOT NULL CHECK (sha256 ~ '^[0-9a-f]{64}$'),
    blob_key text NOT NULL CHECK (length(blob_key) > 0),
    uploaded_by uuid REFERENCES people(id),
    archived_at timestamptz,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT tax_documents_contact_fk FOREIGN KEY (company_id, contact_id)
        REFERENCES contacts (company_id, id) ON DELETE RESTRICT
);

CREATE INDEX tax_documents_company_year
    ON tax_documents (company_id, year, created_at DESC, id DESC);

CREATE INDEX tax_documents_company_year_kind
    ON tax_documents (company_id, year, kind, created_at DESC, id DESC);

CREATE INDEX tax_documents_company_blob_key
    ON tax_documents (company_id, blob_key);

CREATE INDEX tax_documents_company_contact
    ON tax_documents (company_id, contact_id)
    WHERE contact_id IS NOT NULL;

SELECT visibooks_enable_rls('tax_documents');

-- Issue #104: Receipt documents inbox and durable bill-review hand-off records.
--
-- 1. `receipt_documents`: company-scoped receipts arriving by upload or email,
--    protected by forced RLS. Blobs are stored under a company/SHA-256 key
--    (`companies/<company_id>/receipts/<sha256>.<ext>`), and `(company_id, sha256)`
--    is unique so duplicate uploads return the existing record.
-- 2. `receipt_bill_review_handoffs`: durable audit record written atomically
--    whenever a PDF receipt is routed out of the receipt inbox into bill review
--    (Payvy destination, SEAM(#130)). A receipt is never routed/deleted without
--    a persisted hand-off row, and the PDF blob stays in storage for delivery.

CREATE TABLE receipt_documents (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    source_type text NOT NULL DEFAULT 'upload' CHECK (source_type IN ('upload', 'email')),
    status text NOT NULL DEFAULT 'received' CHECK (status IN (
        'received',
        'extracting',
        'needs_review',
        'ready',
        'attached',
        'error'
    )),
    document_type text NOT NULL DEFAULT 'receipt' CHECK (document_type IN ('receipt', 'unknown')),
    blob_key text NOT NULL CHECK (length(blob_key) > 0),
    sha256 text NOT NULL CHECK (sha256 ~ '^[0-9a-f]{64}$'),
    filename text NOT NULL CHECK (length(filename) BETWEEN 1 AND 255),
    content_type text NOT NULL CHECK (content_type IN (
        'application/pdf',
        'image/png',
        'image/jpeg',
        'image/gif',
        'image/webp'
    )),
    file_size_bytes bigint NOT NULL CHECK (file_size_bytes > 0 AND file_size_bytes <= 20971520),
    email_from text,
    email_subject text,
    email_received_at timestamptz,
    generated_from text,
    classification_signals jsonb NOT NULL DEFAULT '{}'::jsonb,
    extracted_merchant_name text,
    extracted_transaction_date date,
    extracted_total_cents bigint,
    extracted_tax_cents bigint,
    extracted_currency text NOT NULL DEFAULT 'USD' CHECK (extracted_currency ~ '^[A-Z]{3}$'),
    extracted_card_last4 text CHECK (extracted_card_last4 IS NULL OR extracted_card_last4 ~ '^[0-9]{4}$'),
    extraction_result jsonb NOT NULL DEFAULT '{}'::jsonb,
    extraction_method text,
    extraction_version integer NOT NULL DEFAULT 1,
    extraction_success boolean,
    extraction_error text,
    extraction_duration_ms integer,
    page_count integer,
    missing_required_fields jsonb NOT NULL DEFAULT '[]'::jsonb,
    contact_id uuid,
    imported_transaction_id uuid,
    attached_at timestamptz,
    uploaded_by uuid REFERENCES people(id),
    archived_at timestamptz,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT receipt_documents_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT receipt_documents_company_sha256_unique UNIQUE (company_id, sha256),
    CONSTRAINT receipt_documents_contact_fk FOREIGN KEY (company_id, contact_id)
        REFERENCES contacts (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT receipt_documents_imported_transaction_fk FOREIGN KEY (company_id, imported_transaction_id)
        REFERENCES imported_transactions (company_id, id) ON DELETE RESTRICT,
    CONSTRAINT receipt_documents_attached_consistency CHECK (
        (imported_transaction_id IS NULL AND attached_at IS NULL AND status <> 'attached')
        OR (imported_transaction_id IS NOT NULL AND attached_at IS NOT NULL AND status = 'attached')
    )
);

CREATE INDEX receipt_documents_company_created
    ON receipt_documents (company_id, created_at DESC, id DESC);

CREATE INDEX receipt_documents_company_status
    ON receipt_documents (company_id, status, created_at DESC, id DESC);

CREATE INDEX receipt_documents_company_doc_type
    ON receipt_documents (company_id, document_type, created_at DESC, id DESC);

CREATE INDEX receipt_documents_company_txn
    ON receipt_documents (company_id, imported_transaction_id)
    WHERE imported_transaction_id IS NOT NULL;

CREATE INDEX receipt_documents_company_contact
    ON receipt_documents (company_id, contact_id)
    WHERE contact_id IS NOT NULL;

SELECT visibooks_enable_rls('receipt_documents');

CREATE TABLE receipt_bill_review_handoffs (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    receipt_document_id uuid NOT NULL,
    destination text NOT NULL DEFAULT 'payvy' CHECK (destination IN ('payvy')),
    status text NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'sent', 'failed')),
    source_type text NOT NULL CHECK (source_type IN ('upload', 'email')),
    document_type text NOT NULL CHECK (document_type IN ('receipt', 'unknown')),
    blob_key text NOT NULL CHECK (length(blob_key) > 0),
    sha256 text NOT NULL CHECK (sha256 ~ '^[0-9a-f]{64}$'),
    filename text NOT NULL CHECK (length(filename) BETWEEN 1 AND 255),
    content_type text NOT NULL CHECK (content_type = 'application/pdf'),
    file_size_bytes bigint NOT NULL CHECK (file_size_bytes > 0 AND file_size_bytes <= 20971520),
    email_from text,
    email_subject text,
    email_received_at timestamptz,
    handed_off_by_kind text CHECK (
        handed_off_by_kind IS NULL OR handed_off_by_kind IN ('person', 'agent', 'system')
    ),
    handed_off_by_id uuid,
    external_reference text,
    handed_off_at timestamptz NOT NULL,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT receipt_bill_review_handoffs_company_id_unique UNIQUE (company_id, id),
    CONSTRAINT receipt_bill_review_handoffs_company_sha256_unique UNIQUE (company_id, sha256),
    CONSTRAINT receipt_bill_review_handoffs_actor_consistency CHECK (
        handed_off_by_id IS NULL OR handed_off_by_kind IN ('person', 'agent')
    )
);

CREATE INDEX receipt_bill_review_handoffs_company_handed_off
    ON receipt_bill_review_handoffs (company_id, handed_off_at DESC, id DESC);

CREATE INDEX receipt_bill_review_handoffs_company_blob_key
    ON receipt_bill_review_handoffs (company_id, blob_key);

SELECT visibooks_enable_rls('receipt_bill_review_handoffs');

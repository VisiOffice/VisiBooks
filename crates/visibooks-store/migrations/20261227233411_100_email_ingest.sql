-- Issue #100: Email ingest webhook, inbox routing decisions, and email metadata
-- on receipt documents and bill-review hand-offs.
--
-- 1. `email_ingest_routes`: persists ONE routing decision per
--    `(company_id, message_id)` across all attachment posts and retries so a
--    multi-attachment email is never split between VisiBooks and Payvy.
--    Protected by forced RLS.
-- 2. `receipt_documents`: adds whitelisted/truncated `email_headers` and
--    worker-reported `dropped_attachments`.
-- 3. `receipt_bill_review_handoffs`: allows direct email-ingested bills
--    (`receipt_document_id` nullable, `document_type` includes `'bill'`,
--    `content_type` allows all attachment types) and stores `generated_from`,
--    `email_headers`, `dropped_attachments`, and `classification_signals`.

CREATE TABLE email_ingest_routes (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id),
    message_id text NOT NULL CHECK (length(message_id) BETWEEN 1 AND 1000),
    route text NOT NULL CHECK (route IN ('visibooks', 'payvy')),
    forward_to text,
    contact_id uuid,
    email_from text,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT email_ingest_routes_company_message_unique UNIQUE (company_id, message_id),
    CONSTRAINT email_ingest_routes_forward_consistency CHECK (
        (route = 'visibooks' AND forward_to IS NULL)
        OR (route = 'payvy' AND forward_to IS NOT NULL AND length(forward_to) > 0)
    ),
    CONSTRAINT email_ingest_routes_contact_fk FOREIGN KEY (company_id, contact_id)
        REFERENCES contacts (company_id, id) ON DELETE SET NULL
);

CREATE INDEX email_ingest_routes_company_contact
    ON email_ingest_routes (company_id, contact_id)
    WHERE contact_id IS NOT NULL;

SELECT visibooks_enable_rls('email_ingest_routes');

ALTER TABLE receipt_documents
    ADD COLUMN email_headers jsonb NOT NULL DEFAULT '{}'::jsonb,
    ADD COLUMN dropped_attachments jsonb NOT NULL DEFAULT '[]'::jsonb;

ALTER TABLE receipt_bill_review_handoffs
    ALTER COLUMN receipt_document_id DROP NOT NULL,
    DROP CONSTRAINT receipt_bill_review_handoffs_document_type_check,
    ADD CONSTRAINT receipt_bill_review_handoffs_document_type_check
        CHECK (document_type IN ('receipt', 'unknown', 'bill')),
    DROP CONSTRAINT receipt_bill_review_handoffs_content_type_check,
    ADD CONSTRAINT receipt_bill_review_handoffs_content_type_check
        CHECK (content_type IN (
            'application/pdf',
            'image/png',
            'image/jpeg',
            'image/gif',
            'image/webp'
        )),
    ADD COLUMN generated_from text,
    ADD COLUMN email_headers jsonb NOT NULL DEFAULT '{}'::jsonb,
    ADD COLUMN dropped_attachments jsonb NOT NULL DEFAULT '[]'::jsonb,
    ADD COLUMN classification_signals jsonb NOT NULL DEFAULT '{}'::jsonb;

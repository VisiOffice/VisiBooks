-- Issue #105: Crash-safe receipt extraction & OCR job queue.
--
-- Mirrors `push_outbox`:
-- 1. Enqueued inside the originating command's transaction (`receipt.upload`,
--    `receipt.reextract`, or email ingest once #100 lands). Rolled-back
--    commands and previews never enqueue a job.
-- 2. Background worker claims `pending -> processing` (`attempts += 1`) and
--    commits before downloading the blob or running PDF/image OCR. A crash
--    mid-run leaves the row in `processing`; after the lease expires it is
--    reclaimed (failing permanently once `max_attempts` is exceeded).
-- 3. Forced RLS scopes rows to `company_id`, with a narrow SELECT-only worker
--    lookup policy (`visibooks.receipt_extraction_worker = '1'`) to discover
--    due jobs across companies.

CREATE TABLE receipt_extraction_jobs (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES companies(id) ON DELETE CASCADE,
    receipt_document_id uuid NOT NULL,
    status text NOT NULL DEFAULT 'pending' CHECK (
        status IN ('pending', 'processing', 'completed', 'skipped', 'failed')
    ),
    attempts integer NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    max_attempts integer NOT NULL DEFAULT 3 CHECK (max_attempts >= 1),
    last_attempt_at timestamptz,
    next_attempt_at timestamptz,
    error text,
    completed_at timestamptz,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,

    CONSTRAINT receipt_extraction_jobs_receipt_fk FOREIGN KEY (company_id, receipt_document_id)
        REFERENCES receipt_documents (company_id, id) ON DELETE CASCADE
);

CREATE INDEX receipt_extraction_jobs_company_created
    ON receipt_extraction_jobs (company_id, created_at DESC, id DESC);

CREATE INDEX receipt_extraction_jobs_company_receipt
    ON receipt_extraction_jobs (company_id, receipt_document_id, created_at DESC);

CREATE INDEX receipt_extraction_jobs_due_pending
    ON receipt_extraction_jobs (next_attempt_at, id)
    WHERE status = 'pending';

CREATE UNIQUE INDEX receipt_extraction_jobs_one_pending_per_receipt
    ON receipt_extraction_jobs (company_id, receipt_document_id)
    WHERE status = 'pending';

SELECT visibooks_enable_rls('receipt_extraction_jobs');

CREATE POLICY receipt_extraction_jobs_due_worker_lookup ON receipt_extraction_jobs
    FOR SELECT
    USING (
        current_setting('visibooks.receipt_extraction_worker', true) = '1'
        AND status IN ('pending', 'processing')
    );

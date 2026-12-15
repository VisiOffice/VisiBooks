-- Issue #21: Move CSV journal upload file storage to object storage (`blob_key`).
--
-- New uploads write raw CSV bytes to `BlobStore` keyed by upload id and leave
-- `raw_csv` NULL. Legacy rows that still have `raw_csv` populated continue to
-- work on `csv_import.confirm`; imported Rails rows have both columns NULL.

ALTER TABLE csv_uploads
    ADD COLUMN blob_key text CHECK (blob_key IS NULL OR length(blob_key) > 0);

CREATE UNIQUE INDEX csv_uploads_blob_key_unique
    ON csv_uploads (blob_key)
    WHERE blob_key IS NOT NULL;

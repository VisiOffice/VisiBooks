-- Issue #107: Per-company override for 30-day receipt coverage exclusion patterns.
--
-- NULL means use the built-in generic default patterns in `visibooks_domain::receipt_coverage`;
-- an empty array (`'{}'::text[]`) disables exclusions; a non-empty array replaces
-- the defaults with the company's validated case-insensitive regex patterns.

ALTER TABLE company_settings
    ADD COLUMN receipt_coverage_exclusion_patterns text[] NULL
        CHECK (
            receipt_coverage_exclusion_patterns IS NULL
            OR cardinality(receipt_coverage_exclusion_patterns) <= 100
        );

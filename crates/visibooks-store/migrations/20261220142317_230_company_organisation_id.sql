-- Issue #230: link companies to a Visi suite organisation on hosted installs.
-- Self-hosted installations leave organisation_id NULL.

ALTER TABLE companies
    ADD COLUMN organisation_id uuid;

CREATE INDEX companies_organisation
    ON companies (organisation_id)
    WHERE organisation_id IS NOT NULL;

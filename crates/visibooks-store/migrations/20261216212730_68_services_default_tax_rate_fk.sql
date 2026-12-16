-- Issue #68 follow-up: services and tax rates were built in parallel (#68, #69),
-- so `services.default_tax_rate_id` shipped without a foreign key. Both are on
-- main now; add it.
ALTER TABLE services
    ADD CONSTRAINT services_default_tax_rate_fk
    FOREIGN KEY (company_id, default_tax_rate_id)
    REFERENCES tax_rates (company_id, id)
    ON DELETE SET NULL (default_tax_rate_id);

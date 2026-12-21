-- Part of #88: Add the foreign key from `clearing_settlements.vendor_payment_id`
-- to `vendor_payments(company_id, id)` now that `vendor_payments` has landed
-- (resolving the SEAM(#88) note in `20261217222037_58_clearing_settlements.sql`).

ALTER TABLE clearing_settlements
    ADD CONSTRAINT clearing_settlements_vendor_payment_fk
    FOREIGN KEY (company_id, vendor_payment_id)
    REFERENCES vendor_payments (company_id, id)
    ON DELETE RESTRICT;

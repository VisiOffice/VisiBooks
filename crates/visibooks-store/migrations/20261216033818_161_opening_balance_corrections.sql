-- Issue #161: Allow correcting opening balances after other entries have posted
-- by reversing the current opening entry and posting a linked replacement.
--
-- Narrow `journal_entries_one_opening_per_company` so reversed historical
-- opening entries can remain in the ledger alongside the single active
-- (draft or posted) opening entry for the company.
--
-- `journal_entries_guard_immutable` already permits transitioning a posted
-- opening entry to `reversed` with `reversed_by_id` set while still refusing
-- in-place edits or deletes on locked opening entries and all reversed entries.

DROP INDEX journal_entries_one_opening_per_company;

CREATE UNIQUE INDEX journal_entries_one_opening_per_company
    ON journal_entries (company_id)
    WHERE kind = 'opening' AND status <> 'reversed';

# Company Cutover Checklist (Rails to VisiBooks)

Cutover happens one company at a time. Before traffic moves to VisiBooks, the
imported ledger is verified to the cent against the frozen Rails snapshot, every
difference is explained and signed off by the company owner, and the
verification report is archived with the cutover record.

## Prerequisites

- The VisiBooks target database is migrated and reachable via `DATABASE_URL`.
- A read-only Postgres connection string for the legacy Rails database is set in
  `RAILS_DATABASE_URL` (the importer and verifier also enforce
  `SET TRANSACTION READ ONLY` on the Rails connection).
- The `visibooks-import-rails` binary is built from the release commit being
  deployed:

  ```bash
  cargo build --release -p visibooks-import-rails
  ```

- Choose a directory for the permanent cutover record for this company (for
  example `cutover-records/company-<RAILS_COMPANY_ID>-<YYYY-MM-DD>/`).

Set the shared variables for the cutover session:

```bash
export RAILS_DATABASE_URL="postgres://readonly@<rails-db-host>/visiapi_production"
export DATABASE_URL="postgres://visibooks@<target-db-host>/visibooks"
export RAILS_COMPANY_ID="<teams.id>"
export CUTOVER_DIR="cutover-records/company-${RAILS_COMPANY_ID}-$(date -u +%Y-%m-%d)"
mkdir -p "${CUTOVER_DIR}"
```

## Optional Dry Run (Before Freeze)

Run a dry-run import before taking the company read-only to surface any flagged
rows early:

```bash
visibooks-import-rails import \
  --rails-company "${RAILS_COMPANY_ID}" \
  --dry-run \
  > "${CUTOVER_DIR}/dry-run-import.json"
```

Review `flagged` in `dry-run-import.json` and resolve any blocking data issues
in Rails before scheduling the cutover window.

## Per-Company Switch Procedure

### 1. Make the company read-only in the Rails app

Freeze writes for this company in the Rails app (pause background jobs, webhooks,
bank feed syncs, and API/UI mutations for `teams.id = ${RAILS_COMPANY_ID}`) so
the Rails snapshot does not change after the final import begins. Confirm no
in-flight writes remain for the company before proceeding.

### 2. Run the final import

Run the idempotent import against the frozen Rails database and save its JSON
report with the cutover record:

```bash
visibooks-import-rails import \
  --rails-company "${RAILS_COMPANY_ID}" \
  > "${CUTOVER_DIR}/final-import.json"
```

Review `totals` and `flagged` in `final-import.json`. The importer records all
`(company_id, rails_table, rails_id) -> new_id` mappings in `import_id_map`.

### 3. Verify to the cent

Run `verify-import` to compare the imported company in VisiBooks against the
Rails snapshot:

```bash
visibooks-import-rails verify-import \
  --rails-company "${RAILS_COMPANY_ID}" \
  --output "${CUTOVER_DIR}/verify-report.json"
```

This writes two files and prints the text summary:

- `${CUTOVER_DIR}/verify-report.json` — full machine-readable comparison report
- `${CUTOVER_DIR}/verify-report.txt` — human-readable summary for owner review

Exit codes:

- `0` (`PASS`): zero unexplained differences.
- `1` (`FAIL`): one or more unexplained differences were found (do not cut over).
- `2`: operational error (database connection failure, missing company import,
  or unreadable output path).

#### What is checked today

- **Trial balance at every period end** (to the cent): per-account debits,
  credits, normal-side balance, and period grand totals, computed on the Rust
  side with `reports::posted_lines_as_of` and `ledger::trial_balance`.
- **General ledger per account per period** (to the cent and exact line count):
  opening balance, period debits, period credits, closing balance, and line
  count, computed on the Rust side with `reports::posted_account_totals_before`,
  `reports::posted_detail_lines_in_range`, and
  `general_ledger::account_general_ledger`.
- **AR aging as of the verification date** (to the cent, per currency):
  computed on the Rust side with `visibooks_store::ar_aging::load_ar_aging_inputs`
  and `visibooks_domain::ar_aging::compute_ar_aging`, compared against legacy
  Rails and Rails recomputed under the rebuild's as-of + unapplied-payment
  rules, along with the functional-currency A/R control account tie-out.
- **Period and account mappings**: verifies every Rails period and account is
  mapped in `import_id_map` with matching dates and account metadata, and that
  no extra unmapped periods or accounts exist in VisiBooks.

#### Explained vs. unexplained differences

Every difference between legacy Rails and VisiBooks is classified by
recomputing the Rails snapshot under the rebuild's rules rather than guessing:

- `reversals_on_own_date`: VisiBooks includes posted and reversed entries of
  every entry type (including `reversing` entries) each on its own `entry_date`,
  whereas legacy Rails excluded reversed originals and reversing entries from
  the Trial Balance and default General Ledger.
- `inactive_accounts_retained`: VisiBooks keeps inactive accounts with
  historical activity on the Trial Balance so totals always tie to the ledger,
  whereas legacy Rails dropped inactive accounts.
- `ar_aging_as_of_and_unapplied`: VisiBooks computes AR aging as of the
  verification date from posted invoices and active payment applications dated
  on or before `as_of` and shows unapplied confirmed payments separately,
  whereas legacy Rails read current `balance_due_cents` and omitted unapplied
  payments.

If recomputing Rails with those rules matches VisiBooks to the cent, the
difference is marked `explained`. Any other mismatch is marked `unexplained`
and fails verification (`exit 1`).

#### Areas reported as `not_checked` (Phase 2)

Until Phase 2 subledgers and bank feeds land, `verify-report.json` explicitly
lists these areas as `not_checked` rather than silently omitting them:

- `ap_aging`
- `open_items`
- `bank_balances`

Before signing off on a company that uses AR/AP or bank feeds in production,
confirm those subledgers are either unused for the company or wait until their
Phase 2 importers and checks are enabled.

#### Owner sign-off and archival

- Every difference (including `explained` differences) must be reviewed and
  approved by the company owner.
- Save `final-import.json`, `verify-report.json`, `verify-report.txt`, and the
  owner's approval note in the permanent cutover record.

### 4. Repoint clients to VisiBooks

Once verification passes (`exit 0`) and the owner has signed off:

1. Point the **web app** for this company to the VisiBooks API.
2. Point the **desktop app** to the VisiBooks API.
3. Re-issue or repoint **agent keys** (MCP / REST) to VisiBooks.
4. Point **Payvy** integrations and webhooks for this company to VisiBooks.

Monitor the first reads and writes in the VisiBooks event log and server logs
to confirm normal operation.

## Rollback Rule

**Rollback is lifting read-only mode in the Rails app.**

- Rollback is safe and lossless **only until the first write lands in
  VisiBooks** for that company.
- Once a write commits in VisiBooks (visible in `events` for `company_id` after
  the `import.rails_completed` event), the two ledgers have diverged and lifting
  read-only in Rails is no longer a clean rollback. Any reversal after that
  point requires manually reconciling or replaying post-cutover entries.

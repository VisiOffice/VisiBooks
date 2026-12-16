# Ledger Export Format v2

The ledger export archive is a portable, self-contained ZIP snapshot of one company's
double-entry ledger (the owner's copy). Opening and verifying the archive requires only
standard ZIP, CSV, JSON, and SHA-256 tools—no VisiBooks software or active subscription.

It is a **ledger snapshot**, not a full business backup or restore format. Drafts,
segments, bills, invoices, payment objects, reconciliations, attachments, cash-basis
reports, consolidation, credentials, and private settings are excluded; posted ledger
effects of business documents are included in `journal_entries.csv` and
`journal_lines.csv`.

---

## Commands and Delivery

- **`ledger_export.create`** (`Routine`, `person_only: true`, permission: `admin` —
  requires `owner` or `admin` role on the company).
  - Acquires a nonblocking, per-company PostgreSQL advisory lock
    (`pg_try_advisory_xact_lock`); concurrent exports for the same company fail
    immediately with `export_in_progress`.
  - Opens a dedicated `REPEATABLE READ, READ ONLY` transaction scoped to the company
    by forced row-level security.
  - Loads all allowlisted source tables and live report outputs inside that single MVCC
    snapshot, independently recomputes the Trial Balance and General Ledger from the
    exported source rows, and compares them to the live reports. Any mismatch aborts
    with `export_integrity_mismatch` and stores nothing.
  - Packs the verified files into a DEFLATE-compressed ZIP archive, rechecks the
    caller's role after generation, records metadata in `ledger_exports`, appends the
    `ledger_export.generated` audit event (carrying `export_id`, `format_version`,
    `snapshot_at`, `as_of`, `database_snapshot`, `sha256`, `byte_size`, and
    `uncompressed_bytes`), stores the archive in object storage (`BlobStore`), and
    returns the metadata alongside a signed, expiring download URL (`download_url`,
    default 1-hour TTL) served by `GET /api/blobs/download` (or an S3/R2 presigned
    GET URL).
  - If the audit event or transaction commit fails, no archive is retained or delivered
    (rollback cleans up any uploaded blob).
- **`ledger_export.list`** (`Read`, permission: `admin` — requires `owner` or `admin`
  role; never available to agent keys because agent keys cannot hold `admin`).
  - Lists past exports for the company (newest first, optional `limit` 1..=200,
    default 50) with fresh signed download URLs.
- **Download endpoint** (`GET /api/blobs/download?token=...` for local storage):
  - Serves `Content-Type: application/zip`,
    `Content-Disposition: attachment; filename="visibooks-ledger-<company_id>-<as_of>.zip"`,
    `X-Content-Type-Options: nosniff`, and `Cache-Control: private, no-store`.

---

## Archive Layout

Every v2 ZIP archive contains exactly nine UTF-8 files at the archive root:

1. `accounts.csv` — all accounts (active and inactive)
2. `periods.csv` — all accounting periods and their `open`/`closed` status
3. `journal_entries.csv` — all `posted` and `reversed` journal entries (every
   `entry_type` and `kind`, including future-dated entries; no drafts)
4. `journal_lines.csv` — all journal lines belonging to the exported entries
5. `trial_balance.csv` — accrual, unsegmented Trial Balance through `as_of`
6. `general_ledger.csv` — accrual, unsegmented per-account General Ledger detail
   from `from` through `as_of`
7. `general_ledger_balances.csv` — per-account opening and closing balances (all
   accounts, including inactive and zero-activity accounts)
8. `README.txt` — human-readable reader contract shipped inside the archive
9. `manifest.json` — machine-readable verification metadata (pretty-printed JSON with
   trailing newline; not listed in `manifest.files` because it cannot self-hash)

---

## CSV Encoding and Spreadsheet Escaping

All `.csv` files follow RFC 4180 with these exact conventions:

- **Encoding & line endings**: UTF-8 without BOM, CRLF (`\r\n`) record separators.
- **Null vs. empty string**: empty unquoted cells (`,,`) represent `null`; quoted empty
  cells (`,"",`) represent the empty string `""`.
- **Types**:
  - IDs: canonical lowercase hyphenated UUIDv7 strings.
  - Monetary amounts: base-10 integer minor units (cents), never floating-point.
  - Dates: ISO 8601 `YYYY-MM-DD`.
  - Timestamps: UTC ISO 8601 with microsecond precision
    `YYYY-MM-DDTHH:MM:SS.ffffffZ`.
  - Booleans: `true` or `false`.
- **Spreadsheet formula-injection escaping (losslessly reversible)**:
  - Account numbers (`accounts.csv` `number` and `trial_balance.csv` `account_number`)
    **always** have one leading apostrophe (`'`) prepended to preserve leading zeros
    (e.g., `0010` → `'0010`).
  - Other text columns (`name`, `account_name`, `memo`, `adjustment_reason`) have one
    leading apostrophe (`'`) prepended **if and only if** the value begins with:
    - an apostrophe (`'`), tab (`\t`), carriage return (`\r`), or line feed (`\n`), OR
    - a formula operator (`=`, `+`, `-`, `@`), optionally preceded by any Unicode
      whitespace.
  - Ordinary text and enum labels (`posted`, `asset`, `debit`, etc.), numbers (including
    negative balances), booleans, dates, timestamps, and UUIDs are **never** prefixed.
  - **Unescaping**: for any text or account-number cell, strip at most one leading
    apostrophe (`cell.strip_prefix('\'').unwrap_or(cell)`). This recovers every
    possible UTF-8 string losslessly, including strings that originally began with one
    or more apostrophes. Never unescape untrusted text before opening it in a
    spreadsheet application.

---

## Allowlisted Columns

Columns are explicit static allowlists (never database-column reflection).

### `accounts.csv` (ordered by `id ASC`)
`id, number, name, account_type, normal_balance, active, parent_id, sub_type`

### `periods.csv` (ordered by `id ASC`)
`id, name, start_date, end_date, status`

### `journal_entries.csv` (ordered by `id ASC`)
`id, period_id, entry_date, memo, status, entry_type, kind, source, posted_at, reversal_of_id, reversed_by_id, adjusts_entry_id, adjustment_reason`

### `journal_lines.csv` (ordered by `id ASC`)
`id, journal_entry_id, account_id, position, memo, debit_amount_minor, credit_amount_minor`

### `trial_balance.csv` (ordered by `account_number ASC, account_id ASC`)
`account_id, account_number, account_name, account_type, normal_balance, active, debit_total_minor, credit_total_minor, balance_minor`

### `general_ledger.csv` (grouped by account in `accounts.csv` order; within each account ordered by `entry_date ASC, id ASC`)
`account_id, id, journal_entry_id, entry_date, entry_type, status, memo, debit_minor, credit_minor, running_balance_minor`

### `general_ledger_balances.csv` (one row per account in `accounts.csv` order)
`account_id, opening_balance_minor, closing_balance_minor`

---

## Report Semantics and Verification

All reports in the archive are **accrual, unsegmented**, through
`manifest.reports.as_of` (the UTC calendar date of `manifest.snapshot.taken_at`).

They follow VisiBooks' single ledger-wide inclusion rule:

- Include all `posted` **and** `reversed` entries (`status IN ('posted', 'reversed')`)
  of **every** `entry_type` (`standard`, `adjusting`, `closing`, `reversing`), each
  counted on its own `entry_date <= as_of`.
- Drafts and entries dated after `as_of` are excluded from reports (future-dated posted
  entries still appear in `journal_entries.csv` and `journal_lines.csv`).
- **Inactive accounts** with eligible activity on or before `as_of` are **included** in
  `trial_balance.csv` (never silently dropped).
- Same-date reversals cancel to zero; later-date void-reversals preserve closed-period
  historical balances.
- `manifest.reports.from` is the earliest eligible `entry_date <= as_of`, or `as_of` if
  the company has no eligible entries. Consequently, every account's GL
  `opening_balance_minor` is `0`.
- Line memos in `general_ledger.csv` use the line's memo when non-blank, otherwise
  falling back to the parent entry's memo when non-blank (else `null`).
- Balances are signed in each account's `normal_balance` direction (`debit - credit`
  for debit-normal accounts, `credit - debit` for credit-normal accounts).
- No balancing plug is ever added.

Before creating the ZIP, the server verifies:

1. Referential closure of `accounts`, `periods`, `journal_entries`, and
   `journal_lines` (and confirms no `draft` entry leaked into the snapshot).
2. Exact equality between `trial_balance` recomputed from the exported rows and live
   `report.trial_balance` inside the same `REPEATABLE READ` snapshot.
3. Exact equality between every account's `general_ledger` recomputed from the exported
   rows and live `report.general_ledger` inside the same snapshot.
4. Every account's GL `opening_balance_minor == 0` and `closing_balance_minor` equals
   its `trial_balance.csv` `balance_minor` (or `0` if it had no activity).

---

## Limits and Concurrency

- **Row limit**: 100,000 rows per source table (`accounts`, `periods`,
  `journal_entries`, `journal_lines`). Exceeding this refuses with `export_too_large`
  (never silently truncates).
- **Byte limits**: 64 MiB expanded source data (measured in Postgres before loading
  rows) and 64 MiB total uncompressed archive output. Exceeding either refuses with
  `export_too_large`.
- **Concurrency**: at most one export per company runs at a time via a nonblocking
  PostgreSQL transaction advisory lock (`export_in_progress`). Different companies may
  export concurrently.
- **No 20-second synchronous ceiling**: because archive generation writes to object
  storage and returns a signed download URL rather than streaming inline through a
  30-second web proxy, v2 drops v1's hard 20-second wall-clock and 5-second statement
  cutoffs (and the storage + signed-URL contract supports offloading generation to a
  background job in the future without breaking callers).

---

## Differences from Format v1 (Rails)

| Area | Format v1 (Rails) | Format v2 (VisiBooks rebuild) |
|---|---|---|
| **Format version** | `version: 1` | `version: 2` |
| **Report inclusion rule** | Excluded `status = reversed` and `entry_type = reversing` pairs. | Unified ledger-wide rule: includes `posted` and `reversed` entries of **every** `entry_type` (`standard`, `adjusting`, `closing`, `reversing`), each on its own `entry_date <= as_of`. Same-date reversals still net to zero; later-date void-reversals preserve closed-period balances. |
| **Inactive accounts in `trial_balance.csv`** | Dropped inactive accounts from `trial_balance.csv` (which could make `in_balance: false` when an inactive account had activity). | Keeps inactive accounts with activity in `trial_balance.csv` so balanced books always balance (`in_balance: true`, `difference_minor: 0`). |
| **`trial_balance.csv` columns** | 8 columns (omitted `active`). | Adds `active` boolean column (`account_id, account_number, account_name, account_type, normal_balance, active, debit_total_minor, credit_total_minor, balance_minor`). |
| **`general_ledger.csv` columns** | 8 columns (omitted `entry_type`, `status`). | Adds `entry_type` and `status` columns (`account_id, id, journal_entry_id, entry_date, entry_type, status, memo, debit_minor, credit_minor, running_balance_minor`) so reversed and reversing lines are explicit. |
| **GL memo fallback** | `line.memo \|\| entry.memo` (only fell back on `NULL`). | Whitespace-blank line memos also fall back to non-blank entry memos, matching `report.general_ledger`. |
| **Identifiers** | Base-10 database integers. | Canonical lowercase hyphenated UUIDv7 strings. |
| **Manifest entity block** | Polymorphic `owner: { type, id, name, currency }`. | Unified `company: { id, name, base_currency, fiscal_year_start_month }`. |
| **Manifest `reports` & `verification`** | `reports.source_report: "trial_balance"`; `verification` omitted `difference_minor`. | `reports.inclusion_rule: "posted_and_reversed_all_types_on_entry_date"`; `verification` includes `difference_minor`. |
| **Manifest `exclusions`** | Listed `"dimensions"`. | Lists `"segments"` (matching the rebuild's terminology). |
| **`periods.csv` status** | `open`, `closed`, or unused `locked`. | `open` or `closed` (`locked` was removed in the rebuild). |
| **Delivery & timeout** | Synchronous HTTP ZIP response bounded by a 20 s wall-clock budget and 5 s statement timeout, with `X-Ledger-Export-SHA256` response header. | Command (`ledger_export.create`) stores ZIP in `BlobStore`, returns `sha256`, sizes, and a signed download URL (`/api/blobs/download` or S3/R2 presigned URL). Drops the 20 s ceiling. |
| **Concurrency lock** | Single database-wide advisory lock across all companies. | Per-company nonblocking advisory lock (`export_in_progress`), allowing different companies to export in parallel. |
| **Authorization** | Personal owner, direct business admin with Books admin, or explicit per-membership export grant (`books_export_allowed`) for bookkeeper+ with GL scope. | Company `owner` or `admin` (`Permission::Admin`, `person_only` for `create`, agent keys refused on both `create` and `list`). Separate export grant for non-admin roles is not yet implemented. |

# Beancount Ledger Export (Format v1)

Alongside the format-v2 multi-CSV ZIP archive (`format: "archive"`), VisiBooks can
export a company's posted double-entry ledger as a single deterministic UTF-8
`.beancount` plain-text file accepted by `bean-check`.

---

## Command and Delivery

- **`ledger_export.create`** (`Routine`, `person_only: true`, permission: `admin` —
  requires `owner` or `admin` role on the company):
  - Pass `{"format": "beancount"}` to generate a `.beancount` export (omitting `format`
    or passing `{"format": "archive"}` generates the default format-v2 ZIP archive).
  - Runs inside one company-scoped `REPEATABLE READ, READ ONLY` transaction under the
    per-company nonblocking advisory lock (`export_in_progress`).
  - Stores the UTF-8 file in blob storage at
    `companies/<company_id>/ledger_exports/<export_id>.beancount`, records metadata in
    `ledger_exports` (`format = "beancount"`, `format_version = 1`), emits
    `ledger_export.generated`, and returns a signed expiring download URL served with:
    - `Content-Type: text/plain; charset=utf-8`
    - `Content-Disposition: attachment; filename="visibooks-ledger-<company_id>-<as_of>.beancount"`
- **`ledger_export.list`** returns both `archive` and `beancount` exports with their
  `format` field and fresh signed download URLs.

---

## Determinism Guarantee

The `.beancount` file body contains **no export timestamp, no export UUID, and no
database snapshot identifier**. Every section (`open`, interleaved `balance`/transactions,
and `close`) is sorted by canonical keys so exporting the same books at two different
points in time produces byte-identical UTF-8 output and the exact same SHA-256 digest.

---

## Account Naming and Mapping

Every VisiBooks account (active and inactive) is mapped into Beancount's five root
accounts, preserving `parent_id` hierarchies as colon-separated path segments:

| VisiBooks `account_type` | Beancount Root |
|---|---|
| `asset` | `Assets` |
| `liability` | `Liabilities` |
| `equity` | `Equity` |
| `revenue` | `Income` |
| `expense` | `Expenses` |

### Segment Sanitization Rules

Each account name segment is sanitized to match `^[A-Z][A-Za-z0-9-]*$` (accepted by
both Beancount v2 and v3):

1. Apostrophes (`'` and `’`) are removed (`Owner's Equity` → `Owners-Equity`).
2. Contiguous ASCII alphanumeric runs become hyphen-separated tokens with the first
   ASCII letter of each token uppercased while preserving inner casing/acronyms
   (`Operating Checking` → `Operating-Checking`, `COGS` → `COGS`).
3. Names with no ASCII alphanumerics fall back to `Account-<sanitized-number>` (or
   `Account`).
4. Segments beginning with an ASCII digit are prefixed with `A`
   (`401(k) Payable` → `A401-K-Payable`).
5. **Collision resolution**: accounts are assigned in `(depth ASC, number ASC, id ASC)`
   order. If two sibling accounts sanitize to the same full path, the second appends
   `-<sanitized-account-number>` (and `-2`, `-3`, ... if still needed).

### `open` and `close` Directives

- Every account receives an `open` directive dated
  `min(account.created_at::date, ledger_start_date, earliest_activity_date)` so every
  transaction and balance assertion referencing it falls on or after `open`, carrying:
  - `visibooks-account-id`: canonical UUIDv7 of the account
  - `visibooks-account-number`: original VisiBooks account number
  - Commodity list: distinct currencies posted to that account (defaulting to
    `company.base_currency`).
- Every inactive account (`active = false`) receives a `close` directive dated
  `max(open_date, account.updated_at::date, latest_activity_date, latest_balance_assertion_date)`.

---

## Transactions and Metadata

Every `posted` and `reversed` journal entry is exported (drafts are excluded). Reversed
entries and their reversing entries are **both** included, each on its own `entry_date`,
matching VisiBooks' single ledger-wide inclusion rule.

- **Payee and narration**:
  - Contact present + memo present: `YYYY-MM-DD * "Payee" "Memo"`
  - Contact present + blank memo: `YYYY-MM-DD * "Payee" ""`
  - No contact + memo present: `YYYY-MM-DD * "Memo"`
  - Neither present: `YYYY-MM-DD * ""`
- **Transaction metadata**:
  - `visibooks-id`: canonical UUIDv7 of the journal entry
  - `visibooks-number`: linked document number (`invoice_number`, `bill_number`,
    `credit_note_number`, or `debit_note_number`) when present; otherwise deterministic
    `JE-0001`, `JE-0002`, ... in chronological `(entry_date ASC, id ASC)` order
  - `visibooks-status`: `"posted"` or `"reversed"`
  - `visibooks-entry-type`: `"standard"`, `"adjusting"`, `"closing"`, or `"reversing"`
  - `visibooks-kind`: `"opening"` when `kind = opening`
  - `visibooks-reversal-of` / `visibooks-reversed-by`: linked entry UUID when applicable
- **Postings and amounts**:
  - Formatted directly from integer `Cents` as exact 2-decimal numbers (no floats):
    debit lines are positive (`100.00 USD`), credit lines are negative (`-100.00 USD`).
  - Commodity is the entry's currency (originating document currency if linked, else
    `company.base_currency`).
  - Line-level memos appear as posting metadata `visibooks-memo`.
  - Line segments appear as posting metadata `segment-<sanitized-type-code>: "<segment_code>"`
    (keeping per-line segment attribution exact when lines in the same entry carry
    different segments).

---

## Completed Reconciliation `balance` Assertions

In Beancount, `YYYY-MM-DD balance Account Amount CURRENCY` is evaluated at the
**beginning** of `YYYY-MM-DD` (before transactions dated `YYYY-MM-DD`).

- For each `completed` reconciliation with statement `end_date`, the assertion is emitted
  on `end_date + 1 day` so all transactions on `end_date` are included, with:
  - Signed amount normalized into Beancount's debit-positive convention (positive for
    bank/asset balances; negative for credit-card/liability balances owed).
  - Metadata `visibooks-reconciliation-id`, `visibooks-statement-date`, and
    `visibooks-source-kind`.
- If a completed reconciliation has uncleared in-transit items dated on or before
  `end_date` such that the book balance through `end_date` differs from the bank
  statement balance, an explanatory comment is emitted instead of a failing assertion so
  `bean-check` still accepts the exported file.

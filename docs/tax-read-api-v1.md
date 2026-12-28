# Tax Read API (`v1`)

Versioned, strictly read-only HTTP contract for the tax product and other
read-only financial consumers.

## Versioning & Surface Separation

- Base path: `/api/v1/books/tax/...`
- Contract version: `v1`
- Decoupled from the MCP/agent surface so changes to agent tools or workflows
  do not break tax integrations.
- Every endpoint dispatches exclusively through registered read commands in the
  VisiBooks command registry (`company.get`, `report.trial_balance`,
  `report.profit_loss`, `report.snapshot`, `bank_transaction.list`,
  `report.account_activity`, `ledger.lineage`). None of these endpoints mutate
  state or append events to the audit log.

## Authentication & Entity Scoping

- Send `Authorization: Bearer vbk_<token>` using an API key holding the `read`
  scope.
- Read-only connector keys (`read_only = true`, `scopes = ["read"]`, OAuth
  consent scope `books.read` via `SEAM(#34)`) can call all six endpoints on
  their granted companies and are refused on every write endpoint across REST,
  commands, and MCP.
- Target entity selection (required on every endpoint except `entities`):
  - Pass `entity_id=<company_uuid>` as a query parameter or
    `X-Books-Entity-Id: <company_uuid>` as a request header.
  - If both are sent, they must match (`400 VALIDATION_ERROR` otherwise).
  - If a key is granted access to exactly one company, omitting `entity_id`
    defaults to that company.
  - If a key is granted access to multiple companies, omitting `entity_id`
    returns `403 ENTITY_REQUIRED`.
  - Requesting any company not granted to the key returns
    `403 ENTITY_NOT_GRANTED`.
- Preconditions on the five entity-scoped endpoints:
  - Entity must have opened books (`ledger_start_date` set); otherwise
    `412 BOOKS_NOT_SETUP`.
  - Entity must not have agent access paused; otherwise `423 AGENTS_PAUSED`.
- All monetary fields use `*_minor` integer cents (`i64`, never floating-point).
- `basis` accepts `accrual` or `cash` (case-insensitive). When omitted, it
  defaults to the entity's configured `default_basis` setting (`accrual` if
  unset).

## Endpoints

### 1. List granted entities

`GET /api/v1/books/tax/entities`

Lists every company this key is authorized to read, ordered deterministically by
company UUID. Does not require `entity_id` or `BOOKS_NOT_SETUP`.

Backing command: `company.get` (per granted company).

```json
{
  "api_version": "v1",
  "entities": [
    {
      "entity_id": "01950000-0000-7000-8000-000000000001",
      "name": "Northwind LLC",
      "access": "grant",
      "base_currency": "USD",
      "fiscal_year_start_month": 1
    }
  ]
}
```

- `access`: `"grant"` for keys with explicit multi-company grants, `"bound"`
  for single-company bound keys.

### 2. Trial balance

`GET /api/v1/books/tax/trial_balance?entity_id=<uuid>&as_of=YYYY-MM-DD&basis=accrual|cash`

- `as_of`: optional inclusive cutoff date (`YYYY-MM-DD`); defaults to today.
- `basis`: optional (`accrual` or `cash`); defaults to the entity's
  `default_basis`.

Backing command: `report.trial_balance`.

```json
{
  "basis": "cash",
  "as_of": "2026-09-19",
  "ledger_fingerprint": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
  "lines": [
    {
      "account_id": "01950000-0000-7000-8000-000000000010",
      "account_code": "4100",
      "account_name": "Consulting Revenue",
      "account_type": "revenue",
      "debit_minor": 1400,
      "credit_minor": 32400,
      "balance_minor": 31000
    }
  ]
}
```

#### `ledger_fingerprint` semantics

Compatibility note: the previous implementation's agent trial-balance route
always returned `ledger_fingerprint: null` (its trial balance never set the
value). Clients that treated `null` as "unknown" keep working. The format below
extends that implementation's tax-package fingerprint (`id:date:debit:credit`
over posted lines) with the account and entry status, so it changes on
reversal and voids as well as on new postings.

64-character lowercase hex SHA-256 digest computed deterministically over every
non-draft ledger line contributing to the trial balance on or before `as_of`
under the requested `basis`, sorted ascending by
`(line_id, entry_date, account_id, debit_minor, credit_minor, status)` and
formatted one record per line as:

```text
<line_id>:<entry_date>:<account_id>:<debit_minor>:<credit_minor>:<status>\n
```

Invariants:
- **Reads never change it** (independent of request timestamp).
- **Drafts never change it** (draft entries are excluded).
- **Posting** any entry dated on or before `as_of` changes it.
- **Reversing** any entry dated on or before `as_of` changes it.
- **Void-reversing** an entry originally dated on or before `as_of` (e.g.
  voiding a posted invoice, bill, payment, or journal entry into a later open
  period) changes it because the original entry's `status` transitions from
  `posted` to `reversed`.
- On `cash` basis, it hashes the cash-basis lines on or before `as_of`, so
  unapplied accrual invoices/bills do not change it while applying or voiding
  payments/credits on or before `as_of` does.

### 3. Profit and loss

`GET /api/v1/books/tax/profit_loss?entity_id=<uuid>&from=YYYY-MM-DD&to=YYYY-MM-DD&basis=accrual|cash`

- `from`: optional inclusive start date (`YYYY-MM-DD`); defaults to the first
  day of the current month.
- `to`: optional inclusive end date (`YYYY-MM-DD`); defaults to today.
- `basis`: optional (`accrual` or `cash`); defaults to the entity's
  `default_basis`.

Backing command: `report.profit_loss`.

```json
{
  "basis": "accrual",
  "period": { "from": "2026-01-01", "to": "2026-09-19" },
  "totals": {
    "revenue_minor": 64000,
    "expenses_minor": 14250,
    "net_income_minor": 49750
  },
  "accounts": [
    {
      "account_id": "01950000-0000-7000-8000-000000000010",
      "account_code": "4100",
      "account_name": "Consulting Revenue",
      "account_type": "revenue",
      "amount_minor": 64000
    },
    {
      "account_id": "01950000-0000-7000-8000-000000000011",
      "account_code": "6200",
      "account_name": "Vehicle Expense",
      "account_type": "expense",
      "amount_minor": 14250
    }
  ]
}
```

### 4. Snapshot

`GET /api/v1/books/tax/snapshot?entity_id=<uuid>&as_of=YYYY-MM-DD&from=YYYY-MM-DD&basis=accrual|cash`

- `as_of`: optional inclusive balance sheet cutoff and P&L end date; defaults to
  today.
- `from`: optional inclusive P&L start date; defaults to January 1 of `as_of`'s
  year.
- `basis`: optional (`accrual` or `cash`); defaults to the entity's
  `default_basis`.

Backing commands: `report.snapshot` and `bank_transaction.list`.

```json
{
  "as_of": "2026-09-19",
  "period": { "from": "2026-01-01", "to": "2026-09-19" },
  "basis": "accrual",
  "balance_sheet": {
    "assets_minor": 100000,
    "liabilities_minor": 20000,
    "equity_minor": 42500,
    "current_earnings_minor": 37500,
    "in_balance": true
  },
  "profit_loss": {
    "revenue_minor": 50000,
    "expenses_minor": 12500,
    "net_income_minor": 37500
  },
  "workload": {
    "pending_transactions": 3,
    "pending_by_feed": {
      "01950000-0000-7000-8000-000000000020": 3
    },
    "draft_entries": 1
  }
}
```

### 5. Account activity

`GET /api/v1/books/tax/account_activity?entity_id=<uuid>&account_id=<uuid>&from=YYYY-MM-DD&to=YYYY-MM-DD&basis=accrual|cash&limit=500&cursor=<token>`

- Provide exactly one of `account_id` (UUID) or `account_number` (string).
- `from`: optional inclusive start date; defaults to January 1 of today's year.
- `to`: optional inclusive end date; defaults to today.
- `basis`: optional (`accrual` or `cash`); defaults to the entity's
  `default_basis`.
- `limit`: optional integer `1..=500` (default `500`).
- `cursor`: optional continuation cursor from a previous `next_cursor`.

Backing command: `report.account_activity`.

```json
{
  "account": {
    "id": "01950000-0000-7000-8000-000000000005",
    "number": "1010",
    "name": "Operating Checking",
    "type": "asset",
    "normal_balance": "debit"
  },
  "basis": "accrual",
  "from": "2026-01-01",
  "to": "2026-09-19",
  "line_count": 1,
  "net_change_minor": 50000,
  "range_net_change_minor": 50000,
  "truncated": false,
  "next_cursor": null,
  "lines": [
    {
      "date": "2026-01-15",
      "entry_id": "01950000-0000-7000-8000-000000000030",
      "line_id": "01950000-0000-7000-8000-000000000031",
      "memo": "Client retainer deposit",
      "debit_minor": 50000,
      "credit_minor": 0
    }
  ]
}
```

- `net_change_minor` and `range_net_change_minor` are signed in the account's
  `normal_balance` direction (`debit - credit` for debit-normal accounts,
  `credit - debit` for credit-normal accounts).

### 6. Lineage

`GET /api/v1/books/tax/lineage?entity_id=<uuid>&record_type=journal_entry|journal_line|bank_transaction&record_id=<uuid>`

Also accepts the legacy explicit subject parameter forms (mutually exclusive
with `record_type`/`record_id`):
- `journal_entry_id=<uuid>`
- `journal_line_id=<uuid>`
- `bank_transaction_id=<uuid>`

Backing command: `ledger.lineage`.

```json
{
  "lineage": {
    "subject": {
      "type": "journal_entry",
      "id": "01950000-0000-7000-8000-000000000030"
    },
    "lineage_status": "complete",
    "lifecycle": { "...": "..." },
    "origin": { "...": "..." },
    "authorization": { "...": "..." },
    "actor": { "...": "..." },
    "rule": { "...": "..." },
    "evidence": { "...": "..." },
    "missing": []
  }
}
```

## Error Envelope & Stable Codes

Every error response uses:

```json
{
  "error": {
    "code": "ENTITY_NOT_GRANTED",
    "message": "API key has no access to this entity",
    "details": {}
  }
}
```

| Code | HTTP Status | Meaning |
| --- | --- | --- |
| `UNAUTHORIZED` | 401 | Missing, invalid, revoked, or expired Bearer API key |
| `FORBIDDEN` | 403 | API key is paused or lacks access |
| `SCOPE_MISSING` | 403 | API key lacks the `read` scope |
| `ENTITY_NOT_GRANTED` | 403 | Requested `entity_id` / `X-Books-Entity-Id` is not granted to this key |
| `ENTITY_REQUIRED` | 403 | Multi-entity key omitted both `entity_id` and `X-Books-Entity-Id` |
| `BOOKS_NOT_SETUP` | 412 | Target entity has not opened books (`ledger_start_date` missing) |
| `AGENTS_PAUSED` | 423 | Agent access is paused on the target entity |
| `VALIDATION_ERROR` | 400 | Malformed date, backwards date range, invalid `basis`, mismatched header/query entity, or invalid `account_id`/`limit` |
| `INVALID_LINEAGE_SUBJECT` | 400 | Missing, ambiguous, unknown `record_type`, or invalid UUID on `lineage` |
| `ACCOUNT_NOT_FOUND` | 404 | Unknown `account_id` or `account_number` on `account_activity` |
| `NOT_FOUND` | 404 | Target record not found on `lineage` |

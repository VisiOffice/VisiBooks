# Payvy Ledger API

Machine-to-machine recording API used by Payvy to post and void approved vendor
bills in VisiBooks and to maintain its local catalog cache. This API never calls
a bank, approves a bill, or funds a payment.

## Authentication & Authorization

- Send `Authorization: Bearer vbk_<token>` using a company-scoped API key.
- Optional `X-Books-Entity-Id: <company_uuid>` header (or `entity_id` query
  parameter) is verified against the key's bound company (`403 ENTITY_NOT_GRANTED`
  on mismatch).
- Read endpoints require the `read` scope.
- Write endpoints require the `post` scope, `read_only = false`, and editor
  access (`accountant`, `admin`, or `owner` role for the key's creator; `viewer`
  is refused with `403 FORBIDDEN`).
- Paused agent access on the company returns `423 AGENTS_PAUSED`.
- Every endpoint dispatches through a registered `payvy.*` command; these
  commands are not exposed as MCP agent tools.

## Bill Recording

### Post (or replay) a bill

`PUT /api/v1/books/bills/by_external/payvy/{external_id}`

```json
{
  "bill": {
    "contact_id": "<vendor_uuid>",
    "vendor_invoice_number": "NW-1001",
    "issue_date": "2026-11-12",
    "due_date": "2026-11-26",
    "currency": "USD",
    "notes": "Container rental",
    "document_url": "https://app.payvy.example/bills/uuid",
    "service_period": { "starts_on": "2026-11-01", "ends_on": "2026-11-28" },
    "lines": [
      {
        "account_id": "<expense_account_uuid>",
        "amount_cents": 33000,
        "description": "Rental",
        "segment_id": "<segment_uuid>"
      }
    ]
  }
}
```

- `external_id` must match `^[A-Za-z0-9:_-]{1,200}$`.
- Unknown fields are refused (`422 VALIDATION_ERROR`), never silently dropped.
- `currency` must be `"USD"` (`422 CURRENCY`).
- `lines` accepts 1–500 entries with positive integer `amount_cents`, active
  `expense` `account_id`, optional blank-to-null `description`, and optional
  active, posting-enabled `segment_id`.
- Service periods may be passed as nested `service_period: { starts_on, ends_on }`
  or flat `service_period_start` / `service_period_end`. They are normalized to
  the flat spelling before hashing so both spellings replay each other;
  disagreeing values are refused.
- `document_url` must use `https://` without credentials; it is excluded from
  the financial hash so rotating signed URLs does not break replays, while
  preserving the originally recorded URL.
- Duplicate non-void bills for the same vendor and normalized invoice number are
  refused with `409 DUPLICATE_INVOICE` (serialized under a vendor row lock).
- A durable `payvy_receipts` row unique on `(company_id, kind, external_id)`
  stores the SHA-256 of canonical JSON (sorted keys; omitted vs explicit `null`
  differ).
  - First post: `201 Created`
  - Same key + same financial body: `200 OK` (including after period close or void)
  - Same key + different body: `409 BODY_MISMATCH`
  - Existing `external_source = 'payvy'` bill without a receipt: `409 CONFLICT`
  - Any posting failure rolls back both the bill and the receipt.

Response (`201` or `200`):

```json
{
  "data": {
    "id": "<bill_uuid>",
    "external_id": "payvy:bill:...",
    "status": "posted",
    "journal_entry_id": "<journal_entry_uuid>"
  }
}
```

### Set or refresh evidence document link

`PUT /api/v1/books/bills/by_external/payvy/{external_id}/document_link`

Body: `{ "document_link": "https://app.payvy.example/bills/<id>" }`.
Updates `metadata.payvy.document_url` without reposting. Unknown key returns
`404 NOT_FOUND`, voided bill returns `409 CONFLICT`, non-HTTPS URL returns
`422 VALIDATION_ERROR`.

### Void a bill

- `POST /api/v1/books/bills/by_external/payvy/{external_id}/void`
- `POST /api/v1/books/payvy/bills/{id}/void` (resolves only receipts in the
  authenticated company)

Refuses bills with active payment or debit-note applications (`409 CONFLICT`).
Reverses the posted journal entry in its open period, or void-reverses into
today's open period (auto-creating today's calendar-month period if missing,
refusing with `409 PERIOD_CLOSED` if today's period exists closed). Repeated
voids are idempotent (`200 OK`).

## Cached Catalog Reads

All catalog reads require `read` scope, are company-scoped, and cursor-page
strictly by `id ASC` (`?limit=1..100`, default `25`, `?after=<last_uuid>`,
returning `page: { limit, has_more, next_cursor }`):

- `GET /api/v1/books/accounts` — `id, number, name, account_type, sub_type, normal_balance, active, required_segment_type_ids`
- `GET /api/v1/books/periods` — `id, name, start_date, end_date, status` plus top-level `ledger_start_date`
- `GET /api/v1/books/contacts` — optional `contact_type`, `email`, `q`; returns `id, external_id, external_source, archived, name, email, phone, contact_type, billing_address, is_1099_eligible, default_expense_account_id, created_at, updated_at` (never emits `tax_id`)
- `GET /api/v1/books/segments` — `id, name, code, active, accepts_postings, segment_type { id, name, code }` plus top-level `segmentation_enabled`

## Error Envelope & Stable Codes

Envelope:

```json
{
  "error": {
    "code": "PERIOD_CLOSED",
    "message": "Period is closed",
    "details": {}
  }
}
```

| Code | HTTP Status | Meaning |
| --- | --- | --- |
| `BODY_MISMATCH` | 409 | External ID already recorded with a different canonical financial body |
| `CONFLICT` | 409 | State conflict (active applications on void, voided bill on document link, unreceipted external record) |
| `DUPLICATE_INVOICE` | 409 | Another non-void bill already exists for this vendor and normalized invoice number |
| `PERIOD_CLOSED` | 409 | Date precedes `ledger_start_date`, books not opened, or covering period is closed |
| `BUSY` | 409 | Database deadlock, lock timeout, or serialization failure; retry with the same key and body |
| `MISSING_FIELD` | 422 | Required field missing, closed/unknown segment, or missing required account segment coding |
| `UNKNOWN_ACCOUNT` | 422 | Account missing, inactive, wrong type, or in another company |
| `VENDOR_UNLINKED` | 422 | Contact missing, archived, wrong type, or in another company |
| `CURRENCY` | 422 | Unsupported currency (USD only) |
| `VALIDATION_ERROR` | 422 | Malformed payload, unknown field, invalid date/URL/external ID, or invalid amount/line count |
| `NOT_FOUND` | 404 | Unknown Payvy receipt or bill |
| `UNAUTHORIZED` | 401 | Missing, invalid, revoked, or expired API key |
| `FORBIDDEN` | 403 | Key paused or key creator lacks editor role for writes |
| `SCOPE_MISSING` | 403 | API key lacks required `read`/`post` scope or is read-only |
| `ENTITY_NOT_GRANTED` | 403 | `X-Books-Entity-Id` / `entity_id` does not match the key's bound company |
| `AGENTS_PAUSED` | 423 | Agent access is paused for this company |

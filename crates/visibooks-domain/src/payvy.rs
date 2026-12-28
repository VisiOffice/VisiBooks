//! Pure rules for the Payvy ledger recording API: external-ID validation,
//! service-period normalization, canonical JSON hashing for idempotency
//! receipts, document-URL validation, bill payload validation, pagination
//! bounds, and stable Payvy error codes.
//!
//! No I/O, no clock, no database.

use std::fmt;
use std::str::FromStr;

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use url::Url;
use uuid::Uuid;

use crate::Cents;
use crate::account::ParseEnumError;
use crate::bill::{MAX_DESCRIPTION_CHARS, MAX_VENDOR_INVOICE_NUMBER_CHARS};
use crate::vendor_payment::{MAX_REFERENCE_CHARS, VendorPaymentMethod};

pub const EXTERNAL_SOURCE_PAYVY: &str = "payvy";
pub const PAYVY_END_REASON_PAYMENT_VOIDED: &str = "payvy_payment_voided";
pub const MAX_EXTERNAL_ID_LEN: usize = 200;
pub const MAX_IDEMPOTENCY_KEY_LEN: usize = 255;
pub const DEFAULT_COMMAND_IDEMPOTENCY_RETENTION_DAYS: i64 = 30;
pub const MIN_COMMAND_IDEMPOTENCY_RETENTION_DAYS: i64 = 1;
pub const MAX_COMMAND_IDEMPOTENCY_RETENTION_DAYS: i64 = 3650;
pub const MAX_DOCUMENT_URL_BYTES: usize = 2048;
pub const MAX_NOTES_BYTES: usize = 4000;
pub const MAX_DESCRIPTION_BYTES: usize = 4000;
pub const MAX_BILL_LINES: usize = 500;
pub const MAX_PAYMENT_APPLICATIONS: usize = 500;
pub const DEFAULT_CATALOG_PAGE_LIMIT: i64 = 25;
pub const MAX_CATALOG_PAGE_LIMIT: i64 = 100;

/// Resource kind tracked by the durable `payvy_receipts` idempotency table.
///
/// `#95` uses [`PayvyReceiptKind::Bill`]; `#96` reuses the exact same table and
/// helper with [`PayvyReceiptKind::VendorPayment`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PayvyReceiptKind {
    Bill,
    VendorPayment,
    HttpIdempotency,
    CommandIdempotency,
}

impl PayvyReceiptKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            PayvyReceiptKind::Bill => "bill",
            PayvyReceiptKind::VendorPayment => "vendor_payment",
            PayvyReceiptKind::HttpIdempotency => "http_idempotency",
            PayvyReceiptKind::CommandIdempotency => "command_idempotency",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "bill" => PayvyReceiptKind::Bill,
            "vendor_payment" => PayvyReceiptKind::VendorPayment,
            "http_idempotency" => PayvyReceiptKind::HttpIdempotency,
            "command_idempotency" => PayvyReceiptKind::CommandIdempotency,
            _ => return None,
        })
    }

    /// Maps Rails `books_payvy_receipts.kind` (`"bill"`, `"payment"`) into
    /// VisiBooks's [`PayvyReceiptKind`].
    pub fn from_rails_kind(s: &str) -> Option<Self> {
        Some(match s {
            "bill" => PayvyReceiptKind::Bill,
            "payment" | "vendor_payment" => PayvyReceiptKind::VendorPayment,
            _ => return None,
        })
    }

    /// Top-level fields excluded from the canonical financial body hash.
    ///
    /// - For [`PayvyReceiptKind::Bill`]: `document_url` is rotating evidence,
    ///   never part of the financial body.
    /// - For [`PayvyReceiptKind::VendorPayment`]: `bank_reference` is transport
    ///   metadata learned after posting and excluded from the financial hash.
    /// - For [`PayvyReceiptKind::HttpIdempotency`]: raw body bytes are hashed verbatim.
    /// - For [`PayvyReceiptKind::CommandIdempotency`]: canonical JSON of the full command input is hashed.
    pub const fn excluded_hash_fields(self) -> &'static [&'static str] {
        match self {
            PayvyReceiptKind::Bill => &["document_url"],
            PayvyReceiptKind::VendorPayment => &["bank_reference"],
            PayvyReceiptKind::HttpIdempotency | PayvyReceiptKind::CommandIdempotency => &[],
        }
    }
}

impl fmt::Display for PayvyReceiptKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for PayvyReceiptKind {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "payvy_receipt_kind",
            value: s.to_owned(),
        })
    }
}

/// Stable Payvy ledger API error codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PayvyErrorCode {
    #[serde(rename = "BODY_MISMATCH")]
    BodyMismatch,
    #[serde(rename = "CONFLICT")]
    Conflict,
    #[serde(rename = "DUPLICATE_INVOICE")]
    DuplicateInvoice,
    #[serde(rename = "PERIOD_CLOSED")]
    PeriodClosed,
    #[serde(rename = "BUSY")]
    Busy,
    #[serde(rename = "MISSING_FIELD")]
    MissingField,
    #[serde(rename = "UNKNOWN_ACCOUNT")]
    UnknownAccount,
    #[serde(rename = "VENDOR_UNLINKED")]
    VendorUnlinked,
    #[serde(rename = "CURRENCY")]
    Currency,
    #[serde(rename = "VALIDATION_ERROR")]
    ValidationError,
    #[serde(rename = "NOT_FOUND")]
    NotFound,
    #[serde(rename = "UNAUTHORIZED")]
    Unauthorized,
    #[serde(rename = "FORBIDDEN")]
    Forbidden,
    #[serde(rename = "SCOPE_MISSING")]
    ScopeMissing,
    #[serde(rename = "ENTITY_NOT_GRANTED")]
    EntityNotGranted,
    #[serde(rename = "AGENTS_PAUSED")]
    AgentsPaused,
}

impl PayvyErrorCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            PayvyErrorCode::BodyMismatch => "BODY_MISMATCH",
            PayvyErrorCode::Conflict => "CONFLICT",
            PayvyErrorCode::DuplicateInvoice => "DUPLICATE_INVOICE",
            PayvyErrorCode::PeriodClosed => "PERIOD_CLOSED",
            PayvyErrorCode::Busy => "BUSY",
            PayvyErrorCode::MissingField => "MISSING_FIELD",
            PayvyErrorCode::UnknownAccount => "UNKNOWN_ACCOUNT",
            PayvyErrorCode::VendorUnlinked => "VENDOR_UNLINKED",
            PayvyErrorCode::Currency => "CURRENCY",
            PayvyErrorCode::ValidationError => "VALIDATION_ERROR",
            PayvyErrorCode::NotFound => "NOT_FOUND",
            PayvyErrorCode::Unauthorized => "UNAUTHORIZED",
            PayvyErrorCode::Forbidden => "FORBIDDEN",
            PayvyErrorCode::ScopeMissing => "SCOPE_MISSING",
            PayvyErrorCode::EntityNotGranted => "ENTITY_NOT_GRANTED",
            PayvyErrorCode::AgentsPaused => "AGENTS_PAUSED",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "BODY_MISMATCH" => PayvyErrorCode::BodyMismatch,
            "CONFLICT" => PayvyErrorCode::Conflict,
            "DUPLICATE_INVOICE" => PayvyErrorCode::DuplicateInvoice,
            "PERIOD_CLOSED" => PayvyErrorCode::PeriodClosed,
            "BUSY" => PayvyErrorCode::Busy,
            "MISSING_FIELD" => PayvyErrorCode::MissingField,
            "UNKNOWN_ACCOUNT" => PayvyErrorCode::UnknownAccount,
            "VENDOR_UNLINKED" => PayvyErrorCode::VendorUnlinked,
            "CURRENCY" => PayvyErrorCode::Currency,
            "VALIDATION_ERROR" => PayvyErrorCode::ValidationError,
            "NOT_FOUND" => PayvyErrorCode::NotFound,
            "UNAUTHORIZED" => PayvyErrorCode::Unauthorized,
            "FORBIDDEN" => PayvyErrorCode::Forbidden,
            "SCOPE_MISSING" => PayvyErrorCode::ScopeMissing,
            "ENTITY_NOT_GRANTED" => PayvyErrorCode::EntityNotGranted,
            "AGENTS_PAUSED" => PayvyErrorCode::AgentsPaused,
            _ => return None,
        })
    }

    /// Whether this error code maps to HTTP 409 Conflict.
    pub const fn is_conflict(self) -> bool {
        matches!(
            self,
            PayvyErrorCode::BodyMismatch
                | PayvyErrorCode::Conflict
                | PayvyErrorCode::DuplicateInvoice
                | PayvyErrorCode::PeriodClosed
                | PayvyErrorCode::Busy
        )
    }

    /// Canonical HTTP status code for the Payvy ledger API envelope.
    pub const fn http_status_code(self) -> u16 {
        match self {
            PayvyErrorCode::BodyMismatch
            | PayvyErrorCode::Conflict
            | PayvyErrorCode::DuplicateInvoice
            | PayvyErrorCode::PeriodClosed
            | PayvyErrorCode::Busy => 409,
            PayvyErrorCode::MissingField
            | PayvyErrorCode::UnknownAccount
            | PayvyErrorCode::VendorUnlinked
            | PayvyErrorCode::Currency
            | PayvyErrorCode::ValidationError => 422,
            PayvyErrorCode::NotFound => 404,
            PayvyErrorCode::Unauthorized => 401,
            PayvyErrorCode::Forbidden | PayvyErrorCode::ScopeMissing | PayvyErrorCode::EntityNotGranted => 403,
            PayvyErrorCode::AgentsPaused => 423,
        }
    }
}

impl fmt::Display for PayvyErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Typed Payvy domain refusal carrying its stable code and human-readable message.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct PayvyRefusal {
    pub code: PayvyErrorCode,
    pub message: String,
}

impl PayvyRefusal {
    pub fn new(code: PayvyErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// Validates an HTTP `Idempotency-Key` header value (trimmed 1..=255 bytes,
/// no ASCII control characters).
pub fn validate_idempotency_key(raw: &str) -> Result<&str, PayvyRefusal> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_IDEMPOTENCY_KEY_LEN || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(PayvyRefusal::new(
            PayvyErrorCode::ValidationError,
            "Idempotency-Key must be 1 to 255 printable characters",
        ));
    }
    Ok(trimmed)
}

/// Validates a Payvy external ID against `^[A-Za-z0-9:_-]{1,200}$`.
pub fn validate_external_id(key: &str) -> Result<&str, PayvyRefusal> {
    if key.is_empty()
        || key.len() > MAX_EXTERNAL_ID_LEN
        || !key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'-'))
    {
        return Err(PayvyRefusal::new(
            PayvyErrorCode::ValidationError,
            "Invalid external ID",
        ));
    }
    Ok(key)
}

/// Validates a Payvy evidence URL: must be `<= 2048` bytes, valid `https://`,
/// with a host and no embedded credentials (`userinfo`).
pub fn validate_document_url(raw: &str) -> Result<String, PayvyRefusal> {
    if raw.len() > MAX_DOCUMENT_URL_BYTES {
        return Err(PayvyRefusal::new(PayvyErrorCode::ValidationError, "Invalid text field"));
    }
    let parsed =
        Url::parse(raw).map_err(|_| PayvyRefusal::new(PayvyErrorCode::ValidationError, "Invalid document link"))?;
    if parsed.scheme() != "https"
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err(PayvyRefusal::new(
            PayvyErrorCode::ValidationError,
            "Document link must use HTTPS without credentials",
        ));
    }
    Ok(raw.to_owned())
}

/// Validates and normalizes a 64-character hex SHA-256 hash string (for import).
pub fn normalize_body_hash(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(trimmed.to_ascii_lowercase())
    } else {
        None
    }
}

/// Normalizes the optional nested `service_period: { starts_on, ends_on }`
/// object into the flat `service_period_start` / `service_period_end` fields
/// **before hashing**, so both spellings hash identically and replay each other.
///
/// Refuses unknown keys inside `service_period`, non-object values (other than
/// `null`), and disagreeing nested vs flat values.
pub fn normalize_service_period(body: &mut Map<String, Value>) -> Result<(), PayvyRefusal> {
    let Some(nested) = body.remove("service_period") else {
        return Ok(());
    };
    if nested.is_null() {
        return Ok(());
    }
    let Some(nested_obj) = nested.as_object() else {
        return Err(PayvyRefusal::new(
            PayvyErrorCode::ValidationError,
            "Service period must name starts_on and ends_on",
        ));
    };
    for key in nested_obj.keys() {
        if key != "starts_on" && key != "ends_on" {
            return Err(PayvyRefusal::new(
                PayvyErrorCode::ValidationError,
                "Service period must name starts_on and ends_on",
            ));
        }
    }
    for (flat_key, nested_key) in [("service_period_start", "starts_on"), ("service_period_end", "ends_on")] {
        let nested_val = nested_obj.get(nested_key);
        let flat_val = body.get(flat_key);
        let nested_present = nested_val.is_some_and(|v| !v.is_null());
        let flat_present = flat_val.is_some_and(|v| !v.is_null());
        if flat_present && nested_present && flat_val != nested_val {
            return Err(PayvyRefusal::new(
                PayvyErrorCode::ValidationError,
                "Service period fields disagree",
            ));
        }
        if !flat_present
            && let Some(val) = nested_val
            && !val.is_null()
        {
            body.insert(flat_key.to_owned(), val.clone());
        }
    }
    Ok(())
}

/// Serializes any JSON value into canonical JSON with lexicographically sorted
/// object keys at every depth. Omitted keys and explicit `null` keys remain
/// distinct.
pub fn canonical_json_string(value: &Value) -> String {
    let mut out = String::new();
    write_canonical(value, &mut out);
    out
}

fn write_canonical(value: &Value, out: &mut String) {
    match value {
        Value::Object(map) => {
            out.push('{');
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by_key(|(a, _)| *a);
            for (idx, (k, v)) in entries.into_iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(k).expect("JSON string key"));
                out.push(':');
                write_canonical(v, out);
            }
            out.push('}');
        }
        Value::Array(arr) => {
            out.push('[');
            for (idx, item) in arr.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        primitive => {
            out.push_str(&serde_json::to_string(primitive).expect("JSON primitive"));
        }
    }
}

/// Computes the lowercase 64-char hex SHA-256 of the canonical financial body
/// for `kind`, excluding `kind.excluded_hash_fields()`.
pub fn compute_body_hash(kind: PayvyReceiptKind, body: &Map<String, Value>) -> String {
    let excluded = kind.excluded_hash_fields();
    let mut filtered = Map::with_capacity(body.len());
    for (k, v) in body {
        if !excluded.contains(&k.as_str()) {
            filtered.insert(k.clone(), v.clone());
        }
    }
    let canonical = canonical_json_string(&Value::Object(filtered));
    hex::encode(Sha256::digest(canonical.as_bytes()))
}

/// Computes the lowercase 64-char hex SHA-256 of the canonical JSON of a
/// command dispatcher input value.
pub fn compute_command_input_hash(input: &Value) -> String {
    let canonical = canonical_json_string(input);
    hex::encode(Sha256::digest(canonical.as_bytes()))
}

/// Builds the unambiguous per-company receipt key for
/// [`PayvyReceiptKind::CommandIdempotency`], scoping by `(actor, command, key)`.
///
/// `actor_tag` (`person:<uuid>`, `agent:<uuid>`, `system`) and `command_name`
/// (`<area>.<verb>`) never contain `|`, so `<actor_tag>|<command_name>|<key>`
/// is injective for every valid printable key.
pub fn command_idempotency_receipt_key(actor_tag: &str, command_name: &str, key: &str) -> String {
    debug_assert!(!actor_tag.is_empty() && !actor_tag.contains('|'));
    debug_assert!(!command_name.is_empty() && !command_name.contains('|'));
    format!("{actor_tag}|{command_name}|{key}")
}

/// Validates a command-idempotency retention window in days (`1..=3650`).
pub fn validate_command_idempotency_retention_days(days: i64) -> Result<i64, String> {
    if (MIN_COMMAND_IDEMPOTENCY_RETENTION_DAYS..=MAX_COMMAND_IDEMPOTENCY_RETENTION_DAYS).contains(&days) {
        Ok(days)
    } else {
        Err(format!(
            "older_than_days must be between {MIN_COMMAND_IDEMPOTENCY_RETENTION_DAYS} and {MAX_COMMAND_IDEMPOTENCY_RETENTION_DAYS}"
        ))
    }
}

/// Validates the optional catalog page `limit` (default 25, 1..=100).
pub fn validate_catalog_limit(limit: Option<i64>) -> Result<i64, PayvyRefusal> {
    match limit {
        None => Ok(DEFAULT_CATALOG_PAGE_LIMIT),
        Some(n) if (1..=MAX_CATALOG_PAGE_LIMIT).contains(&n) => Ok(n),
        Some(_) => Err(PayvyRefusal::new(
            PayvyErrorCode::ValidationError,
            format!("limit must be between 1 and {MAX_CATALOG_PAGE_LIMIT}"),
        )),
    }
}

/// Validated, normalized bill payload ready for ledger lookups and posting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedPayvyBill {
    pub contact_id: Uuid,
    pub vendor_invoice_number: String,
    pub issue_date: NaiveDate,
    pub due_date: NaiveDate,
    pub currency: String,
    pub notes: Option<String>,
    pub document_url: Option<String>,
    pub service_period: Option<(NaiveDate, NaiveDate)>,
    pub lines: Vec<ParsedPayvyBillLine>,
    pub total_cents: Cents,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedPayvyBillLine {
    pub account_id: Uuid,
    pub amount_cents: Cents,
    pub description: Option<String>,
    pub segment_id: Option<Uuid>,
}

const BILL_ALLOWED_FIELDS: &[&str] = &[
    "contact_id",
    "vendor_invoice_number",
    "issue_date",
    "due_date",
    "currency",
    "notes",
    "document_url",
    "service_period_start",
    "service_period_end",
    "lines",
];

const BILL_REQUIRED_FIELDS: &[&str] = &[
    "contact_id",
    "vendor_invoice_number",
    "issue_date",
    "due_date",
    "currency",
    "lines",
];

const LINE_ALLOWED_FIELDS: &[&str] = &["account_id", "amount_cents", "description", "segment_id"];
const LINE_REQUIRED_FIELDS: &[&str] = &["account_id", "amount_cents"];

fn check_fields(obj: &Map<String, Value>, allowed: &[&str], required: &[&str]) -> Result<(), PayvyRefusal> {
    for key in obj.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(PayvyRefusal::new(PayvyErrorCode::ValidationError, "Unknown fields"));
        }
    }
    for req in required {
        match obj.get(*req) {
            None | Some(Value::Null) => {
                return Err(PayvyRefusal::new(
                    PayvyErrorCode::MissingField,
                    "Required fields are missing",
                ));
            }
            Some(Value::String(s)) if s.is_empty() => {
                return Err(PayvyRefusal::new(
                    PayvyErrorCode::MissingField,
                    "Required fields are missing",
                ));
            }
            Some(_) => {}
        }
    }
    Ok(())
}

fn parse_uuid_field(val: &Value, label: &str) -> Result<Uuid, PayvyRefusal> {
    let Some(s) = val.as_str() else {
        return Err(PayvyRefusal::new(
            PayvyErrorCode::ValidationError,
            format!("{label} must be a UUID"),
        ));
    };
    Uuid::parse_str(s)
        .map_err(|_| PayvyRefusal::new(PayvyErrorCode::ValidationError, format!("{label} must be a valid UUID")))
}

fn parse_positive_cents(val: &Value, label: &str) -> Result<Cents, PayvyRefusal> {
    // Require a true JSON integer in 1..=i64::MAX (reject floats, strings, negatives, zero).
    let Some(n) = val.as_i64() else {
        return Err(PayvyRefusal::new(
            PayvyErrorCode::ValidationError,
            format!("{label} must be a positive integer"),
        ));
    };
    if n <= 0 {
        return Err(PayvyRefusal::new(
            PayvyErrorCode::ValidationError,
            format!("{label} must be a positive integer"),
        ));
    }
    Ok(Cents(n))
}

fn parse_iso_date(val: &Value) -> Result<NaiveDate, PayvyRefusal> {
    let Some(s) = val.as_str() else {
        return Err(PayvyRefusal::new(
            PayvyErrorCode::ValidationError,
            "Expected an ISO date",
        ));
    };
    let bytes = s.as_bytes();
    if bytes.len() != 10
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !bytes[0..4].iter().all(u8::is_ascii_digit)
        || !bytes[5..7].iter().all(u8::is_ascii_digit)
        || !bytes[8..10].iter().all(u8::is_ascii_digit)
    {
        return Err(PayvyRefusal::new(
            PayvyErrorCode::ValidationError,
            "Expected an ISO date",
        ));
    }
    NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .map_err(|_| PayvyRefusal::new(PayvyErrorCode::ValidationError, "Invalid date"))
}

fn parse_text(val: &Value, max_bytes: usize) -> Result<&str, PayvyRefusal> {
    let Some(s) = val.as_str() else {
        return Err(PayvyRefusal::new(PayvyErrorCode::ValidationError, "Invalid text field"));
    };
    if s.len() > max_bytes {
        return Err(PayvyRefusal::new(PayvyErrorCode::ValidationError, "Invalid text field"));
    }
    Ok(s)
}

/// Validates a bill object **after** [`normalize_service_period`] has run.
///
/// Enforces exact allowed/required fields, USD-only currency, ISO dates,
/// 1..=500 positive lines, optional blank-to-null descriptions, paired service
/// period dates (`end >= start`), optional HTTPS `document_url`, and
/// non-overflowing totals.
pub fn validate_bill_body(body: &Map<String, Value>) -> Result<ParsedPayvyBill, PayvyRefusal> {
    check_fields(body, BILL_ALLOWED_FIELDS, BILL_REQUIRED_FIELDS)?;

    let contact_id = parse_uuid_field(&body["contact_id"], "contact_id")?;

    let raw_invoice_number = parse_text(&body["vendor_invoice_number"], MAX_VENDOR_INVOICE_NUMBER_CHARS)?;
    if raw_invoice_number.trim().is_empty() || raw_invoice_number.chars().count() > MAX_VENDOR_INVOICE_NUMBER_CHARS {
        return Err(PayvyRefusal::new(
            PayvyErrorCode::ValidationError,
            "Invoice number must identify an invoice",
        ));
    }

    let currency = match body["currency"].as_str() {
        Some("USD") => "USD".to_owned(),
        _ => {
            return Err(PayvyRefusal::new(
                PayvyErrorCode::Currency,
                "This integration currently supports USD only",
            ));
        }
    };

    let issue_date = parse_iso_date(&body["issue_date"])?;
    let due_date = parse_iso_date(&body["due_date"])?;

    let raw_lines = body["lines"].as_array().ok_or_else(|| {
        PayvyRefusal::new(
            PayvyErrorCode::ValidationError,
            format!("Provide 1 to {MAX_BILL_LINES} lines"),
        )
    })?;
    if raw_lines.is_empty() || raw_lines.len() > MAX_BILL_LINES {
        return Err(PayvyRefusal::new(
            PayvyErrorCode::ValidationError,
            format!("Provide 1 to {MAX_BILL_LINES} lines"),
        ));
    }

    let mut lines = Vec::with_capacity(raw_lines.len());
    let mut total = Cents::ZERO;

    for raw_line in raw_lines {
        let Some(line_obj) = raw_line.as_object() else {
            return Err(PayvyRefusal::new(PayvyErrorCode::ValidationError, "Expected an object"));
        };
        check_fields(line_obj, LINE_ALLOWED_FIELDS, LINE_REQUIRED_FIELDS)?;

        let account_id = parse_uuid_field(&line_obj["account_id"], "account_id")?;
        let amount_cents = parse_positive_cents(&line_obj["amount_cents"], "amount_cents")?;
        total = total
            .checked_add(amount_cents)
            .ok_or_else(|| PayvyRefusal::new(PayvyErrorCode::ValidationError, "total must be a positive integer"))?;

        let description = match line_obj.get("description") {
            None | Some(Value::Null) => None,
            Some(v) => {
                let s = parse_text(v, MAX_DESCRIPTION_BYTES)?;
                if s.chars().count() > MAX_DESCRIPTION_CHARS {
                    return Err(PayvyRefusal::new(PayvyErrorCode::ValidationError, "Invalid text field"));
                }
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_owned())
                }
            }
        };

        let segment_id = match line_obj.get("segment_id") {
            None | Some(Value::Null) => None,
            Some(v) => Some(parse_uuid_field(v, "segment_id")?),
        };

        lines.push(ParsedPayvyBillLine {
            account_id,
            amount_cents,
            description,
            segment_id,
        });
    }

    let notes = match body.get("notes") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let s = parse_text(v, MAX_NOTES_BYTES)?;
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        }
    };

    let document_url = match body.get("document_url") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let s = parse_text(v, MAX_DOCUMENT_URL_BYTES)?;
            Some(validate_document_url(s)?)
        }
    };

    let sp_start = body.get("service_period_start").filter(|v| !v.is_null());
    let sp_end = body.get("service_period_end").filter(|v| !v.is_null());
    let service_period = match (sp_start, sp_end) {
        (None, None) => None,
        (Some(s), Some(e)) => {
            let start = parse_iso_date(s)?;
            let end = parse_iso_date(e)?;
            if end < start {
                return Err(PayvyRefusal::new(
                    PayvyErrorCode::ValidationError,
                    "Service period ends before it starts",
                ));
            }
            Some((start, end))
        }
        _ => {
            return Err(PayvyRefusal::new(
                PayvyErrorCode::ValidationError,
                "Expected an ISO date",
            ));
        }
    };

    Ok(ParsedPayvyBill {
        contact_id,
        vendor_invoice_number: raw_invoice_number.to_owned(),
        issue_date,
        due_date,
        currency,
        notes,
        document_url,
        service_period,
        lines,
        total_cents: total,
    })
}

/// Validated, normalized vendor-payment payload ready for ledger lookups,
/// application, and clearing GL posting.
///
/// `applications` is guaranteed non-empty (`1..=500`), sorted ascending by
/// `bill_id` (matching canonical lock ordering), deduplicated, and summing
/// exactly to `amount_cents`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedPayvyVendorPayment {
    pub contact_id: Uuid,
    pub bank_account_id: Uuid,
    pub method: VendorPaymentMethod,
    pub paid_on: NaiveDate,
    pub currency: String,
    pub amount_cents: Cents,
    pub bank_reference: Option<String>,
    pub applications: Vec<ParsedPayvyPaymentApplication>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedPayvyPaymentApplication {
    pub bill_id: Uuid,
    pub amount_cents: Cents,
}

const PAYMENT_ALLOWED_FIELDS: &[&str] = &[
    "contact_id",
    "bank_account_id",
    "method",
    "paid_on",
    "currency",
    "amount_cents",
    "bank_reference",
    "applications",
];

const PAYMENT_REQUIRED_FIELDS: &[&str] = &[
    "contact_id",
    "bank_account_id",
    "method",
    "paid_on",
    "currency",
    "amount_cents",
    "applications",
];

const APPLICATION_ALLOWED_FIELDS: &[&str] = &["bill_id", "amount_cents"];
const APPLICATION_REQUIRED_FIELDS: &[&str] = &["bill_id", "amount_cents"];

/// Parses the Payvy ledger payment method (`ach`, `check`, `wire`, `card`,
/// `other`). Payvy maps domestic wire to `wire` and real-time payment to
/// `other`; `cash` and unknown values are refused.
pub fn parse_payvy_payment_method(raw: &str) -> Result<VendorPaymentMethod, PayvyRefusal> {
    match raw {
        "ach" => Ok(VendorPaymentMethod::Ach),
        "check" => Ok(VendorPaymentMethod::Check),
        "wire" => Ok(VendorPaymentMethod::Wire),
        "card" => Ok(VendorPaymentMethod::Card),
        "other" => Ok(VendorPaymentMethod::Other),
        _ => Err(PayvyRefusal::new(
            PayvyErrorCode::ValidationError,
            "Unsupported payment method",
        )),
    }
}

/// Validates a non-null Payvy `bank_reference` string: must be a non-blank
/// string within [`MAX_REFERENCE_CHARS`] characters.
pub fn validate_bank_reference_value(val: &Value) -> Result<String, PayvyRefusal> {
    let Some(s) = val.as_str() else {
        return Err(PayvyRefusal::new(PayvyErrorCode::ValidationError, "Invalid text field"));
    };
    validate_bank_reference(s)
}

/// Validates a Payvy `bank_reference` string: must be non-blank and within
/// [`MAX_REFERENCE_CHARS`] characters (matching the `vendor_payments` schema).
pub fn validate_bank_reference(raw: &str) -> Result<String, PayvyRefusal> {
    if raw.chars().count() > MAX_REFERENCE_CHARS {
        return Err(PayvyRefusal::new(PayvyErrorCode::ValidationError, "Invalid text field"));
    }
    if raw.trim().is_empty() {
        return Err(PayvyRefusal::new(
            PayvyErrorCode::ValidationError,
            "Bank reference cannot be blank",
        ));
    }
    Ok(raw.to_owned())
}

/// Validates a Payvy vendor-payment body.
///
/// Enforces exact allowed/required fields, USD-only currency, Payvy payment
/// methods (`ach`, `check`, `wire`, `card`, `other`), ISO `paid_on`, positive
/// integer `amount_cents`, optional non-blank `bank_reference`, and 1..=500
/// unique bill applications summing exactly to `amount_cents` (returned sorted
/// ascending by `bill_id`).
pub fn validate_vendor_payment_body(body: &Map<String, Value>) -> Result<ParsedPayvyVendorPayment, PayvyRefusal> {
    check_fields(body, PAYMENT_ALLOWED_FIELDS, PAYMENT_REQUIRED_FIELDS)?;

    let contact_id = parse_uuid_field(&body["contact_id"], "contact_id")?;
    let bank_account_id = parse_uuid_field(&body["bank_account_id"], "bank_account_id")?;

    let currency = match body["currency"].as_str() {
        Some("USD") => "USD".to_owned(),
        _ => {
            return Err(PayvyRefusal::new(
                PayvyErrorCode::Currency,
                "This integration currently supports USD only",
            ));
        }
    };

    let method = match body["method"].as_str() {
        Some(raw) => parse_payvy_payment_method(raw)?,
        None => {
            return Err(PayvyRefusal::new(
                PayvyErrorCode::ValidationError,
                "Unsupported payment method",
            ));
        }
    };

    let paid_on = parse_iso_date(&body["paid_on"])?;
    let amount_cents = parse_positive_cents(&body["amount_cents"], "amount_cents")?;

    let bank_reference = match body.get("bank_reference") {
        None | Some(Value::Null) => None,
        Some(v) => Some(validate_bank_reference_value(v)?),
    };

    let raw_apps = body["applications"].as_array().ok_or_else(|| {
        PayvyRefusal::new(
            PayvyErrorCode::ValidationError,
            format!("Provide 1 to {MAX_PAYMENT_APPLICATIONS} applications"),
        )
    })?;
    if raw_apps.is_empty() || raw_apps.len() > MAX_PAYMENT_APPLICATIONS {
        return Err(PayvyRefusal::new(
            PayvyErrorCode::ValidationError,
            format!("Provide 1 to {MAX_PAYMENT_APPLICATIONS} applications"),
        ));
    }

    let mut applications = Vec::with_capacity(raw_apps.len());
    let mut app_sum = Cents::ZERO;
    for raw_app in raw_apps {
        let Some(app_obj) = raw_app.as_object() else {
            return Err(PayvyRefusal::new(PayvyErrorCode::ValidationError, "Expected an object"));
        };
        check_fields(app_obj, APPLICATION_ALLOWED_FIELDS, APPLICATION_REQUIRED_FIELDS)?;
        let bill_id = parse_uuid_field(&app_obj["bill_id"], "bill_id")?;
        let app_amount = parse_positive_cents(&app_obj["amount_cents"], "amount_cents")?;
        app_sum = app_sum.checked_add(app_amount).ok_or_else(|| {
            PayvyRefusal::new(
                PayvyErrorCode::ValidationError,
                "Applications must be unique and total the payment",
            )
        })?;
        applications.push(ParsedPayvyPaymentApplication {
            bill_id,
            amount_cents: app_amount,
        });
    }

    applications.sort_by_key(|a| a.bill_id);
    let has_duplicate = applications.windows(2).any(|w| w[0].bill_id == w[1].bill_id);
    if has_duplicate || app_sum != amount_cents {
        return Err(PayvyRefusal::new(
            PayvyErrorCode::ValidationError,
            "Applications must be unique and total the payment",
        ));
    }

    Ok(ParsedPayvyVendorPayment {
        contact_id,
        bank_account_id,
        method,
        paid_on,
        currency,
        amount_cents,
        bank_reference,
        applications,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use serde_json::json;

    #[test]
    fn external_id_validation() {
        assert!(validate_external_id("payvy:bill:0190_abc-1").is_ok());
        assert!(validate_external_id(&"a".repeat(200)).is_ok());
        assert!(validate_external_id("").is_err());
        assert!(validate_external_id(&"a".repeat(201)).is_err());
        assert!(validate_external_id("bad/path").is_err());
        assert!(validate_external_id("has space").is_err());
        assert!(validate_external_id("dot.not.allowed").is_err());
    }

    #[test]
    fn document_url_validation() {
        assert!(validate_document_url("https://app.payvy.example/bills/123?sig=ok").is_ok());
        assert_eq!(
            validate_document_url("http://app.payvy.example/bills/123")
                .unwrap_err()
                .code,
            PayvyErrorCode::ValidationError
        );
        assert_eq!(
            validate_document_url("https://user:pass@app.payvy.example/bills/123")
                .unwrap_err()
                .code,
            PayvyErrorCode::ValidationError
        );
        assert_eq!(
            validate_document_url("https://user@app.payvy.example/bills/123")
                .unwrap_err()
                .code,
            PayvyErrorCode::ValidationError
        );
        assert_eq!(
            validate_document_url("not a url").unwrap_err().code,
            PayvyErrorCode::ValidationError
        );
        let too_long = format!("https://app.payvy.example/{}", "a".repeat(2048));
        assert_eq!(
            validate_document_url(&too_long).unwrap_err().code,
            PayvyErrorCode::ValidationError
        );
    }

    #[test]
    fn canonical_hash_sorts_keys_distinguishes_omitted_vs_null_and_excludes_per_kind() {
        let a = json!({
            "b": 2,
            "a": 1,
            "document_url": "https://example.test/one",
            "lines": [{ "z": true, "a": 10 }]
        });
        let b = json!({
            "a": 1,
            "lines": [{ "a": 10, "z": true }],
            "b": 2,
            "document_url": "https://example.test/rotated"
        });
        let c = json!({
            "a": 1,
            "b": 2,
            "lines": [{ "a": 10, "z": true }]
        });
        let hash_a = compute_body_hash(PayvyReceiptKind::Bill, a.as_object().unwrap());
        let hash_b = compute_body_hash(PayvyReceiptKind::Bill, b.as_object().unwrap());
        let hash_c = compute_body_hash(PayvyReceiptKind::Bill, c.as_object().unwrap());
        assert_eq!(hash_a, hash_b);
        assert_eq!(hash_a, hash_c);

        // Omitted vs explicit null MUST hash differently.
        let omitted = json!({ "a": 1 });
        let explicit_null = json!({ "a": 1, "description": null });
        assert_ne!(
            compute_body_hash(PayvyReceiptKind::Bill, omitted.as_object().unwrap()),
            compute_body_hash(PayvyReceiptKind::Bill, explicit_null.as_object().unwrap())
        );

        // VendorPayment excludes bank_reference, NOT document_url.
        let p1 = json!({ "amount_cents": 100, "bank_reference": "ach-1" });
        let p2 = json!({ "amount_cents": 100, "bank_reference": "ach-2" });
        let p3 = json!({ "amount_cents": 100 });
        assert_eq!(
            compute_body_hash(PayvyReceiptKind::VendorPayment, p1.as_object().unwrap()),
            compute_body_hash(PayvyReceiptKind::VendorPayment, p2.as_object().unwrap())
        );
        assert_eq!(
            compute_body_hash(PayvyReceiptKind::VendorPayment, p1.as_object().unwrap()),
            compute_body_hash(PayvyReceiptKind::VendorPayment, p3.as_object().unwrap())
        );
    }

    #[test]
    fn service_period_normalization_unifies_nested_and_flat_and_refuses_disagreement() {
        let mut nested = json!({
            "currency": "USD",
            "service_period": { "starts_on": "2026-11-01", "ends_on": "2026-11-28" }
        })
        .as_object()
        .unwrap()
        .clone();
        let mut flat = json!({
            "currency": "USD",
            "service_period_start": "2026-11-01",
            "service_period_end": "2026-11-28"
        })
        .as_object()
        .unwrap()
        .clone();

        normalize_service_period(&mut nested).unwrap();
        normalize_service_period(&mut flat).unwrap();
        assert_eq!(
            compute_body_hash(PayvyReceiptKind::Bill, &nested),
            compute_body_hash(PayvyReceiptKind::Bill, &flat)
        );

        // Disagreeing nested and flat values are refused.
        let mut conflict = json!({
            "service_period": { "starts_on": "2026-11-01", "ends_on": "2026-11-28" },
            "service_period_start": "2026-11-02"
        })
        .as_object()
        .unwrap()
        .clone();
        assert_eq!(
            normalize_service_period(&mut conflict).unwrap_err().code,
            PayvyErrorCode::ValidationError
        );

        // Unknown nested key is refused.
        let mut extra = json!({
            "service_period": { "starts_on": "2026-11-01", "ends_on": "2026-11-28", "extra": 1 }
        })
        .as_object()
        .unwrap()
        .clone();
        assert_eq!(
            normalize_service_period(&mut extra).unwrap_err().code,
            PayvyErrorCode::ValidationError
        );
    }

    #[test]
    fn bill_validation_covers_currency_unknown_fields_missing_fields_and_descriptions() {
        let vendor = Uuid::now_v7();
        let acct = Uuid::now_v7();
        let valid = json!({
            "contact_id": vendor,
            "vendor_invoice_number": "NW-1001",
            "issue_date": "2026-11-12",
            "due_date": "2026-11-26",
            "currency": "USD",
            "lines": [{ "account_id": acct, "amount_cents": 25000, "description": "   \t\n " }]
        });
        let parsed = validate_bill_body(valid.as_object().unwrap()).unwrap();
        assert_eq!(parsed.total_cents, Cents(25_000));
        assert_eq!(parsed.lines[0].description, None);

        // Non-USD refused with CURRENCY.
        let mut eur = valid.clone();
        eur["currency"] = json!("EUR");
        assert_eq!(
            validate_bill_body(eur.as_object().unwrap()).unwrap_err().code,
            PayvyErrorCode::Currency
        );

        // Unknown line field refused with VALIDATION_ERROR.
        let mut unknown = valid.clone();
        unknown["lines"][0]["class_id"] = json!(12);
        assert_eq!(
            validate_bill_body(unknown.as_object().unwrap()).unwrap_err().code,
            PayvyErrorCode::ValidationError
        );

        // Missing required line field -> MISSING_FIELD.
        let mut missing = valid.clone();
        missing["lines"] = json!([{ "account_id": acct }]);
        assert_eq!(
            validate_bill_body(missing.as_object().unwrap()).unwrap_err().code,
            PayvyErrorCode::MissingField
        );

        // Non-positive or float amount -> VALIDATION_ERROR.
        for bad_amt in [json!(0), json!(-50), json!(12.34), json!("100")] {
            let mut bad = valid.clone();
            bad["lines"][0]["amount_cents"] = bad_amt;
            assert_eq!(
                validate_bill_body(bad.as_object().unwrap()).unwrap_err().code,
                PayvyErrorCode::ValidationError
            );
        }

        // End before start -> VALIDATION_ERROR.
        let mut bad_sp = valid.clone();
        bad_sp["service_period_start"] = json!("2026-12-01");
        bad_sp["service_period_end"] = json!("2026-11-28");
        assert_eq!(
            validate_bill_body(bad_sp.as_object().unwrap()).unwrap_err().code,
            PayvyErrorCode::ValidationError
        );
    }

    #[test]
    fn vendor_payment_validation_enforces_methods_currency_reference_and_applications() {
        let vendor = Uuid::now_v7();
        let bank = Uuid::now_v7();
        let bill_a = Uuid::from_u128(10);
        let bill_b = Uuid::from_u128(20);

        let valid = json!({
            "contact_id": vendor,
            "bank_account_id": bank,
            "method": "ach",
            "paid_on": "2026-11-12",
            "currency": "USD",
            "amount_cents": 50000,
            "applications": [
                { "bill_id": bill_b, "amount_cents": 20000 },
                { "bill_id": bill_a, "amount_cents": 30000 }
            ]
        });

        let parsed = validate_vendor_payment_body(valid.as_object().unwrap()).unwrap();
        assert_eq!(parsed.method, VendorPaymentMethod::Ach);
        assert_eq!(parsed.amount_cents, Cents(50_000));
        assert_eq!(parsed.bank_reference, None);
        // Sorted ascending by bill_id.
        assert_eq!(parsed.applications[0].bill_id, bill_a);
        assert_eq!(parsed.applications[1].bill_id, bill_b);

        // All five supported methods pass; cash and unknown fail.
        for (raw, expected) in [
            ("ach", VendorPaymentMethod::Ach),
            ("check", VendorPaymentMethod::Check),
            ("wire", VendorPaymentMethod::Wire),
            ("card", VendorPaymentMethod::Card),
            ("other", VendorPaymentMethod::Other),
        ] {
            let mut m = valid.clone();
            m["method"] = json!(raw);
            assert_eq!(
                validate_vendor_payment_body(m.as_object().unwrap()).unwrap().method,
                expected
            );
        }
        for bad_method in ["cash", "domestic_wire", "real_time_payment", "unsupported"] {
            let mut m = valid.clone();
            m["method"] = json!(bad_method);
            assert_eq!(
                validate_vendor_payment_body(m.as_object().unwrap()).unwrap_err().code,
                PayvyErrorCode::ValidationError
            );
        }

        // Non-USD -> CURRENCY.
        let mut eur = valid.clone();
        eur["currency"] = json!("EUR");
        assert_eq!(
            validate_vendor_payment_body(eur.as_object().unwrap()).unwrap_err().code,
            PayvyErrorCode::Currency
        );

        // Sum mismatch -> VALIDATION_ERROR.
        let mut bad_sum = valid.clone();
        bad_sum["amount_cents"] = json!(50001);
        assert_eq!(
            validate_vendor_payment_body(bad_sum.as_object().unwrap())
                .unwrap_err()
                .code,
            PayvyErrorCode::ValidationError
        );

        // Duplicate bill_id -> VALIDATION_ERROR.
        let mut dup = valid.clone();
        dup["applications"] = json!([
            { "bill_id": bill_a, "amount_cents": 25000 },
            { "bill_id": bill_a, "amount_cents": 25000 }
        ]);
        assert_eq!(
            validate_vendor_payment_body(dup.as_object().unwrap()).unwrap_err().code,
            PayvyErrorCode::ValidationError
        );

        // Empty or >500 applications -> VALIDATION_ERROR.
        let mut empty = valid.clone();
        empty["applications"] = json!([]);
        assert_eq!(
            validate_vendor_payment_body(empty.as_object().unwrap())
                .unwrap_err()
                .code,
            PayvyErrorCode::ValidationError
        );

        let apps_500: Vec<Value> = (1..=500u128)
            .map(|i| json!({ "bill_id": Uuid::from_u128(1000 + i), "amount_cents": 100 }))
            .collect();
        let mut max_ok = valid.clone();
        max_ok["amount_cents"] = json!(50000);
        max_ok["applications"] = Value::Array(apps_500.clone());
        assert_eq!(
            validate_vendor_payment_body(max_ok.as_object().unwrap())
                .unwrap()
                .applications
                .len(),
            500
        );

        let mut apps_501 = apps_500;
        apps_501.push(json!({ "bill_id": Uuid::from_u128(2000), "amount_cents": 100 }));
        let mut too_many = valid.clone();
        too_many["amount_cents"] = json!(50100);
        too_many["applications"] = Value::Array(apps_501);
        assert_eq!(
            validate_vendor_payment_body(too_many.as_object().unwrap())
                .unwrap_err()
                .code,
            PayvyErrorCode::ValidationError
        );

        // Blank or over-length bank_reference -> VALIDATION_ERROR.
        for bad_ref in [
            json!(""),
            json!("   "),
            json!(123),
            json!("x".repeat(MAX_REFERENCE_CHARS + 1)),
        ] {
            let mut b = valid.clone();
            b["bank_reference"] = bad_ref;
            assert_eq!(
                validate_vendor_payment_body(b.as_object().unwrap()).unwrap_err().code,
                PayvyErrorCode::ValidationError
            );
        }

        // Unknown top-level or application field -> VALIDATION_ERROR.
        let mut unknown = valid.clone();
        unknown["extra"] = json!(1);
        assert_eq!(
            validate_vendor_payment_body(unknown.as_object().unwrap())
                .unwrap_err()
                .code,
            PayvyErrorCode::ValidationError
        );

        // Missing required field -> MISSING_FIELD.
        let mut missing = valid.clone();
        missing.as_object_mut().unwrap().remove("paid_on");
        assert_eq!(
            validate_vendor_payment_body(missing.as_object().unwrap())
                .unwrap_err()
                .code,
            PayvyErrorCode::MissingField
        );
    }

    proptest! {
        #[test]
        fn canonical_hash_is_invariant_to_key_insertion_order_and_excluded_document_url(
            a in -1_000_000i64..1_000_000i64,
            b in "[a-zA-Z0-9 _-]{0,30}",
            c in any::<bool>(),
            url1 in "[a-z0-9]{1,20}",
            url2 in "[a-z0-9]{1,20}",
        ) {
            let mut m1 = Map::new();
            m1.insert("alpha".into(), json!(a));
            m1.insert("beta".into(), json!(b.clone()));
            m1.insert("gamma".into(), json!(c));
            m1.insert("document_url".into(), json!(format!("https://example.test/{url1}")));

            let mut m2 = Map::new();
            m2.insert("gamma".into(), json!(c));
            m2.insert("document_url".into(), json!(format!("https://example.test/{url2}")));
            m2.insert("beta".into(), json!(b));
            m2.insert("alpha".into(), json!(a));

            let h1 = compute_body_hash(PayvyReceiptKind::Bill, &m1);
            let h2 = compute_body_hash(PayvyReceiptKind::Bill, &m2);
            prop_assert_eq!(&h1, &h2);
            prop_assert_eq!(h1.len(), 64);

            // Adding an explicit null field MUST change the hash.
            let mut m3 = m1.clone();
            m3.insert("notes".into(), Value::Null);
            let h3 = compute_body_hash(PayvyReceiptKind::Bill, &m3);
            prop_assert_ne!(h1, h3);
        }

        #[test]
        fn service_period_nested_and_flat_always_hash_identically(
            y in 2020i32..2035i32,
            m in 1u32..=12u32,
            d1 in 1u32..=14u32,
            d2 in 15u32..=28u32,
        ) {
            let s = format!("{y:04}-{m:02}-{d1:02}");
            let e = format!("{y:04}-{m:02}-{d2:02}");
            let mut nested = json!({
                "service_period": { "starts_on": s, "ends_on": e },
                "currency": "USD"
            }).as_object().unwrap().clone();
            let mut flat = json!({
                "service_period_start": s,
                "service_period_end": e,
                "currency": "USD"
            }).as_object().unwrap().clone();

            normalize_service_period(&mut nested).unwrap();
            normalize_service_period(&mut flat).unwrap();
            prop_assert_eq!(
                compute_body_hash(PayvyReceiptKind::Bill, &nested),
                compute_body_hash(PayvyReceiptKind::Bill, &flat)
            );
        }

        #[test]
        fn idempotency_key_accepts_non_blank_printable_up_to_255_bytes(
            raw in "[a-zA-Z0-9._:/-]{1,255}",
        ) {
            let validated = validate_idempotency_key(&raw).unwrap();
            prop_assert_eq!(validated, raw.as_str());
            prop_assert!(validate_idempotency_key("").is_err());
            prop_assert!(validate_idempotency_key("   ").is_err());
            prop_assert!(validate_idempotency_key(&"x".repeat(256)).is_err());
            prop_assert!(validate_idempotency_key("bad\nkey").is_err());
        }

        #[test]
        fn command_idempotency_receipt_key_is_injective_and_input_hash_is_order_invariant(
            actor_a in "(person:[0-9a-f-]{36}|agent:[0-9a-f-]{36}|system)",
            actor_b in "(person:[0-9a-f-]{36}|agent:[0-9a-f-]{36}|system)",
            cmd_a in "[a-z][a-z0-9_]{1,15}\\.[a-z][a-z0-9_]{1,15}",
            cmd_b in "[a-z][a-z0-9_]{1,15}\\.[a-z][a-z0-9_]{1,15}",
            key_a in "[a-zA-Z0-9|._:/ -]{1,64}",
            key_b in "[a-zA-Z0-9|._:/ -]{1,64}",
            x in -10_000i64..10_000i64,
            y in "[a-zA-Z0-9 _-]{0,20}",
        ) {
            let rk_a = command_idempotency_receipt_key(&actor_a, &cmd_a, &key_a);
            let rk_b = command_idempotency_receipt_key(&actor_b, &cmd_b, &key_b);
            prop_assert_eq!(rk_a == rk_b, (actor_a, cmd_a, key_a) == (actor_b, cmd_b, key_b));

            let mut m1 = Map::new();
            m1.insert("x".into(), json!(x));
            m1.insert("y".into(), json!(y.clone()));
            let mut m2 = Map::new();
            m2.insert("y".into(), json!(y));
            m2.insert("x".into(), json!(x));
            let h1 = compute_command_input_hash(&Value::Object(m1));
            let h2 = compute_command_input_hash(&Value::Object(m2));
            prop_assert_eq!(&h1, &h2);
            prop_assert_eq!(h1.len(), 64);
        }
    }

    #[test]
    fn command_idempotency_kind_and_retention_validation() {
        assert_eq!(
            PayvyReceiptKind::parse("command_idempotency"),
            Some(PayvyReceiptKind::CommandIdempotency)
        );
        assert_eq!(PayvyReceiptKind::CommandIdempotency.as_str(), "command_idempotency");
        assert!(PayvyReceiptKind::CommandIdempotency.excluded_hash_fields().is_empty());

        assert_eq!(validate_command_idempotency_retention_days(1), Ok(1));
        assert_eq!(
            validate_command_idempotency_retention_days(DEFAULT_COMMAND_IDEMPOTENCY_RETENTION_DAYS),
            Ok(30)
        );
        assert_eq!(validate_command_idempotency_retention_days(3650), Ok(3650));
        assert!(validate_command_idempotency_retention_days(0).is_err());
        assert!(validate_command_idempotency_retention_days(-7).is_err());
        assert!(validate_command_idempotency_retention_days(3651).is_err());
    }
}

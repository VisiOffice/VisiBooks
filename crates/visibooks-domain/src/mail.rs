//! Pure email delivery rules, daily cap calculation, recipient normalization,
//! merge-variable templates, tracking headers, and invoice email rendering.
//!
//! No I/O, no clock, no database.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::str::FromStr;

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::Cents;
use crate::account::ParseEnumError;
use crate::invoice::{self, InvoiceStatus, Quantity};

/// Daily outbound email cap for companies on the free plan (or with no plan).
pub const DAILY_EMAIL_CAP_FREE: i32 = 50;

/// Daily outbound email cap for companies on a paid plan.
pub const DAILY_EMAIL_CAP_PAID: i32 = 500;

/// Default sender email address used in `From` headers.
pub const DEFAULT_FROM_EMAIL: &str = "hello@visibooks.app";

/// Default AWS SES configuration set header for delivery/open/click/bounce
/// tracking via `POST /webhooks/ses`.
pub const DEFAULT_SES_CONFIGURATION_SET: &str = "visibooks-invoice-tracking";

/// Header identifying the VisiBooks invoice UUID for SES webhook correlation.
pub const HEADER_INVOICE_ID: &str = "X-VisiBooks-Invoice-Id";

/// Header identifying the SES configuration set for event publishing.
pub const HEADER_SES_CONFIGURATION_SET: &str = "X-SES-CONFIGURATION-SET";

/// Statement tracking headers carried for future statement delivery tracking.
pub const HEADER_STATEMENT_SEND_EVENT_ID: &str = "X-VisiBooks-Statement-Send-Event-Id";
pub const HEADER_STATEMENT_SCHEDULE_ID: &str = "X-VisiBooks-Statement-Schedule-Id";
pub const HEADER_STATEMENT_SCHEDULE_RUN_KEY: &str = "X-VisiBooks-Statement-Schedule-Run-Key";

pub const MAX_RECIPIENT_EMAIL_CHARS: usize = 254;
pub const MAX_RECIPIENTS: usize = 50;

/// Outbound books email kind recorded in `email_outbox` and sharing one daily
/// company cap counter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EmailKind {
    InvoicePosted,
    InvoiceReminder,
    CreditNotePosted,
    PaymentReceipt,
    ContactStatement,
    PaymentInitiated,
    PaymentFailed,
    OwnerPaymentNotification,
    PeriodClosed,
    PeriodReopened,
    ReconciliationInvalidated,
    WeeklyHealthDigest,
    DailyDigest,
    DigestReplyResult,
}

impl EmailKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            EmailKind::InvoicePosted => "invoice_posted",
            EmailKind::InvoiceReminder => "invoice_reminder",
            EmailKind::CreditNotePosted => "credit_note_posted",
            EmailKind::PaymentReceipt => "payment_receipt",
            EmailKind::ContactStatement => "contact_statement",
            EmailKind::PaymentInitiated => "payment_initiated",
            EmailKind::PaymentFailed => "payment_failed",
            EmailKind::OwnerPaymentNotification => "owner_payment_notification",
            EmailKind::PeriodClosed => "period_closed",
            EmailKind::PeriodReopened => "period_reopened",
            EmailKind::ReconciliationInvalidated => "reconciliation_invalidated",
            EmailKind::WeeklyHealthDigest => "weekly_health_digest",
            EmailKind::DailyDigest => "daily_digest",
            EmailKind::DigestReplyResult => "digest_reply_result",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "invoice_posted" => EmailKind::InvoicePosted,
            "invoice_reminder" => EmailKind::InvoiceReminder,
            "credit_note_posted" => EmailKind::CreditNotePosted,
            "payment_receipt" => EmailKind::PaymentReceipt,
            "contact_statement" => EmailKind::ContactStatement,
            "payment_initiated" => EmailKind::PaymentInitiated,
            "payment_failed" => EmailKind::PaymentFailed,
            "owner_payment_notification" => EmailKind::OwnerPaymentNotification,
            "period_closed" => EmailKind::PeriodClosed,
            "period_reopened" => EmailKind::PeriodReopened,
            "reconciliation_invalidated" => EmailKind::ReconciliationInvalidated,
            "weekly_health_digest" => EmailKind::WeeklyHealthDigest,
            "daily_digest" => EmailKind::DailyDigest,
            "digest_reply_result" => EmailKind::DigestReplyResult,
            _ => return None,
        })
    }
}

impl fmt::Display for EmailKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for EmailKind {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "email_kind",
            value: s.to_owned(),
        })
    }
}

/// Lifecycle state of an `email_outbox` row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutboxStatus {
    Pending,
    Sending,
    Sent,
    Failed,
    SkippedDailyCap,
}

impl OutboxStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            OutboxStatus::Pending => "pending",
            OutboxStatus::Sending => "sending",
            OutboxStatus::Sent => "sent",
            OutboxStatus::Failed => "failed",
            OutboxStatus::SkippedDailyCap => "skipped_daily_cap",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "pending" => OutboxStatus::Pending,
            "sending" => OutboxStatus::Sending,
            "sent" => OutboxStatus::Sent,
            "failed" => OutboxStatus::Failed,
            "skipped_daily_cap" => OutboxStatus::SkippedDailyCap,
            _ => return None,
        })
    }
}

/// Provider delivery lifecycle reported asynchronously by AWS SES webhooks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryStatus {
    Delivered,
    Bounced,
    Complained,
    Rejected,
}

impl DeliveryStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            DeliveryStatus::Delivered => "delivered",
            DeliveryStatus::Bounced => "bounced",
            DeliveryStatus::Complained => "complained",
            DeliveryStatus::Rejected => "rejected",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "delivered" => DeliveryStatus::Delivered,
            "bounced" => DeliveryStatus::Bounced,
            "complained" => DeliveryStatus::Complained,
            "rejected" => DeliveryStatus::Rejected,
            _ => return None,
        })
    }
}

impl fmt::Display for DeliveryStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Reason an email address was added to the installation-wide suppression list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SuppressionReason {
    HardBounce,
    Complaint,
}

impl SuppressionReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            SuppressionReason::HardBounce => "hard_bounce",
            SuppressionReason::Complaint => "complaint",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "hard_bounce" => SuppressionReason::HardBounce,
            "complaint" => SuppressionReason::Complaint,
            _ => return None,
        })
    }
}

impl fmt::Display for SuppressionReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Default maximum delivery attempts for a single `email_outbox` row before
/// retryable errors (throttling / 5xx) transition the row to `failed`.
pub const DEFAULT_MAX_OUTBOX_ATTEMPTS: i32 = 5;

const RETRY_BACKOFF_BASE_SECS: i64 = 30;
const RETRY_BACKOFF_MAX_SECS: i64 = 3_600;

/// Computes the retry delay in seconds after `attempt` (1-indexed) failed with
/// a retryable provider error (HTTP 429 / throttling / 5xx / transient network
/// error).
///
/// Uses exponential backoff (`30s`, `60s`, `120s`, `240s`, ...) capped at 1
/// hour, honoring a larger `Retry-After` hint from the provider (also capped at
/// 1 hour).
pub fn retry_backoff_seconds(attempt: i32, retry_after_secs: Option<u64>) -> i64 {
    let shift = u32::try_from(attempt.saturating_sub(1)).unwrap_or(0).min(10);
    let exp = RETRY_BACKOFF_BASE_SECS
        .saturating_mul(1_i64 << shift)
        .min(RETRY_BACKOFF_MAX_SECS);
    let hinted = retry_after_secs
        .map(|s| {
            i64::try_from(s)
                .unwrap_or(RETRY_BACKOFF_MAX_SECS)
                .clamp(1, RETRY_BACKOFF_MAX_SECS)
        })
        .unwrap_or(0);
    exp.max(hinted)
}

impl fmt::Display for OutboxStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Last email delivery outcome surfaced directly on an invoice so auto-send
/// skips (especially `daily_cap`) are never swallowed silently.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InvoiceSendStatus {
    Sent,
    DailyCap,
    NoRecipients,
    Failed,
}

impl InvoiceSendStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            InvoiceSendStatus::Sent => "sent",
            InvoiceSendStatus::DailyCap => "daily_cap",
            InvoiceSendStatus::NoRecipients => "no_recipients",
            InvoiceSendStatus::Failed => "failed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "sent" => InvoiceSendStatus::Sent,
            "daily_cap" => InvoiceSendStatus::DailyCap,
            "no_recipients" => InvoiceSendStatus::NoRecipients,
            "failed" => InvoiceSendStatus::Failed,
            _ => return None,
        })
    }
}

impl fmt::Display for InvoiceSendStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Resolves the daily email cap for a company from its entitlement `plan`.
///
/// `"free"` (case-insensitive) and unset/blank plans receive the free cap
/// (`50`/day); any other non-empty plan name (including the suite `"bundle"`
/// plan, as well as legacy `"personal"`, `"pro"`, `"team"`, `"paid"`) receives
/// the paid cap (`500`/day).
pub fn daily_email_cap_for_plan(plan: Option<&str>) -> i32 {
    match plan.map(str::trim).filter(|s| !s.is_empty()) {
        None => DAILY_EMAIL_CAP_FREE,
        Some(p) if p.eq_ignore_ascii_case("free") => DAILY_EMAIL_CAP_FREE,
        Some(_) => DAILY_EMAIL_CAP_PAID,
    }
}

/// Formats integer cents with comma thousands separators and exactly two
/// decimal places, without any floating-point arithmetic.
///
/// Examples: `Cents(0)` -> `"0.00"`, `Cents(2_863_491)` -> `"28,634.91"`,
/// `Cents(-1050)` -> `"-10.50"`.
pub fn format_cents_delimited(cents: Cents) -> String {
    let neg = cents.0 < 0;
    let abs = i128::from(cents.0).abs();
    let whole = abs / 100;
    let frac = abs % 100;

    let whole_str = whole.to_string();
    let mut grouped = String::with_capacity(whole_str.len() + whole_str.len() / 3);
    for (i, ch) in whole_str.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(ch);
    }
    let whole_grouped: String = grouped.chars().rev().collect();

    if neg {
        format!("-{whole_grouped}.{frac:02}")
    } else {
        format!("{whole_grouped}.{frac:02}")
    }
}

/// Formats integer cents as a currency string without floats.
///
/// `"USD"` formats as `"$1,234.56"` / `"-$1,234.56"`; other 3-letter ISO codes
/// format as `"EUR 1,234.56"` / `"-EUR 1,234.56"`.
pub fn format_money(cents: Cents, currency: &str) -> String {
    let neg = cents.0 < 0;
    let abs_cents = Cents(cents.0.wrapping_abs());
    let plain = if cents.0 == i64::MIN {
        // Handle i64::MIN safely via i128.
        let abs = i128::from(cents.0).abs();
        let whole = abs / 100;
        let frac = abs % 100;
        let whole_str = whole.to_string();
        let mut grouped = String::with_capacity(whole_str.len() + whole_str.len() / 3);
        for (i, ch) in whole_str.chars().rev().enumerate() {
            if i > 0 && i % 3 == 0 {
                grouped.push(',');
            }
            grouped.push(ch);
        }
        let whole_grouped: String = grouped.chars().rev().collect();
        format!("{whole_grouped}.{frac:02}")
    } else {
        format_cents_delimited(abs_cents)
    };

    let code = currency.trim().to_ascii_uppercase();
    let prefix = if code.is_empty() || code == "USD" {
        "$".to_owned()
    } else {
        format!("{code} ")
    };

    if neg {
        format!("-{prefix}{plain}")
    } else {
        format!("{prefix}{plain}")
    }
}

/// Resolves the invoice-level tax rate label from per-line rate snapshots (or
/// resolved live rates), falling back to the invoice's default tax rate when
/// lines have no rate metadata.
///
/// Single distinct rate -> e.g. `Some("8.875%")`.
/// Multiple distinct rates -> e.g. `Some("5%, 8.875%")`.
/// No rates -> `None`.
pub fn resolve_invoice_tax_rate_label(line_rates: &[Option<i32>], default_rate: Option<i32>) -> Option<String> {
    let mut distinct: Vec<i32> = line_rates.iter().flatten().copied().collect();
    distinct.sort_unstable();
    distinct.dedup();

    if distinct.is_empty() {
        return invoice::format_tax_rate_label(default_rate);
    }

    let labels: Vec<String> = distinct
        .into_iter()
        .filter_map(|r| invoice::format_tax_rate_label(Some(r)))
        .collect();
    if labels.is_empty() {
        None
    } else {
        Some(labels.join(", "))
    }
}

/// Sanitizes an invoice number into a safe PDF filename (`"<number>.pdf"`), or
/// falls back to `"invoice-draft-<id>.pdf"` when the invoice has no number yet.
pub fn invoice_pdf_filename(invoice_id: Uuid, invoice_number: Option<&str>) -> String {
    let base = invoice_number
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            s.chars()
                .map(|c| match c {
                    '/' | '\\' | '\0' | '\r' | '\n' | '"' | ':' => '-',
                    c if c.is_control() => '-',
                    c => c,
                })
                .collect::<String>()
        })
        .filter(|s| !s.trim_matches('.').is_empty())
        .unwrap_or_else(|| format!("invoice-draft-{invoice_id}"));
    format!("{base}.pdf")
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum MailValidationError {
    #[error("invalid email address {0:?}")]
    InvalidAddress(String),
    #[error("email address exceeds maximum length of {MAX_RECIPIENT_EMAIL_CHARS} characters")]
    AddressTooLong,
    #[error("too many recipients (maximum {MAX_RECIPIENTS})")]
    TooManyRecipients,
}

/// Validates a single trimmed email address (rejects whitespace, control
/// characters / CRLF header injection, missing `@`, or empty local/domain).
pub fn validate_email_address(raw: &str) -> Result<String, MailValidationError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(MailValidationError::InvalidAddress(raw.to_owned()));
    }
    if trimmed.chars().count() > MAX_RECIPIENT_EMAIL_CHARS {
        return Err(MailValidationError::AddressTooLong);
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(MailValidationError::InvalidAddress(trimmed.to_owned()));
    }
    let Some((local, domain)) = trimmed.split_once('@') else {
        return Err(MailValidationError::InvalidAddress(trimmed.to_owned()));
    };
    if local.is_empty()
        || domain.is_empty()
        || domain.contains('@')
        || domain.starts_with('.')
        || domain.ends_with('.')
        || !domain.contains('.')
    {
        return Err(MailValidationError::InvalidAddress(trimmed.to_owned()));
    }
    Ok(trimmed.to_owned())
}

/// Normalizes a list of recipient entries: splits comma-separated values,
/// trims whitespace, ignores blank entries, validates each address, enforces
/// [`MAX_RECIPIENTS`], and deduplicates case-insensitively while preserving
/// first-seen order.
pub fn normalize_recipients(raw: &[String]) -> Result<Vec<String>, MailValidationError> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for entry in raw {
        for part in entry.split(',') {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                continue;
            }
            let valid = validate_email_address(trimmed)?;
            let key = valid.to_ascii_lowercase();
            if seen.insert(key) {
                if out.len() >= MAX_RECIPIENTS {
                    return Err(MailValidationError::TooManyRecipients);
                }
                out.push(valid);
            }
        }
    }
    Ok(out)
}

/// Resolves default invoice recipients from a contact's primary `email` plus
/// `email_recipients` (deduplicated case-insensitively, preserving order).
pub fn resolve_contact_recipients(
    contact_email: Option<&str>,
    extra_recipients: &[String],
) -> Result<Vec<String>, MailValidationError> {
    let mut combined = Vec::with_capacity(extra_recipients.len() + 1);
    if let Some(email) = contact_email {
        combined.push(email.to_owned());
    }
    combined.extend(extra_recipients.iter().cloned());
    normalize_recipients(&combined)
}

/// Sanitizes a display name for an email `From` header, stripping control
/// characters (CR/LF), quotes, and angle brackets to prevent header injection.
pub fn sanitize_header_display_name(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|&c| !c.is_control() && c != '"' && c != '<' && c != '>' && c != '\\')
        .collect();
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Formats a `From` header matching Rails `books_from("<company> via VisiBooks")`.
pub fn format_books_from(company_name: &str, from_email: &str) -> String {
    let sender = sanitize_header_display_name(company_name);
    let addr = from_email.trim();
    if sender.is_empty() {
        format!("VisiBooks <{addr}>")
    } else {
        format!("{sender} via VisiBooks <{addr}>")
    }
}

/// Renders `{{ variable }}` placeholders case-insensitively, leaving unknown
/// placeholders untouched (ported from `BooksMailer#render_statement_template`
/// and `spec/mailers/books_mailer_spec.rb`).
pub fn render_merge_template(template: &str, values: &HashMap<&str, String>) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after_open = &rest[start + 2..];
        let Some(end) = after_open.find("}}") else {
            out.push_str(&rest[start..]);
            return out;
        };
        let raw_token = &after_open[..end];
        let key = raw_token.trim();
        let valid_key = !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphabetic() || b == b'_');
        if valid_key {
            let lower = key.to_ascii_lowercase();
            if let Some(val) = values.get(lower.as_str()) {
                out.push_str(val);
            } else {
                out.push_str(&rest[start..start + 2 + end + 2]);
            }
        } else {
            out.push_str(&rest[start..start + 2 + end + 2]);
        }
        rest = &after_open[end + 2..];
    }
    out.push_str(rest);
    out
}

/// Tracking metadata for contact statement emails (SEAM(#78) / future statement
/// mailer, ported from `spec/mailers/books_mailer_spec.rb`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StatementTracking {
    pub statement_send_event_id: Option<String>,
    pub schedule_id: Option<String>,
    pub schedule_run_key: Option<String>,
}

/// Builds SES tracking headers for a statement email when tracking metadata is
/// present.
pub fn statement_tracking_headers(
    tracking: &StatementTracking,
    ses_configuration_set: Option<&str>,
) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    let mut any = false;
    if let Some(v) = tracking
        .statement_send_event_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        headers.insert(HEADER_STATEMENT_SEND_EVENT_ID.to_owned(), v.to_owned());
        any = true;
    }
    if let Some(v) = tracking.schedule_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        headers.insert(HEADER_STATEMENT_SCHEDULE_ID.to_owned(), v.to_owned());
        any = true;
    }
    if let Some(v) = tracking
        .schedule_run_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        headers.insert(HEADER_STATEMENT_SCHEDULE_RUN_KEY.to_owned(), v.to_owned());
        any = true;
    }
    if any && let Some(cfg_set) = ses_configuration_set.map(str::trim).filter(|s| !s.is_empty()) {
        headers.insert(HEADER_SES_CONFIGURATION_SET.to_owned(), cfg_set.to_owned());
    }
    headers
}

/// Escapes text for safe inclusion in HTML email bodies.
pub fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

/// One invoice line rendered inside the invoice email.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvoiceEmailLine {
    pub description: String,
    pub quantity: Quantity,
    pub unit_price_cents: Cents,
    pub amount_cents: Cents,
}

/// Data needed to render an `invoice_posted` email (pure, no I/O).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvoiceEmailInput<'a> {
    pub company_name: &'a str,
    pub invoice_id: Uuid,
    pub invoice_number: &'a str,
    pub status: InvoiceStatus,
    pub issue_date: NaiveDate,
    pub due_date: NaiveDate,
    pub currency: &'a str,
    pub contact_name: &'a str,
    pub subtotal_cents: Cents,
    pub discount_cents: Cents,
    pub tax_cents: Cents,
    pub tax_rate_label: Option<&'a str>,
    pub total_cents: Cents,
    pub amount_paid_cents: Cents,
    pub balance_due_cents: Cents,
    pub notes: Option<&'a str>,
    pub payment_token: Option<&'a str>,
    pub lines: &'a [InvoiceEmailLine],
}

/// Origin & header configuration used when rendering outbound invoice emails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvoiceEmailConfig<'a> {
    pub from_email: &'a str,
    /// Public API origin for `/public/invoices/:token/view` & `/public/pay/:token`.
    pub public_origin: &'a str,
    /// App origin for fallback authenticated `/invoices/:id` link when no payment token exists.
    pub app_origin: &'a str,
    /// Optional SES configuration set header value.
    pub ses_configuration_set: Option<&'a str>,
}

/// Rendered invoice email ready for transport or recording.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedInvoiceEmail {
    pub from: String,
    pub to: Vec<String>,
    pub subject: String,
    pub text_body: String,
    pub html_body: String,
    pub headers: BTreeMap<String, String>,
    pub invoice_url: String,
    pub pay_url: Option<String>,
    pub attachment_filename: String,
}

/// Renders the `invoice_posted` email (subject, From, tracking headers, links,
/// plain-text body, and HTML body), matching `BooksMailer#invoice_posted` while
/// also displaying discount, paid, and balance due so totals always add up.
pub fn build_invoice_posted_email(
    input: &InvoiceEmailInput<'_>,
    cfg: &InvoiceEmailConfig<'_>,
    recipients: Vec<String>,
) -> RenderedInvoiceEmail {
    let company = input.company_name.trim();
    let number = input.invoice_number.trim();
    let issue_date = input.issue_date.format("%B %d, %Y").to_string();
    let due_date = input.due_date.format("%B %d, %Y").to_string();

    let public_origin = cfg.public_origin.trim().trim_end_matches('/');
    let app_origin = cfg.app_origin.trim().trim_end_matches('/');

    let (invoice_url, pay_url) = match input.payment_token.map(str::trim).filter(|t| !t.is_empty()) {
        Some(token) => (
            format!("{public_origin}/public/invoices/{token}/view"),
            Some(format!("{public_origin}/public/pay/{token}")),
        ),
        None => (format!("{app_origin}/invoices/{}", input.invoice_id), None),
    };

    let from = format_books_from(company, cfg.from_email);
    let subject = format!("Invoice {number} from {}", sanitize_header_display_name(company));

    let mut headers = BTreeMap::new();
    headers.insert(HEADER_INVOICE_ID.to_owned(), input.invoice_id.to_string());
    if let Some(cfg_set) = cfg.ses_configuration_set.map(str::trim).filter(|s| !s.is_empty()) {
        headers.insert(HEADER_SES_CONFIGURATION_SET.to_owned(), cfg_set.to_owned());
    }

    let tax_label = match input.tax_rate_label.map(str::trim).filter(|s| !s.is_empty()) {
        Some(label) => format!("Tax ({label})"),
        None => "Tax".to_owned(),
    };

    let subtotal_str = format_money(input.subtotal_cents, input.currency);
    let discount_str = format_money(Cents(-input.discount_cents.0), input.currency);
    let tax_str = format_money(input.tax_cents, input.currency);
    let total_str = format_money(input.total_cents, input.currency);
    let paid_str = format_money(input.amount_paid_cents, input.currency);
    let balance_str = format_money(input.balance_due_cents, input.currency);

    // ── Plain-text body ───────────────────────────────────────────────────────
    let mut text = String::new();
    text.push_str(&format!("Invoice {number}\n\n"));
    text.push_str(&format!("Hi {},\n\n", input.contact_name.trim()));
    text.push_str(&format!("Here is your invoice from {company}.\n\n"));
    text.push_str(&format!("  Invoice:    {number}\n"));
    text.push_str(&format!("  Issue Date: {issue_date}\n"));
    text.push_str(&format!("  Due Date:   {due_date}\n\n"));
    text.push_str("Line Items:\n");
    for (idx, line) in input.lines.iter().enumerate() {
        let up = format_money(line.unit_price_cents, input.currency);
        let amt = format_money(line.amount_cents, input.currency);
        text.push_str(&format!("  {}. {}\n", idx + 1, line.description.trim()));
        text.push_str(&format!(
            "     Qty: {}  Unit Price: {up}  Amount: {amt}\n",
            line.quantity
        ));
    }
    text.push('\n');
    text.push_str(&format!("  Subtotal: {subtotal_str}\n"));
    if input.discount_cents.is_positive() {
        text.push_str(&format!("  Discount: {discount_str}\n"));
    }
    if !input.tax_cents.is_zero() {
        text.push_str(&format!("  {tax_label}: {tax_str}\n"));
    }
    text.push_str(&format!("  Total:    {total_str}\n"));
    if input.amount_paid_cents.is_positive() {
        text.push_str(&format!("  Paid:     {paid_str}\n"));
        text.push_str(&format!("  Balance Due: {balance_str}\n"));
    }
    text.push_str(&format!("\nPayment is due by {due_date}.\n"));
    if let Some(notes) = input.notes.map(str::trim).filter(|s| !s.is_empty()) {
        text.push_str(&format!("\nNote: {notes}\n"));
    }
    if let Some(ref pay) = pay_url {
        text.push_str(&format!("\nPay Now: {pay}\n"));
    }
    text.push_str(&format!("View Invoice: {invoice_url}\n\n"));
    text.push_str(&format!("--\nSent via VisiBooks on behalf of {company}.\n"));

    // ── HTML body ─────────────────────────────────────────────────────────────
    let esc_company = escape_html(company);
    let esc_contact = escape_html(input.contact_name.trim());
    let esc_number = escape_html(number);
    let esc_tax_label = escape_html(&tax_label);

    let mut rows_html = String::new();
    for (idx, line) in input.lines.iter().enumerate() {
        let desc = escape_html(line.description.trim());
        let up = escape_html(&format_money(line.unit_price_cents, input.currency));
        let amt = escape_html(&format_money(line.amount_cents, input.currency));
        rows_html.push_str(&format!(
            "<tr><td>{}</td><td>{desc}</td><td style=\"text-align:right;\">{}</td>\
             <td style=\"text-align:right;\">{up}</td><td style=\"text-align:right;\">{amt}</td></tr>",
            idx + 1,
            line.quantity
        ));
    }

    let mut tfoot_html = format!(
        "<tr><td colspan=\"4\" style=\"text-align:right;\">Subtotal</td><td style=\"text-align:right;\">{}</td></tr>",
        escape_html(&subtotal_str)
    );
    if input.discount_cents.is_positive() {
        tfoot_html.push_str(&format!(
            "<tr><td colspan=\"4\" style=\"text-align:right;\">Discount</td><td style=\"text-align:right;\">{}</td></tr>",
            escape_html(&discount_str)
        ));
    }
    if !input.tax_cents.is_zero() {
        tfoot_html.push_str(&format!(
            "<tr><td colspan=\"4\" style=\"text-align:right;\">{esc_tax_label}</td><td style=\"text-align:right;\">{}</td></tr>",
            escape_html(&tax_str)
        ));
    }
    tfoot_html.push_str(&format!(
        "<tr><td colspan=\"4\" style=\"text-align:right;font-weight:bold;\">Total</td>\
         <td style=\"text-align:right;font-weight:bold;\">{}</td></tr>",
        escape_html(&total_str)
    ));
    if input.amount_paid_cents.is_positive() {
        tfoot_html.push_str(&format!(
            "<tr><td colspan=\"4\" style=\"text-align:right;\">Paid</td><td style=\"text-align:right;\">{}</td></tr>\
             <tr><td colspan=\"4\" style=\"text-align:right;font-weight:bold;\">Balance Due</td>\
             <td style=\"text-align:right;font-weight:bold;\">{}</td></tr>",
            escape_html(&paid_str),
            escape_html(&balance_str)
        ));
    }

    let notes_html = match input.notes.map(str::trim).filter(|s| !s.is_empty()) {
        Some(notes) => format!("<p style=\"font-style:italic;\">{}</p>", escape_html(notes)),
        None => String::new(),
    };
    let pay_html = match pay_url {
        Some(ref url) => format!("<p><a href=\"{}\">Pay Now</a></p>", escape_html(url)),
        None => String::new(),
    };

    let html_body = format!(
        "<h1>Invoice {esc_number}</h1>\
         <p>Hi {esc_contact}, here is your invoice from <strong>{esc_company}</strong>.</p>\
         <p>Invoice: {esc_number}<br>Issue Date: {issue_date}<br>Due Date: {due_date}</p>\
         <table>\
           <thead><tr><th>#</th><th>Description</th><th>Qty</th><th>Unit Price</th><th>Amount</th></tr></thead>\
           <tbody>{rows_html}</tbody>\
           <tfoot>{tfoot_html}</tfoot>\
         </table>\
         <p>Payment is due by <strong>{due_date}</strong>.</p>\
         {notes_html}\
         {pay_html}\
         <p><a href=\"{}\">View Invoice</a></p>\
         <p>Sent via VisiBooks on behalf of {esc_company}.</p>",
        escape_html(&invoice_url)
    );

    RenderedInvoiceEmail {
        from,
        to: recipients,
        subject,
        text_body: text,
        html_body,
        headers,
        invoice_url,
        pay_url,
        attachment_filename: invoice_pdf_filename(input.invoice_id, Some(number)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn daily_cap_resolves_free_and_paid_plans() {
        assert_eq!(daily_email_cap_for_plan(None), 50);
        assert_eq!(daily_email_cap_for_plan(Some("")), 50);
        assert_eq!(daily_email_cap_for_plan(Some("   ")), 50);
        assert_eq!(daily_email_cap_for_plan(Some("free")), 50);
        assert_eq!(daily_email_cap_for_plan(Some("FREE")), 50);
        assert_eq!(daily_email_cap_for_plan(Some("bundle")), 500);
        assert_eq!(daily_email_cap_for_plan(Some("BUNDLE")), 500);
        assert_eq!(daily_email_cap_for_plan(Some("personal")), 500);
        assert_eq!(daily_email_cap_for_plan(Some("pro")), 500);
        assert_eq!(daily_email_cap_for_plan(Some("team")), 500);
        assert_eq!(daily_email_cap_for_plan(Some("paid")), 500);
    }

    #[test]
    fn money_formatting_is_exact_without_floats() {
        assert_eq!(format_money(Cents(0), "USD"), "$0.00");
        assert_eq!(format_money(Cents(5), "USD"), "$0.05");
        assert_eq!(format_money(Cents(10_000), "USD"), "$100.00");
        // Ported from `spec/mailers/books_mailer_spec.rb` (#statement_review_ready: 2_863_491 -> $28,634.91).
        assert_eq!(format_money(Cents(2_863_491), "USD"), "$28,634.91");
        assert_eq!(format_money(Cents(-123_456), "USD"), "-$1,234.56");
        assert_eq!(format_money(Cents(123_456), "EUR"), "EUR 1,234.56");
        assert_eq!(format_money(Cents(-50), "CAD"), "-CAD 0.50");
    }

    /// Ported from `spec/mailers/books_mailer_spec.rb` (#contact_statement):
    /// renders merge variables and leaves unknown variables unchanged.
    #[test]
    fn merge_template_renders_known_variables_and_preserves_unknown() {
        let mut vals = HashMap::new();
        vals.insert("company_name", "Acme Books".to_owned());
        vals.insert("customer_name", "Coastal Builders".to_owned());
        vals.insert("total_due", format_money(Cents(70_000), "USD"));
        vals.insert("overdue_amount", format_money(Cents(20_000), "USD"));

        assert_eq!(
            render_merge_template("Statement from {{ company_name }} for {{ customer_name }}", &vals),
            "Statement from Acme Books for Coastal Builders"
        );
        assert_eq!(
            render_merge_template(
                "Hi {{ customer_name }}, total due is {{ total_due }} and overdue is {{ overdue_amount }}.",
                &vals
            ),
            "Hi Coastal Builders, total due is $700.00 and overdue is $200.00."
        );
        assert_eq!(
            render_merge_template("Statement {{ unknown_token }}", &vals),
            "Statement {{ unknown_token }}"
        );
        assert_eq!(
            render_merge_template("Hello {{ UNKNOWN_TOKEN }}", &vals),
            "Hello {{ UNKNOWN_TOKEN }}"
        );
    }

    /// Ported from `spec/mailers/books_mailer_spec.rb` (#contact_statement):
    /// adds statement tracking headers when provided.
    #[test]
    fn statement_tracking_headers_match_rails_spec() {
        let headers = statement_tracking_headers(
            &StatementTracking {
                statement_send_event_id: Some("123".into()),
                schedule_id: Some("44".into()),
                schedule_run_key: Some("run-abc".into()),
            },
            Some(DEFAULT_SES_CONFIGURATION_SET),
        );
        assert_eq!(
            headers.get(HEADER_STATEMENT_SEND_EVENT_ID).map(String::as_str),
            Some("123")
        );
        assert_eq!(
            headers.get(HEADER_STATEMENT_SCHEDULE_ID).map(String::as_str),
            Some("44")
        );
        assert_eq!(
            headers.get(HEADER_STATEMENT_SCHEDULE_RUN_KEY).map(String::as_str),
            Some("run-abc")
        );
        assert_eq!(
            headers.get(HEADER_SES_CONFIGURATION_SET).map(String::as_str),
            Some("visibooks-invoice-tracking")
        );

        let empty = statement_tracking_headers(&StatementTracking::default(), Some(DEFAULT_SES_CONFIGURATION_SET));
        assert!(empty.is_empty());
    }

    /// Ported from `spec/mailers/books_mailer_spec.rb` (#coi_request recipient
    /// normalization and custom recipient lists).
    #[test]
    fn recipient_normalization_splits_dedups_and_rejects_injection() {
        let resolved = resolve_contact_recipients(
            Some("billing@example.test"),
            &[
                "BILLING@example.test".into(),
                "ops@example.test, risk@example.test".into(),
                "  ".into(),
            ],
        )
        .unwrap();
        assert_eq!(
            resolved,
            vec!["billing@example.test", "ops@example.test", "risk@example.test"]
        );

        // Rejects header injection / malformed addresses.
        assert!(normalize_recipients(&["bad\r\nBcc: evil@example.test".into()]).is_err());
        assert!(normalize_recipients(&["not-an-email".into()]).is_err());
        assert!(normalize_recipients(&["a@localhost".into()]).is_err());
    }

    #[test]
    fn invoice_posted_email_includes_headers_links_totals_and_escapes_html() {
        let invoice_id = Uuid::from_u128(42);
        let lines = vec![InvoiceEmailLine {
            description: "Design & <Consulting>".into(),
            quantity: "2".parse().unwrap(),
            unit_price_cents: Cents(15_000),
            amount_cents: Cents(30_000),
        }];
        let input = InvoiceEmailInput {
            company_name: "Acme Books",
            invoice_id,
            invoice_number: "INV-00007",
            status: InvoiceStatus::Posted,
            issue_date: NaiveDate::from_ymd_opt(2026, 3, 1).unwrap(),
            due_date: NaiveDate::from_ymd_opt(2026, 3, 31).unwrap(),
            currency: "USD",
            contact_name: "Coastal Builders",
            subtotal_cents: Cents(30_000),
            discount_cents: Cents(2_000),
            tax_cents: Cents(2_663),
            tax_rate_label: Some("8.875%"),
            total_cents: Cents(30_663),
            amount_paid_cents: Cents(10_000),
            balance_due_cents: Cents(20_663),
            notes: Some("Thank you for <your> business!"),
            payment_token: Some("tok-abc-123"),
            lines: &lines,
        };
        let cfg = InvoiceEmailConfig {
            from_email: DEFAULT_FROM_EMAIL,
            public_origin: "https://api.example.test",
            app_origin: "https://app.example.test",
            ses_configuration_set: Some(DEFAULT_SES_CONFIGURATION_SET),
        };

        let rendered = build_invoice_posted_email(&input, &cfg, vec!["billing@example.test".into()]);
        assert_eq!(rendered.from, "Acme Books via VisiBooks <hello@visibooks.app>");
        assert_eq!(rendered.subject, "Invoice INV-00007 from Acme Books");
        assert_eq!(rendered.to, vec!["billing@example.test"]);
        assert_eq!(
            rendered.headers.get(HEADER_INVOICE_ID).map(String::as_str),
            Some(invoice_id.to_string().as_str())
        );
        assert_eq!(
            rendered.headers.get(HEADER_SES_CONFIGURATION_SET).map(String::as_str),
            Some("visibooks-invoice-tracking")
        );
        assert_eq!(
            rendered.invoice_url,
            "https://api.example.test/public/invoices/tok-abc-123/view"
        );
        assert_eq!(
            rendered.pay_url.as_deref(),
            Some("https://api.example.test/public/pay/tok-abc-123")
        );
        assert_eq!(rendered.attachment_filename, "INV-00007.pdf");

        // Plain-text body includes every total component and both links.
        assert!(rendered.text_body.contains("Subtotal: $300.00"));
        assert!(rendered.text_body.contains("Discount: -$20.00"));
        assert!(rendered.text_body.contains("Tax (8.875%): $26.63"));
        assert!(rendered.text_body.contains("Total:    $306.63"));
        assert!(rendered.text_body.contains("Paid:     $100.00"));
        assert!(rendered.text_body.contains("Balance Due: $206.63"));
        assert!(rendered.text_body.contains("Payment is due by March 31, 2026."));
        assert!(
            rendered
                .text_body
                .contains("https://api.example.test/public/pay/tok-abc-123")
        );
        assert!(
            rendered
                .text_body
                .contains("https://api.example.test/public/invoices/tok-abc-123/view")
        );

        // HTML body escapes special characters.
        assert!(rendered.html_body.contains("Design &amp; &lt;Consulting&gt;"));
        assert!(rendered.html_body.contains("Thank you for &lt;your&gt; business!"));
        assert!(!rendered.html_body.contains("<Consulting>"));

        // Without payment_token, falls back to app URL with no pay_url.
        let mut no_tok = input.clone();
        no_tok.payment_token = None;
        let fallback = build_invoice_posted_email(&no_tok, &cfg, vec!["billing@example.test".into()]);
        assert_eq!(
            fallback.invoice_url,
            format!("https://app.example.test/invoices/{invoice_id}")
        );
        assert_eq!(fallback.pay_url, None);
        assert!(!fallback.text_body.contains("Pay Now:"));
    }

    #[test]
    fn resolve_invoice_tax_rate_label_handles_single_multiple_and_fallback() {
        assert_eq!(
            resolve_invoice_tax_rate_label(&[Some(8875), Some(8875)], None),
            Some("8.875%".into())
        );
        assert_eq!(
            resolve_invoice_tax_rate_label(&[Some(8875), None, Some(5000)], None),
            Some("5%, 8.875%".into())
        );
        assert_eq!(resolve_invoice_tax_rate_label(&[None], Some(7500)), Some("7.5%".into()));
        assert_eq!(resolve_invoice_tax_rate_label(&[], None), None);
    }

    #[test]
    fn retry_backoff_doubles_and_honors_retry_after_cap() {
        assert_eq!(retry_backoff_seconds(1, None), 30);
        assert_eq!(retry_backoff_seconds(2, None), 60);
        assert_eq!(retry_backoff_seconds(3, None), 120);
        assert_eq!(retry_backoff_seconds(4, None), 240);
        assert_eq!(retry_backoff_seconds(20, None), 3_600);
        assert_eq!(retry_backoff_seconds(1, Some(90)), 90);
        assert_eq!(retry_backoff_seconds(3, Some(10)), 120);
        assert_eq!(retry_backoff_seconds(1, Some(99_999)), 3_600);
    }

    proptest! {
        #[test]
        fn format_cents_delimited_is_sign_symmetric(cents in -100_000_000_000i64..=100_000_000_000i64) {
            let pos = format_cents_delimited(Cents(cents.abs()));
            let neg = format_cents_delimited(Cents(-cents.abs()));
            if cents == 0 {
                prop_assert_eq!(pos.as_str(), "0.00");
                prop_assert_eq!(neg.as_str(), "0.00");
            } else {
                let expected = format!("-{pos}");
                prop_assert_eq!(neg.as_str(), expected.as_str());
            }
            prop_assert!(pos.contains('.'));
            prop_assert_eq!(pos.split('.').nth(1).unwrap().len(), 2);
        }

        #[test]
        fn sanitize_header_display_name_never_contains_control_chars(raw in ".*") {
            let clean = sanitize_header_display_name(&raw);
            prop_assert!(!clean.chars().any(|c| c.is_control() || c == '"' || c == '<' || c == '>'));
        }
    }
}

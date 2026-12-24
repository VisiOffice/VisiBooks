//! Pure customer payment rules: enums, validation, single GL entry rule,
//! application limit checks, invoice balance recomputation from active
//! applications, generic source echo guard, and the
//! `applied_payments_reached_the_ledger` invariant check.
//!
//! No I/O, no clock, no database.

use std::collections::HashSet;
use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use thiserror::Error;
use uuid::Uuid;

use crate::Cents;
use crate::account::ParseEnumError;
use crate::invariants::{CHECK_APPLIED_PAYMENTS_REACHED_THE_LEDGER, CheckFailure, CheckOutcome, Severity};
use crate::invoice::InvoiceStatus;
use crate::ledger::Side;

pub const DEFAULT_CURRENCY: &str = "USD";
pub const CLEARING_ACCOUNT_DEFAULT_NAME: &str = "Undeposited Funds";
pub const END_REASON_PAYMENT_VOIDED: &str = "payment_voided";
pub const END_REASON_PAYMENT_RETURNED: &str = "payment_returned";
pub const END_REASON_UNAPPLIED: &str = "unapplied";
pub const END_REASON_PAYMENT_REFUNDED: &str = "payment_refunded";
pub const END_REASON_REFUND_VOIDED: &str = "refund_voided";

pub const MAX_REFERENCE_CHARS: usize = 200;
pub const MAX_NOTES_CHARS: usize = 10_000;
pub const MAX_FEE_DESCRIPTION_CHARS: usize = 200;
pub const MAX_PROCESSOR_CHARS: usize = 100;
pub const MAX_PROCESSOR_ID_CHARS: usize = 200;
pub const MAX_ORIGINATED_FROM_CHARS: usize = 100;
pub const MAX_EXTERNAL_CHARS: usize = 200;
pub const MAX_REASON_CHARS: usize = 200;
pub const MAX_GL_ERROR_CHARS: usize = 1_000;

/// How the customer paid.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaymentMethod {
    Cash,
    Check,
    Ach,
    Wire,
    Card,
    #[default]
    Other,
}

impl PaymentMethod {
    pub const fn as_str(self) -> &'static str {
        match self {
            PaymentMethod::Cash => "cash",
            PaymentMethod::Check => "check",
            PaymentMethod::Ach => "ach",
            PaymentMethod::Wire => "wire",
            PaymentMethod::Card => "card",
            PaymentMethod::Other => "other",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "cash" => PaymentMethod::Cash,
            "check" => PaymentMethod::Check,
            "ach" => PaymentMethod::Ach,
            "wire" => PaymentMethod::Wire,
            "card" => PaymentMethod::Card,
            "other" => PaymentMethod::Other,
            _ => return None,
        })
    }

    /// Maps the legacy Rails `books_payments.method` integer enum
    /// (`0 = cash, 1 = check, 2 = ach, 3 = wire, 4 = card, 5 = other`).
    pub fn from_rails_enum(raw: i32) -> Option<Self> {
        Some(match raw {
            0 => PaymentMethod::Cash,
            1 => PaymentMethod::Check,
            2 => PaymentMethod::Ach,
            3 => PaymentMethod::Wire,
            4 => PaymentMethod::Card,
            5 => PaymentMethod::Other,
            _ => return None,
        })
    }
}

impl fmt::Display for PaymentMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for PaymentMethod {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "payment_method",
            value: s.to_owned(),
        })
    }
}

/// Lifecycle state of a customer payment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaymentStatus {
    Pending,
    #[default]
    Confirmed,
    PartiallyRefunded,
    Refunded,
    Void,
}

impl PaymentStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            PaymentStatus::Pending => "pending",
            PaymentStatus::Confirmed => "confirmed",
            PaymentStatus::PartiallyRefunded => "partially_refunded",
            PaymentStatus::Refunded => "refunded",
            PaymentStatus::Void => "void",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "pending" => PaymentStatus::Pending,
            "confirmed" => PaymentStatus::Confirmed,
            "partially_refunded" => PaymentStatus::PartiallyRefunded,
            "refunded" => PaymentStatus::Refunded,
            "void" => PaymentStatus::Void,
            _ => return None,
        })
    }

    /// Maps legacy Rails `books_payments.status` integer values (`0 = pending`,
    /// `1 = confirmed`, `2 = void`). Legacy Rails refund states (`3 = refunded`,
    /// `4 = partially_refunded`) are deliberately not imported because Rails
    /// modeled refunds without cash movement or `payment_refunds` rows.
    pub fn from_rails_enum(raw: i32) -> Option<Self> {
        Some(match raw {
            0 => PaymentStatus::Pending,
            1 => PaymentStatus::Confirmed,
            2 => PaymentStatus::Void,
            _ => return None,
        })
    }

    pub const fn is_rails_refund_enum(raw: i32) -> bool {
        matches!(raw, 3 | 4)
    }

    pub const fn can_apply(self) -> bool {
        matches!(self, PaymentStatus::Confirmed)
    }

    pub const fn can_refund(self) -> bool {
        matches!(self, PaymentStatus::Confirmed | PaymentStatus::PartiallyRefunded)
    }

    pub const fn has_refunds(self) -> bool {
        matches!(self, PaymentStatus::PartiallyRefunded | PaymentStatus::Refunded)
    }

    pub const fn can_void(self) -> bool {
        matches!(self, PaymentStatus::Pending | PaymentStatus::Confirmed)
    }
}

impl fmt::Display for PaymentStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for PaymentStatus {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "payment_status",
            value: s.to_owned(),
        })
    }
}

/// Intrinsic property of a payment deciding whether applying it posts a GL
/// entry (Dr clearing net of fee / Dr fee / Cr A/R) or leaves A/R relief to
/// the categorized bank deposit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptMode {
    /// Cash lands in a bank feed and is categorized directly to A/R.
    /// Applying the payment posts NO GL entry (preventing double relief of A/R).
    #[default]
    BankDeposit,
    /// Payment is received into a clearing account (e.g. Undeposited Funds or
    /// processor clearing) before bank settlement. Applying posts
    /// Dr clearing (net of fee) / Dr fee account / Cr A/R.
    Clearing,
}

impl ReceiptMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            ReceiptMode::BankDeposit => "bank_deposit",
            ReceiptMode::Clearing => "clearing",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "bank_deposit" => ReceiptMode::BankDeposit,
            "clearing" => ReceiptMode::Clearing,
            _ => return None,
        })
    }

    pub const fn posts_to_ledger(self) -> bool {
        matches!(self, ReceiptMode::Clearing)
    }
}

impl fmt::Display for ReceiptMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ReceiptMode {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "receipt_mode",
            value: s.to_owned(),
        })
    }
}

/// Outcome of the payment's clearing GL posting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GlStatus {
    Posted,
    Failed,
    Reversed,
}

impl GlStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            GlStatus::Posted => "posted",
            GlStatus::Failed => "failed",
            GlStatus::Reversed => "reversed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "posted" => GlStatus::Posted,
            "failed" => GlStatus::Failed,
            "reversed" => GlStatus::Reversed,
            _ => return None,
        })
    }
}

impl fmt::Display for GlStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for GlStatus {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "gl_status",
            value: s.to_owned(),
        })
    }
}

/// Lifecycle state of an append-only payment application.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApplicationStatus {
    #[default]
    Active,
    Voided,
}

impl ApplicationStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            ApplicationStatus::Active => "active",
            ApplicationStatus::Voided => "voided",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "active" => ApplicationStatus::Active,
            "voided" => ApplicationStatus::Voided,
            _ => return None,
        })
    }
}

impl fmt::Display for ApplicationStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ApplicationStatus {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "application_status",
            value: s.to_owned(),
        })
    }
}

// ── Field validation & normalization ──────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PaymentValidationError {
    #[error("amount_cents must be greater than zero")]
    NonPositiveAmount,
    #[error("gross_amount_cents must be greater than zero")]
    NonPositiveGrossAmount,
    #[error("fee_cents cannot be negative")]
    NegativeFee,
    #[error("fee_cents ({fee}) cannot exceed payment amount ({amount})")]
    FeeExceedsPayment { fee: Cents, amount: Cents },
    #[error("fee_account_id is required when fee_cents is positive for a clearing payment")]
    MissingFeeAccount,
    #[error("currency must be a 3-letter ISO code")]
    InvalidCurrency,
    #[error("{field} cannot exceed {max} characters")]
    TextTooLong { field: &'static str, max: usize },
    #[error("monetary calculation overflow")]
    Overflow,
}

pub fn validate_amount(amount: Cents) -> Result<Cents, PaymentValidationError> {
    if amount <= Cents::ZERO {
        return Err(PaymentValidationError::NonPositiveAmount);
    }
    Ok(amount)
}

pub fn validate_gross_amount(gross: Option<Cents>) -> Result<Option<Cents>, PaymentValidationError> {
    if let Some(g) = gross
        && g <= Cents::ZERO
    {
        return Err(PaymentValidationError::NonPositiveGrossAmount);
    }
    Ok(gross)
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SplitPaymentValidationError {
    #[error("amount_cents must be greater than zero")]
    NonPositiveNet,
    #[error("gross_amount_cents must be greater than zero")]
    NonPositiveGross,
    #[error("fee_cents cannot be negative")]
    NegativeFee,
    #[error("gross_amount_cents ({gross}) must equal amount_cents ({net}) + fee_cents ({fee})")]
    GrossMismatch { gross: i64, net: i64, fee: i64 },
    #[error("fee_account_id is required when fee_cents > 0")]
    MissingFeeAccount,
    #[error("monetary calculation overflow")]
    Overflow,
}

/// Validates a split payment payload (`gross_amount_cents` = `amount_cents`
/// (net) + `fee_cents`, with `fee_account_id` required whenever `fee_cents > 0`).
pub fn validate_split_payment(
    net_amount: Cents,
    gross_amount: Cents,
    fee_cents: Cents,
    fee_account_id: Option<Uuid>,
) -> Result<(), SplitPaymentValidationError> {
    if net_amount <= Cents::ZERO {
        return Err(SplitPaymentValidationError::NonPositiveNet);
    }
    if gross_amount <= Cents::ZERO {
        return Err(SplitPaymentValidationError::NonPositiveGross);
    }
    if fee_cents < Cents::ZERO {
        return Err(SplitPaymentValidationError::NegativeFee);
    }
    let expected_gross = net_amount
        .checked_add(fee_cents)
        .ok_or(SplitPaymentValidationError::Overflow)?;
    if gross_amount != expected_gross {
        return Err(SplitPaymentValidationError::GrossMismatch {
            gross: gross_amount.0,
            net: net_amount.0,
            fee: fee_cents.0,
        });
    }
    if fee_cents > Cents::ZERO && fee_account_id.is_none() {
        return Err(SplitPaymentValidationError::MissingFeeAccount);
    }
    Ok(())
}

pub fn validate_fee(
    amount: Cents,
    fee: Cents,
    fee_account_id: Option<Uuid>,
    receipt_mode: ReceiptMode,
) -> Result<Cents, PaymentValidationError> {
    if fee < Cents::ZERO {
        return Err(PaymentValidationError::NegativeFee);
    }
    if fee > amount {
        return Err(PaymentValidationError::FeeExceedsPayment { fee, amount });
    }
    if fee > Cents::ZERO && receipt_mode == ReceiptMode::Clearing && fee_account_id.is_none() {
        return Err(PaymentValidationError::MissingFeeAccount);
    }
    Ok(fee)
}

pub fn normalize_currency(raw: Option<&str>) -> Result<String, PaymentValidationError> {
    let trimmed = match raw {
        Some(s) => s.trim(),
        None => return Ok(DEFAULT_CURRENCY.to_owned()),
    };
    if trimmed.is_empty() {
        return Ok(DEFAULT_CURRENCY.to_owned());
    }
    if trimmed.len() != 3 || !trimmed.bytes().all(|b| b.is_ascii_alphabetic()) {
        return Err(PaymentValidationError::InvalidCurrency);
    }
    Ok(trimmed.to_ascii_uppercase())
}

pub fn normalize_optional_text(
    raw: Option<&str>,
    field: &'static str,
    max_chars: usize,
) -> Result<Option<String>, PaymentValidationError> {
    let Some(s) = raw else {
        return Ok(None);
    };
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > max_chars {
        return Err(PaymentValidationError::TextTooLong { field, max: max_chars });
    }
    Ok(Some(trimmed.to_owned()))
}

pub fn truncate_gl_error(message: &str) -> String {
    let trimmed = message.trim();
    if trimmed.chars().count() <= MAX_GL_ERROR_CHARS {
        trimmed.to_owned()
    } else {
        trimmed.chars().take(MAX_GL_ERROR_CHARS).collect()
    }
}

/// Generic webhook echo guard replacing Rails' customer-specific external_id
/// prefix check: returns `false` when the payment originated from `target_source`
/// (case-insensitive) so webhooks never echo a payment back to its origin.
pub fn should_emit_webhook_for_source(originated_from: Option<&str>, target_source: &str) -> bool {
    let target = target_source.trim();
    if target.is_empty() {
        return true;
    }
    match originated_from.map(str::trim).filter(|s| !s.is_empty()) {
        Some(origin) => !origin.eq_ignore_ascii_case(target),
        None => true,
    }
}

// ── Single pure rule for a payment's GL entry ─────────────────────────────────

#[derive(Debug, Clone)]
pub struct PaymentGlInput<'a> {
    pub payment_id: Uuid,
    pub receipt_mode: ReceiptMode,
    pub contact_id: Uuid,
    pub customer_name: &'a str,
    pub received_on: NaiveDate,
    pub applied_amount: Cents,
    pub fee_cents: Cents,
    pub fee_account_id: Option<Uuid>,
    pub fee_description: Option<&'a str>,
    pub clearing_account_id: Option<Uuid>,
    pub ar_account_id: Option<Uuid>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaymentGlLine {
    pub account_id: Uuid,
    pub side: Side,
    pub amount: Cents,
    pub memo: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltPaymentGlEntry {
    pub entry_date: NaiveDate,
    pub memo: String,
    pub contact_id: Uuid,
    pub lines: Vec<PaymentGlLine>,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PaymentGlError {
    #[error("no accounts receivable account configured")]
    MissingArAccount,
    #[error("no payment clearing account configured")]
    MissingClearingAccount,
    #[error("fee_account_id is required when fee_cents is positive")]
    MissingFeeAccount,
    #[error("fee_cents cannot be negative")]
    NegativeFee,
    #[error("fee_cents ({fee}) exceeds applied amount ({applied})")]
    FeeExceedsAppliedAmount { fee: Cents, applied: Cents },
    #[error("monetary calculation overflow")]
    Overflow,
}

impl PaymentGlError {
    pub const fn code(&self) -> &'static str {
        match self {
            PaymentGlError::MissingArAccount => "ar_account_missing",
            PaymentGlError::MissingClearingAccount => "clearing_account_missing",
            PaymentGlError::MissingFeeAccount => "fee_account_missing",
            PaymentGlError::NegativeFee => "invalid_fee",
            PaymentGlError::FeeExceedsAppliedAmount { .. } => "fee_exceeds_applied_amount",
            PaymentGlError::Overflow => "amount_overflow",
        }
    }
}

/// The single pure rule deciding a customer payment's GL entry.
///
/// - [`ReceiptMode::BankDeposit`]: returns `Ok(None)`. A/R relief comes from
///   categorizing the bank deposit to Accounts Receivable; posting here would
///   double-relieve A/R.
/// - [`ReceiptMode::Clearing`]: posts a balanced entry dated `received_on`:
///   - `Dr clearing_account` for `applied_amount - fee_cents` (omitted if 0)
///   - `Dr fee_account` for `fee_cents` (when `fee_cents > 0`)
///   - `Cr ar_account` for `applied_amount`
pub fn build_payment_gl_entry(input: &PaymentGlInput<'_>) -> Result<Option<BuiltPaymentGlEntry>, PaymentGlError> {
    if input.receipt_mode == ReceiptMode::BankDeposit {
        return Ok(None);
    }
    if input.applied_amount <= Cents::ZERO {
        return Ok(None);
    }
    if input.fee_cents < Cents::ZERO {
        return Err(PaymentGlError::NegativeFee);
    }
    if input.fee_cents > input.applied_amount {
        return Err(PaymentGlError::FeeExceedsAppliedAmount {
            fee: input.fee_cents,
            applied: input.applied_amount,
        });
    }
    if input.fee_cents > Cents::ZERO && input.fee_account_id.is_none() {
        return Err(PaymentGlError::MissingFeeAccount);
    }

    let ar_account_id = input.ar_account_id.ok_or(PaymentGlError::MissingArAccount)?;
    let clearing_account_id = input
        .clearing_account_id
        .ok_or(PaymentGlError::MissingClearingAccount)?;

    let clearing_net = input
        .applied_amount
        .checked_sub(input.fee_cents)
        .ok_or(PaymentGlError::Overflow)?;

    let mut lines = Vec::with_capacity(3);
    if clearing_net > Cents::ZERO {
        lines.push(PaymentGlLine {
            account_id: clearing_account_id,
            side: Side::Debit,
            amount: clearing_net,
            memo: format!("Payment {}", input.payment_id),
        });
    }
    if input.fee_cents > Cents::ZERO {
        let fee_account_id = input.fee_account_id.expect("checked above");
        let fee_memo = input
            .fee_description
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Processing fee");
        lines.push(PaymentGlLine {
            account_id: fee_account_id,
            side: Side::Debit,
            amount: input.fee_cents,
            memo: fee_memo.to_owned(),
        });
    }
    lines.push(PaymentGlLine {
        account_id: ar_account_id,
        side: Side::Credit,
        amount: input.applied_amount,
        memo: "Applied to invoices".to_owned(),
    });

    let customer = input.customer_name.trim();
    let memo = if customer.is_empty() {
        "Payment received".to_owned()
    } else {
        format!("Payment received — {customer}")
    };

    Ok(Some(BuiltPaymentGlEntry {
        entry_date: input.received_on,
        memo,
        contact_id: input.contact_id,
        lines,
    }))
}

// ── Application limits & invoice balance recomputation ────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApplicationTarget {
    pub invoice_id: Uuid,
    pub amount: Cents,
    pub invoice_status: InvoiceStatus,
    pub invoice_contact_id: Uuid,
    pub invoice_balance_due: Cents,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ApplicationError {
    #[error("payment is void and cannot be applied")]
    PaymentVoid,
    #[error("payment is pending and must be confirmed before applying")]
    PaymentPending,
    #[error("payment has refunds and cannot be applied")]
    PaymentRefunded,
    #[error("at least one application is required")]
    NoApplications,
    #[error("duplicate invoice {invoice_id} in application list")]
    DuplicateInvoice { invoice_id: Uuid },
    #[error("payment already has an active application to invoice {invoice_id}")]
    AlreadyAppliedToInvoice { invoice_id: Uuid },
    #[error("application amount must be greater than zero")]
    NonPositiveAmount,
    #[error("invoice {invoice_id} is not posted (status: {status}); post it first")]
    InvoiceNotPosted { invoice_id: Uuid, status: InvoiceStatus },
    #[error("invoices must belong to the payment's customer; one payment settles one customer")]
    MixedCustomers,
    #[error("applications total {requested_total} exceeds payment amount {payment_amount}")]
    OverApplied {
        requested_total: Cents,
        payment_amount: Cents,
    },
    #[error("application of {amount} exceeds invoice {invoice_id} remaining balance of {balance_due}")]
    ExceedsInvoiceBalance {
        invoice_id: Uuid,
        amount: Cents,
        balance_due: Cents,
    },
    #[error("monetary calculation overflow")]
    Overflow,
}

impl ApplicationError {
    /// Stable error codes matching legacy Rails `apply_customer_payment` where
    /// applicable (`INVOICE_NOT_POSTED`, `MIXED_CUSTOMERS`, `OVER_APPLIED`,
    /// `EXCEEDS_INVOICE_BALANCE`, `NO_APPLICATIONS`).
    pub const fn code(&self) -> &'static str {
        match self {
            ApplicationError::PaymentVoid => "payment_void",
            ApplicationError::PaymentPending => "payment_pending",
            ApplicationError::PaymentRefunded => "payment_refunded",
            ApplicationError::NoApplications => "NO_APPLICATIONS",
            ApplicationError::DuplicateInvoice { .. } => "duplicate_invoice",
            ApplicationError::AlreadyAppliedToInvoice { .. } => "application_already_exists",
            ApplicationError::NonPositiveAmount => "invalid_amount",
            ApplicationError::InvoiceNotPosted { .. } => "INVOICE_NOT_POSTED",
            ApplicationError::MixedCustomers => "MIXED_CUSTOMERS",
            ApplicationError::OverApplied { .. } => "OVER_APPLIED",
            ApplicationError::ExceedsInvoiceBalance { .. } => "EXCEEDS_INVOICE_BALANCE",
            ApplicationError::Overflow => "amount_overflow",
        }
    }
}

/// Validates a batch of payment applications against payment state, invoice
/// status, customer identity, uniqueness, unapplied payment headroom, and each
/// invoice's remaining balance.
///
/// Returns the total `Cents` being applied in this batch on success.
pub fn validate_application_batch(
    payment_status: PaymentStatus,
    payment_contact_id: Uuid,
    payment_amount: Cents,
    already_applied_on_payment: Cents,
    existing_active_invoice_ids: &HashSet<Uuid>,
    targets: &[ApplicationTarget],
) -> Result<Cents, ApplicationError> {
    match payment_status {
        PaymentStatus::Void => return Err(ApplicationError::PaymentVoid),
        PaymentStatus::Pending => return Err(ApplicationError::PaymentPending),
        PaymentStatus::PartiallyRefunded | PaymentStatus::Refunded => return Err(ApplicationError::PaymentRefunded),
        PaymentStatus::Confirmed => {}
    }

    if targets.is_empty() {
        return Err(ApplicationError::NoApplications);
    }

    let mut seen_invoices = HashSet::with_capacity(targets.len());
    let mut batch_total = Cents::ZERO;

    // Validate status, customer, positivity, and uniqueness first (matches
    // Rails ordering so draft/mixed-customer errors surface before balance math).
    for t in targets {
        if !seen_invoices.insert(t.invoice_id) {
            return Err(ApplicationError::DuplicateInvoice {
                invoice_id: t.invoice_id,
            });
        }
        if existing_active_invoice_ids.contains(&t.invoice_id) {
            return Err(ApplicationError::AlreadyAppliedToInvoice {
                invoice_id: t.invoice_id,
            });
        }
        if t.amount <= Cents::ZERO {
            return Err(ApplicationError::NonPositiveAmount);
        }
        if t.invoice_status != InvoiceStatus::Posted {
            return Err(ApplicationError::InvoiceNotPosted {
                invoice_id: t.invoice_id,
                status: t.invoice_status,
            });
        }
        if t.invoice_contact_id != payment_contact_id {
            return Err(ApplicationError::MixedCustomers);
        }
        batch_total = batch_total.checked_add(t.amount).ok_or(ApplicationError::Overflow)?;
    }

    let new_applied_total = already_applied_on_payment
        .checked_add(batch_total)
        .ok_or(ApplicationError::Overflow)?;
    if new_applied_total > payment_amount {
        return Err(ApplicationError::OverApplied {
            requested_total: new_applied_total,
            payment_amount,
        });
    }

    for t in targets {
        if t.amount > t.invoice_balance_due {
            return Err(ApplicationError::ExceedsInvoiceBalance {
                invoice_id: t.invoice_id,
                amount: t.amount,
                balance_due: t.invoice_balance_due,
            });
        }
    }

    Ok(batch_total)
}

/// Recomputed payment-side balances for an invoice. Document totals
/// (`subtotal_cents`, `discount_cents`, `tax_cents`, `total_cents`) are never
/// recomputed or touched here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecomputedInvoiceBalances {
    pub amount_paid_cents: Cents,
    pub balance_due_cents: Cents,
}

/// Recomputes an invoice's `amount_paid_cents` and `balance_due_cents` strictly
/// from its stored `total_cents` and the sum of its active applications.
pub fn recompute_invoice_balances(
    invoice_total_cents: Cents,
    invoice_status: InvoiceStatus,
    active_payment_applied_cents: Cents,
    active_credit_applied_cents: Cents,
) -> Result<RecomputedInvoiceBalances, PaymentValidationError> {
    if active_payment_applied_cents < Cents::ZERO || active_credit_applied_cents < Cents::ZERO {
        return Err(PaymentValidationError::NonPositiveAmount);
    }
    let amount_paid_cents = active_payment_applied_cents
        .checked_add(active_credit_applied_cents)
        .ok_or(PaymentValidationError::Overflow)?;
    let balance_due_cents = if invoice_status == InvoiceStatus::Void {
        Cents::ZERO
    } else {
        invoice_total_cents
            .checked_sub(amount_paid_cents)
            .ok_or(PaymentValidationError::Overflow)?
    };
    Ok(RecomputedInvoiceBalances {
        amount_paid_cents,
        balance_due_cents,
    })
}

/// Computes remaining unapplied amount on a payment (`amount_cents - active_applied`).
pub fn unapplied_cents(payment_amount: Cents, active_applied: Cents) -> Cents {
    Cents(payment_amount.0.saturating_sub(active_applied.0))
}

/// Computes remaining refundable amount on a payment (`amount_cents - refunded_cents`).
pub fn refundable_cents(payment_amount: Cents, refunded_cents: Cents) -> Cents {
    Cents(payment_amount.0.saturating_sub(refunded_cents.0))
}

/// Computes remaining unapplied amount on a payment net of refunds
/// (`amount_cents - refunded_cents - active_applied`).
pub fn net_unapplied_cents(payment_amount: Cents, refunded_cents: Cents, active_applied: Cents) -> Cents {
    Cents(
        payment_amount
            .0
            .saturating_sub(refunded_cents.0)
            .saturating_sub(active_applied.0),
    )
}

// ── Customer payment refunds (issue #75) ──────────────────────────────────────

/// Lifecycle state of an append-only customer payment refund row.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefundStatus {
    #[default]
    Posted,
    Voided,
}

impl RefundStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            RefundStatus::Posted => "posted",
            RefundStatus::Voided => "voided",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "posted" => RefundStatus::Posted,
            "voided" => RefundStatus::Voided,
            _ => return None,
        })
    }
}

impl fmt::Display for RefundStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for RefundStatus {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "refund_status",
            value: s.to_owned(),
        })
    }
}

/// Snapshot of one payment application unapplied (wholly or partially) by a
/// customer payment refund, persisted in `payment_refunds.unapplied_applications`
/// so `payment.refund_void` can restore the exact invoice applications.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnappliedApplicationRecord {
    pub original_application_id: Uuid,
    pub invoice_id: Uuid,
    pub unapplied_cents: Cents,
    pub original_amount_cents: Cents,
    pub applied_on: NaiveDate,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replacement_application_id: Option<Uuid>,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum RefundError {
    #[error("payment is void and cannot be refunded")]
    PaymentVoid,
    #[error("payment is pending and must be confirmed before refunding")]
    PaymentPending,
    #[error("refund amount must be greater than zero")]
    NonPositiveAmount,
    #[error("refund amount ({requested}) exceeds refundable amount ({refundable})")]
    ExceedsRefundable { requested: Cents, refundable: Cents },
    #[error("cash_account_id cannot be the same as the accounts receivable account")]
    SameAccountAsAr,
    #[error("monetary calculation overflow")]
    Overflow,
}

impl RefundError {
    pub const fn code(&self) -> &'static str {
        match self {
            RefundError::PaymentVoid => "payment_void",
            RefundError::PaymentPending => "payment_pending",
            RefundError::NonPositiveAmount => "invalid_amount",
            RefundError::ExceedsRefundable { .. } => "exceeds_refundable",
            RefundError::SameAccountAsAr => "invalid_cash_account",
            RefundError::Overflow => "amount_overflow",
        }
    }
}

/// New refund totals and payment status resulting from applying a refund.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RefundStateAfter {
    pub new_refunded_cents: Cents,
    pub new_status: PaymentStatus,
    pub remaining_refundable_cents: Cents,
}

/// Validates a requested refund amount against payment status, payment amount,
/// and already-refunded cents, returning the resulting `refunded_cents` and
/// payment `status`.
pub fn validate_refund_amount(
    status: PaymentStatus,
    payment_amount: Cents,
    already_refunded: Cents,
    refund_amount: Cents,
) -> Result<RefundStateAfter, RefundError> {
    match status {
        PaymentStatus::Void => return Err(RefundError::PaymentVoid),
        PaymentStatus::Pending => return Err(RefundError::PaymentPending),
        PaymentStatus::Confirmed | PaymentStatus::PartiallyRefunded | PaymentStatus::Refunded => {}
    }

    if refund_amount <= Cents::ZERO {
        return Err(RefundError::NonPositiveAmount);
    }

    let refundable = payment_amount
        .checked_sub(already_refunded)
        .ok_or(RefundError::Overflow)?;
    if refund_amount > refundable {
        return Err(RefundError::ExceedsRefundable {
            requested: refund_amount,
            refundable,
        });
    }

    let new_refunded_cents = already_refunded
        .checked_add(refund_amount)
        .ok_or(RefundError::Overflow)?;
    let remaining_refundable_cents = payment_amount
        .checked_sub(new_refunded_cents)
        .ok_or(RefundError::Overflow)?;
    let new_status = if new_refunded_cents == payment_amount {
        PaymentStatus::Refunded
    } else {
        PaymentStatus::PartiallyRefunded
    };

    Ok(RefundStateAfter {
        new_refunded_cents,
        new_status,
        remaining_refundable_cents,
    })
}

/// Recomputes `(new_refunded_cents, new_status)` on a payment after voiding a
/// refund of `voided_refund_amount`.
pub fn status_after_refund_void(
    payment_amount: Cents,
    current_refunded: Cents,
    voided_refund_amount: Cents,
) -> Result<(Cents, PaymentStatus), RefundError> {
    if voided_refund_amount <= Cents::ZERO {
        return Err(RefundError::NonPositiveAmount);
    }
    if voided_refund_amount > current_refunded {
        return Err(RefundError::Overflow);
    }
    let new_refunded = current_refunded
        .checked_sub(voided_refund_amount)
        .ok_or(RefundError::Overflow)?;
    let new_status = if new_refunded == Cents::ZERO {
        PaymentStatus::Confirmed
    } else if new_refunded >= payment_amount {
        PaymentStatus::Refunded
    } else {
        PaymentStatus::PartiallyRefunded
    };
    Ok((new_refunded, new_status))
}

/// One active payment application available to unapply during a refund.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RefundableApplication {
    pub id: Uuid,
    pub invoice_id: Uuid,
    pub amount_cents: Cents,
    pub applied_on: NaiveDate,
    pub created_at: DateTime<Utc>,
}

/// Planned removal (or partial split) of one active payment application during
/// a refund.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlannedUnapplication {
    pub application_id: Uuid,
    pub invoice_id: Uuid,
    pub original_amount_cents: Cents,
    pub unapply_cents: Cents,
    /// When `Some(rem)`, the original application is voided and replaced by an
    /// active application for `rem` so `payment_applications` stays append-only.
    pub remainder_cents: Option<Cents>,
    pub applied_on: NaiveDate,
}

/// Plans which active applications to unapply for a refund of `refund_amount`,
/// walking applications **newest first** (`created_at DESC, id DESC`) up to
/// `refund_amount`.
pub fn plan_refund_unapplications(
    applications: &[RefundableApplication],
    refund_amount: Cents,
) -> Result<Vec<PlannedUnapplication>, RefundError> {
    if refund_amount <= Cents::ZERO {
        return Err(RefundError::NonPositiveAmount);
    }

    let mut ordered: Vec<RefundableApplication> = applications.to_vec();
    ordered.sort_by(|a, b| b.created_at.cmp(&a.created_at).then_with(|| b.id.cmp(&a.id)));

    let mut remaining = refund_amount;
    let mut plan = Vec::new();
    for app in ordered {
        if remaining <= Cents::ZERO {
            break;
        }
        if app.amount_cents <= Cents::ZERO {
            continue;
        }
        let take = if app.amount_cents <= remaining {
            app.amount_cents
        } else {
            remaining
        };
        let rem = app.amount_cents.checked_sub(take).ok_or(RefundError::Overflow)?;
        remaining = remaining.checked_sub(take).ok_or(RefundError::Overflow)?;
        plan.push(PlannedUnapplication {
            application_id: app.id,
            invoice_id: app.invoice_id,
            original_amount_cents: app.amount_cents,
            unapply_cents: take,
            remainder_cents: if rem > Cents::ZERO { Some(rem) } else { None },
            applied_on: app.applied_on,
        });
    }

    Ok(plan)
}

/// Inputs to the pure customer payment refund journal-entry builder.
#[derive(Debug, Clone)]
pub struct RefundGlInput<'a> {
    pub payment_id: Uuid,
    pub contact_id: Uuid,
    pub customer_name: &'a str,
    pub refund_date: NaiveDate,
    pub amount_cents: Cents,
    pub reason: Option<&'a str>,
    pub ar_account_id: Uuid,
    pub cash_account_id: Uuid,
}

/// Builds the balanced journal entry for a customer payment refund:
/// - **Dr Accounts Receivable** for `amount_cents`
/// - **Cr Cash/Bank/Clearing** for `amount_cents`
///
/// Money always leaves the books on `refund_date`. When `concession: true`, a
/// separate credit note entry (`Dr Revenue / Cr A/R`) offsets the A/R debit so
/// the net effect across the two entries is `Dr Revenue / Cr Cash`.
pub fn build_refund_gl_entry(input: &RefundGlInput<'_>) -> Result<BuiltPaymentGlEntry, RefundError> {
    if input.amount_cents <= Cents::ZERO {
        return Err(RefundError::NonPositiveAmount);
    }
    if input.ar_account_id == input.cash_account_id {
        return Err(RefundError::SameAccountAsAr);
    }

    let customer = input.customer_name.trim();
    let reason_trimmed = input.reason.map(str::trim).filter(|s| !s.is_empty());
    let memo = match (customer.is_empty(), reason_trimmed) {
        (false, Some(r)) => format!("Customer refund — {customer}: {r}"),
        (false, None) => format!("Customer refund — {customer}"),
        (true, Some(r)) => format!("Customer refund: {r}"),
        (true, None) => "Customer refund".to_owned(),
    };
    let ar_memo = reason_trimmed.unwrap_or("Customer payment refund").to_owned();
    let cash_memo = format!("Refund of payment {}", input.payment_id);

    Ok(BuiltPaymentGlEntry {
        entry_date: input.refund_date,
        memo,
        contact_id: input.contact_id,
        lines: vec![
            PaymentGlLine {
                account_id: input.ar_account_id,
                side: Side::Debit,
                amount: input.amount_cents,
                memo: ar_memo,
            },
            PaymentGlLine {
                account_id: input.cash_account_id,
                side: Side::Credit,
                amount: input.amount_cents,
                memo: cash_memo,
            },
        ],
    })
}

// ── Invariant check: applied_payments_reached_the_ledger ──────────────────────

/// Summary of failed payment GL postings for a single category (e.g.
/// `"customer payments"`, and `"vendor payments"` when #89 lands).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedPaymentGlBucket {
    pub label: &'static str,
    pub count: i64,
    pub total_cents: Cents,
    pub oldest_at: Option<DateTime<Utc>>,
    pub reasons: Vec<String>,
}

/// Pure rule for `applied_payments_reached_the_ledger`: any non-void payment
/// whose clearing GL posting failed leaves the subledger moved while A/R in the
/// ledger has not moved.
pub fn check_applied_payments_reached_the_ledger(buckets: &[FailedPaymentGlBucket]) -> CheckOutcome {
    let stuck: Vec<&FailedPaymentGlBucket> = buckets.iter().filter(|b| b.count > 0).collect();
    if stuck.is_empty() {
        return CheckOutcome::Passed;
    }

    let mut total_minor: i64 = 0;
    let mut oldest: Option<DateTime<Utc>> = None;
    let mut counts = serde_json::Map::new();
    let mut reasons = Vec::new();
    let mut seen_reasons = HashSet::new();

    for b in &stuck {
        total_minor = total_minor.saturating_add(b.total_cents.0);
        counts.insert(b.label.to_owned(), json!(b.count));
        if let Some(at) = b.oldest_at {
            oldest = Some(match oldest {
                Some(prev) => prev.min(at),
                None => at,
            });
        }
        for r in &b.reasons {
            if seen_reasons.insert(r.clone()) {
                reasons.push(r.clone());
            }
        }
    }

    CheckOutcome::failed(CheckFailure {
        check: CHECK_APPLIED_PAYMENTS_REACHED_THE_LEDGER.to_owned(),
        severity: Severity::Critical,
        summary: format!("{} of applied payments never posted to the ledger", Cents(total_minor)),
        evidence: json!({
            "total_minor": total_minor,
            "counts": counts,
            "oldest_at": oldest.map(|t| t.to_rfc3339()),
            "reasons": reasons,
        }),
        fix_hint: "The subledger moved and the ledger did not. Fix what each reason names — \
                   usually a closed period or a missing account — then re-run payment.post_gl; \
                   it is idempotent and will not double up."
            .to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    #[test]
    fn bank_deposit_payment_posts_no_gl_entry() {
        let entry = build_payment_gl_entry(&PaymentGlInput {
            payment_id: Uuid::now_v7(),
            receipt_mode: ReceiptMode::BankDeposit,
            contact_id: Uuid::now_v7(),
            customer_name: "Acme Corp",
            received_on: d(2026, 7, 10),
            applied_amount: Cents(50_000),
            fee_cents: Cents::ZERO,
            fee_account_id: None,
            fee_description: None,
            clearing_account_id: Some(Uuid::now_v7()),
            ar_account_id: Some(Uuid::now_v7()),
        })
        .unwrap();
        assert!(entry.is_none());
    }

    #[test]
    fn clearing_payment_without_fee_posts_dr_clearing_cr_ar() {
        let clearing = Uuid::now_v7();
        let ar = Uuid::now_v7();
        let pid = Uuid::now_v7();
        let cid = Uuid::now_v7();

        let built = build_payment_gl_entry(&PaymentGlInput {
            payment_id: pid,
            receipt_mode: ReceiptMode::Clearing,
            contact_id: cid,
            customer_name: "Acme Corp",
            received_on: d(2026, 7, 10),
            applied_amount: Cents(50_000),
            fee_cents: Cents::ZERO,
            fee_account_id: None,
            fee_description: None,
            clearing_account_id: Some(clearing),
            ar_account_id: Some(ar),
        })
        .unwrap()
        .expect("clearing payment must produce an entry");

        assert_eq!(built.entry_date, d(2026, 7, 10));
        assert_eq!(built.memo, "Payment received — Acme Corp");
        assert_eq!(built.contact_id, cid);
        assert_eq!(built.lines.len(), 2);
        assert_eq!(built.lines[0].account_id, clearing);
        assert_eq!(built.lines[0].side, Side::Debit);
        assert_eq!(built.lines[0].amount, Cents(50_000));
        assert_eq!(built.lines[1].account_id, ar);
        assert_eq!(built.lines[1].side, Side::Credit);
        assert_eq!(built.lines[1].amount, Cents(50_000));
    }

    #[test]
    fn clearing_payment_with_fee_splits_clearing_net_and_fee_expense() {
        let clearing = Uuid::now_v7();
        let fee_acct = Uuid::now_v7();
        let ar = Uuid::now_v7();

        let built = build_payment_gl_entry(&PaymentGlInput {
            payment_id: Uuid::now_v7(),
            receipt_mode: ReceiptMode::Clearing,
            contact_id: Uuid::now_v7(),
            customer_name: "Acme Corp",
            received_on: d(2026, 7, 10),
            applied_amount: Cents(10_000),
            fee_cents: Cents(320),
            fee_account_id: Some(fee_acct),
            fee_description: Some("Card fee"),
            clearing_account_id: Some(clearing),
            ar_account_id: Some(ar),
        })
        .unwrap()
        .unwrap();

        assert_eq!(built.lines.len(), 3);
        assert_eq!(built.lines[0].account_id, clearing);
        assert_eq!(built.lines[0].side, Side::Debit);
        assert_eq!(built.lines[0].amount, Cents(9_680));
        assert_eq!(built.lines[1].account_id, fee_acct);
        assert_eq!(built.lines[1].side, Side::Debit);
        assert_eq!(built.lines[1].amount, Cents(320));
        assert_eq!(built.lines[1].memo, "Card fee");
        assert_eq!(built.lines[2].account_id, ar);
        assert_eq!(built.lines[2].side, Side::Credit);
        assert_eq!(built.lines[2].amount, Cents(10_000));
    }

    #[test]
    fn clearing_payment_with_100_percent_fee_omits_zero_clearing_line() {
        let clearing = Uuid::now_v7();
        let fee_acct = Uuid::now_v7();
        let ar = Uuid::now_v7();

        let built = build_payment_gl_entry(&PaymentGlInput {
            payment_id: Uuid::now_v7(),
            receipt_mode: ReceiptMode::Clearing,
            contact_id: Uuid::now_v7(),
            customer_name: "Acme Corp",
            received_on: d(2026, 7, 10),
            applied_amount: Cents(500),
            fee_cents: Cents(500),
            fee_account_id: Some(fee_acct),
            fee_description: None,
            clearing_account_id: Some(clearing),
            ar_account_id: Some(ar),
        })
        .unwrap()
        .unwrap();

        assert_eq!(built.lines.len(), 2);
        assert_eq!(built.lines[0].account_id, fee_acct);
        assert_eq!(built.lines[0].amount, Cents(500));
        assert_eq!(built.lines[1].account_id, ar);
        assert_eq!(built.lines[1].amount, Cents(500));
    }

    #[test]
    fn application_validation_enforces_status_customer_and_limits() {
        let customer = Uuid::now_v7();
        let other = Uuid::now_v7();
        let inv1 = Uuid::now_v7();
        let inv2 = Uuid::now_v7();
        let empty_set = HashSet::new();

        // Pending payment refused.
        let err = validate_application_batch(
            PaymentStatus::Pending,
            customer,
            Cents(10_000),
            Cents::ZERO,
            &empty_set,
            &[ApplicationTarget {
                invoice_id: inv1,
                amount: Cents(5_000),
                invoice_status: InvoiceStatus::Posted,
                invoice_contact_id: customer,
                invoice_balance_due: Cents(10_000),
            }],
        )
        .unwrap_err();
        assert_eq!(err.code(), "payment_pending");

        // Void payment refused.
        let err = validate_application_batch(
            PaymentStatus::Void,
            customer,
            Cents(10_000),
            Cents::ZERO,
            &empty_set,
            &[ApplicationTarget {
                invoice_id: inv1,
                amount: Cents(5_000),
                invoice_status: InvoiceStatus::Posted,
                invoice_contact_id: customer,
                invoice_balance_due: Cents(10_000),
            }],
        )
        .unwrap_err();
        assert_eq!(err.code(), "payment_void");

        // Draft invoice -> INVOICE_NOT_POSTED.
        let err = validate_application_batch(
            PaymentStatus::Confirmed,
            customer,
            Cents(10_000),
            Cents::ZERO,
            &empty_set,
            &[ApplicationTarget {
                invoice_id: inv1,
                amount: Cents(5_000),
                invoice_status: InvoiceStatus::Draft,
                invoice_contact_id: customer,
                invoice_balance_due: Cents(10_000),
            }],
        )
        .unwrap_err();
        assert_eq!(err.code(), "INVOICE_NOT_POSTED");

        // Mixed customers -> MIXED_CUSTOMERS.
        let err = validate_application_batch(
            PaymentStatus::Confirmed,
            customer,
            Cents(10_000),
            Cents::ZERO,
            &empty_set,
            &[ApplicationTarget {
                invoice_id: inv1,
                amount: Cents(5_000),
                invoice_status: InvoiceStatus::Posted,
                invoice_contact_id: other,
                invoice_balance_due: Cents(10_000),
            }],
        )
        .unwrap_err();
        assert_eq!(err.code(), "MIXED_CUSTOMERS");

        // Over-applied -> OVER_APPLIED.
        let err = validate_application_batch(
            PaymentStatus::Confirmed,
            customer,
            Cents(10_000),
            Cents(4_000),
            &empty_set,
            &[ApplicationTarget {
                invoice_id: inv1,
                amount: Cents(7_000),
                invoice_status: InvoiceStatus::Posted,
                invoice_contact_id: customer,
                invoice_balance_due: Cents(10_000),
            }],
        )
        .unwrap_err();
        assert_eq!(err.code(), "OVER_APPLIED");

        // Exceeds invoice balance -> EXCEEDS_INVOICE_BALANCE.
        let err = validate_application_batch(
            PaymentStatus::Confirmed,
            customer,
            Cents(20_000),
            Cents::ZERO,
            &empty_set,
            &[ApplicationTarget {
                invoice_id: inv1,
                amount: Cents(15_000),
                invoice_status: InvoiceStatus::Posted,
                invoice_contact_id: customer,
                invoice_balance_due: Cents(10_000),
            }],
        )
        .unwrap_err();
        assert_eq!(err.code(), "EXCEEDS_INVOICE_BALANCE");

        // Already applied to same invoice refused.
        let existing = HashSet::from([inv1]);
        let err = validate_application_batch(
            PaymentStatus::Confirmed,
            customer,
            Cents(20_000),
            Cents(5_000),
            &existing,
            &[ApplicationTarget {
                invoice_id: inv1,
                amount: Cents(1_000),
                invoice_status: InvoiceStatus::Posted,
                invoice_contact_id: customer,
                invoice_balance_due: Cents(5_000),
            }],
        )
        .unwrap_err();
        assert_eq!(err.code(), "application_already_exists");

        // Valid split across two invoices.
        let total = validate_application_batch(
            PaymentStatus::Confirmed,
            customer,
            Cents(15_000),
            Cents::ZERO,
            &empty_set,
            &[
                ApplicationTarget {
                    invoice_id: inv1,
                    amount: Cents(8_000),
                    invoice_status: InvoiceStatus::Posted,
                    invoice_contact_id: customer,
                    invoice_balance_due: Cents(10_000),
                },
                ApplicationTarget {
                    invoice_id: inv2,
                    amount: Cents(7_000),
                    invoice_status: InvoiceStatus::Posted,
                    invoice_contact_id: customer,
                    invoice_balance_due: Cents(7_000),
                },
            ],
        )
        .unwrap();
        assert_eq!(total, Cents(15_000));
    }

    #[test]
    fn generic_originated_from_echo_guard_blocks_matching_source_only() {
        assert!(should_emit_webhook_for_source(None, "external_sync"));
        assert!(should_emit_webhook_for_source(Some("visibooks"), "external_sync"));
        assert!(!should_emit_webhook_for_source(Some("external_sync"), "external_sync"));
        assert!(!should_emit_webhook_for_source(Some("External_Sync "), "external_sync"));
    }

    proptest! {
        #[test]
        fn clearing_gl_entry_always_balances_with_positive_lines(
            applied in 1i64..100_000_000,
            fee_frac in 0.0f64..=1.0,
        ) {
            let fee = ((applied as f64) * fee_frac).round() as i64;
            let fee = fee.clamp(0, applied);
            let clearing = Uuid::now_v7();
            let fee_acct = Uuid::now_v7();
            let ar = Uuid::now_v7();

            let built = build_payment_gl_entry(&PaymentGlInput {
                payment_id: Uuid::now_v7(),
                receipt_mode: ReceiptMode::Clearing,
                contact_id: Uuid::now_v7(),
                customer_name: "Test Customer",
                received_on: d(2026, 7, 10),
                applied_amount: Cents(applied),
                fee_cents: Cents(fee),
                fee_account_id: if fee > 0 { Some(fee_acct) } else { None },
                fee_description: None,
                clearing_account_id: Some(clearing),
                ar_account_id: Some(ar),
            })
            .unwrap()
            .unwrap();

            let mut debits = 0i64;
            let mut credits = 0i64;
            for l in &built.lines {
                prop_assert!(l.amount > Cents::ZERO);
                match l.side {
                    Side::Debit => debits += l.amount.0,
                    Side::Credit => credits += l.amount.0,
                }
            }
            prop_assert_eq!(debits, applied);
            prop_assert_eq!(credits, applied);
        }

        #[test]
        fn recomputed_invoice_balances_never_drift_from_total_minus_active(
            total in 0i64..100_000_000,
            paid in 0i64..100_000_000,
            credit in 0i64..100_000_000,
        ) {
            let res = recompute_invoice_balances(
                Cents(total),
                InvoiceStatus::Posted,
                Cents(paid),
                Cents(credit),
            )
            .unwrap();
            prop_assert_eq!(res.amount_paid_cents.0, paid + credit);
            prop_assert_eq!(res.amount_paid_cents.0 + res.balance_due_cents.0, total);
        }

        #[test]
        fn refund_gl_entry_always_balances(
            amount in 1i64..100_000_000,
        ) {
            let ar = Uuid::now_v7();
            let cash = Uuid::now_v7();
            let built = build_refund_gl_entry(&RefundGlInput {
                payment_id: Uuid::now_v7(),
                contact_id: Uuid::now_v7(),
                customer_name: "Refund Customer",
                refund_date: d(2026, 7, 15),
                amount_cents: Cents(amount),
                reason: Some("Returned item"),
                ar_account_id: ar,
                cash_account_id: cash,
            })
            .unwrap();

            let debits: i64 = built.lines.iter().filter(|l| l.side == Side::Debit).map(|l| l.amount.0).sum();
            let credits: i64 = built.lines.iter().filter(|l| l.side == Side::Credit).map(|l| l.amount.0).sum();
            prop_assert_eq!(debits, amount);
            prop_assert_eq!(credits, amount);
            prop_assert_eq!(built.lines.len(), 2);
            prop_assert_eq!(built.lines[0].account_id, ar);
            prop_assert_eq!(built.lines[1].account_id, cash);
        }

        #[test]
        fn refund_and_void_round_trip_restores_status_and_totals(
            payment_amount in 2i64..100_000_000,
            already_frac in 0.0f64..1.0,
            refund_frac in 0.01f64..=1.0,
        ) {
            let already = ((payment_amount as f64) * already_frac).floor() as i64;
            let already = already.clamp(0, payment_amount - 1);
            let remaining = payment_amount - already;
            let refund = (((remaining as f64) * refund_frac).round() as i64).clamp(1, remaining);
            let initial_status = if already == 0 {
                PaymentStatus::Confirmed
            } else {
                PaymentStatus::PartiallyRefunded
            };

            let after = validate_refund_amount(
                initial_status,
                Cents(payment_amount),
                Cents(already),
                Cents(refund),
            )
            .unwrap();
            prop_assert_eq!(after.new_refunded_cents.0, already + refund);
            prop_assert_eq!(after.remaining_refundable_cents.0, payment_amount - already - refund);

            let (restored_refunded, restored_status) = status_after_refund_void(
                Cents(payment_amount),
                after.new_refunded_cents,
                Cents(refund),
            )
            .unwrap();
            prop_assert_eq!(restored_refunded.0, already);
            prop_assert_eq!(restored_status, initial_status);
        }

        #[test]
        fn plan_refund_unapplications_consumes_newest_first_up_to_amount(
            amounts in proptest::collection::vec(1i64..100_000, 0..8),
            refund_amount in 1i64..500_000,
        ) {
            let base = chrono::TimeZone::with_ymd_and_hms(&Utc, 2026, 7, 1, 0, 0, 0).unwrap();
            let apps: Vec<RefundableApplication> = amounts
                .iter()
                .enumerate()
                .map(|(idx, &amt)| RefundableApplication {
                    id: Uuid::now_v7(),
                    invoice_id: Uuid::now_v7(),
                    amount_cents: Cents(amt),
                    applied_on: d(2026, 7, 1),
                    created_at: base + chrono::Duration::seconds(idx as i64),
                })
                .collect();

            let plan = plan_refund_unapplications(&apps, Cents(refund_amount)).unwrap();
            let total_apps: i64 = amounts.iter().sum();
            let total_unapplied: i64 = plan.iter().map(|p| p.unapply_cents.0).sum();
            prop_assert_eq!(total_unapplied, refund_amount.min(total_apps));

            for item in &plan {
                prop_assert!(item.unapply_cents > Cents::ZERO);
                prop_assert_eq!(
                    item.unapply_cents.0 + item.remainder_cents.map(|c| c.0).unwrap_or(0),
                    item.original_amount_cents.0
                );
            }
            // At most the last planned item has a remainder.
            if plan.len() > 1 {
                for item in &plan[..plan.len() - 1] {
                    prop_assert!(item.remainder_cents.is_none());
                }
            }
        }
    }

    #[test]
    fn refund_validation_and_newest_first_planning() {
        // Void and pending payments refused.
        assert_eq!(
            validate_refund_amount(PaymentStatus::Void, Cents(10_000), Cents::ZERO, Cents(1_000))
                .unwrap_err()
                .code(),
            "payment_void"
        );
        assert_eq!(
            validate_refund_amount(PaymentStatus::Pending, Cents(10_000), Cents::ZERO, Cents(1_000))
                .unwrap_err()
                .code(),
            "payment_pending"
        );
        // Zero and over-refundable refused.
        assert_eq!(
            validate_refund_amount(PaymentStatus::Confirmed, Cents(10_000), Cents::ZERO, Cents::ZERO)
                .unwrap_err()
                .code(),
            "invalid_amount"
        );
        assert_eq!(
            validate_refund_amount(
                PaymentStatus::PartiallyRefunded,
                Cents(10_000),
                Cents(6_000),
                Cents(4_001)
            )
            .unwrap_err()
            .code(),
            "exceeds_refundable"
        );
        // Partial then full transitions.
        let part = validate_refund_amount(PaymentStatus::Confirmed, Cents(10_000), Cents::ZERO, Cents(4_000)).unwrap();
        assert_eq!(part.new_status, PaymentStatus::PartiallyRefunded);
        assert_eq!(part.new_refunded_cents, Cents(4_000));
        assert_eq!(part.remaining_refundable_cents, Cents(6_000));

        let full =
            validate_refund_amount(part.new_status, Cents(10_000), part.new_refunded_cents, Cents(6_000)).unwrap();
        assert_eq!(full.new_status, PaymentStatus::Refunded);
        assert_eq!(full.new_refunded_cents, Cents(10_000));
        assert_eq!(full.remaining_refundable_cents, Cents::ZERO);

        // Newest-first unapplication ordering.
        let t1 = chrono::TimeZone::with_ymd_and_hms(&Utc, 2026, 7, 1, 10, 0, 0).unwrap();
        let t2 = chrono::TimeZone::with_ymd_and_hms(&Utc, 2026, 7, 2, 10, 0, 0).unwrap();
        let older_inv = Uuid::now_v7();
        let newer_inv = Uuid::now_v7();
        let apps = vec![
            RefundableApplication {
                id: Uuid::now_v7(),
                invoice_id: older_inv,
                amount_cents: Cents(6_000),
                applied_on: d(2026, 7, 1),
                created_at: t1,
            },
            RefundableApplication {
                id: Uuid::now_v7(),
                invoice_id: newer_inv,
                amount_cents: Cents(4_000),
                applied_on: d(2026, 7, 2),
                created_at: t2,
            },
        ];

        let plan = plan_refund_unapplications(&apps, Cents(7_000)).unwrap();
        assert_eq!(plan.len(), 2);
        assert_eq!(plan[0].invoice_id, newer_inv);
        assert_eq!(plan[0].unapply_cents, Cents(4_000));
        assert_eq!(plan[0].remainder_cents, None);
        assert_eq!(plan[1].invoice_id, older_inv);
        assert_eq!(plan[1].unapply_cents, Cents(3_000));
        assert_eq!(plan[1].remainder_cents, Some(Cents(3_000)));
    }

    #[test]
    fn split_payment_validation_enforces_gross_eq_net_plus_fee_and_fee_account() {
        let fee_acct = Some(Uuid::now_v7());
        assert_eq!(
            validate_split_payment(Cents(9_700), Cents(10_000), Cents(300), fee_acct),
            Ok(())
        );
        assert_eq!(
            validate_split_payment(Cents(10_000), Cents(10_000), Cents::ZERO, None),
            Ok(())
        );
        assert_eq!(
            validate_split_payment(Cents(9_700), Cents(10_000), Cents(300), None),
            Err(SplitPaymentValidationError::MissingFeeAccount)
        );
        assert_eq!(
            validate_split_payment(Cents(9_600), Cents(10_000), Cents(300), fee_acct),
            Err(SplitPaymentValidationError::GrossMismatch {
                gross: 10_000,
                net: 9_600,
                fee: 300,
            })
        );
        assert_eq!(
            validate_split_payment(Cents::ZERO, Cents(300), Cents(300), fee_acct),
            Err(SplitPaymentValidationError::NonPositiveNet)
        );
        assert_eq!(
            validate_split_payment(Cents(10_000), Cents(9_900), Cents(-100), fee_acct),
            Err(SplitPaymentValidationError::NegativeFee)
        );
    }

    proptest! {
        #[test]
        fn split_payment_accepts_iff_positive_net_nonneg_fee_exact_sum_and_fee_account_when_fee_positive(
            net in -1_000i64..1_000_000i64,
            fee in -1_000i64..100_000i64,
            delta in -5i64..=5i64,
            has_fee_account in any::<bool>(),
        ) {
            let gross = net.saturating_add(fee).saturating_add(delta);
            let fee_acct = has_fee_account.then(Uuid::now_v7);
            let res = validate_split_payment(Cents(net), Cents(gross), Cents(fee), fee_acct);
            let should_ok = net > 0
                && gross > 0
                && fee >= 0
                && net.checked_add(fee) == Some(gross)
                && (fee == 0 || has_fee_account);
            prop_assert_eq!(res.is_ok(), should_ok);
        }
    }
}

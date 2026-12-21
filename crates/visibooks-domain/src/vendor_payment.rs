//! Pure vendor payment rules: enums, validation, clearing GL entry builder
//! (#89), bill application limit checks, bill payment balance/status
//! recomputation (including the pending-payment confirmation rule), and
//! compact event/webhook payload formatting.
//!
//! No I/O, no clock, no database.

use std::collections::HashSet;
use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use thiserror::Error;
use uuid::Uuid;

use crate::Cents;
use crate::account::{AccountSubType, ParseEnumError};
use crate::bill::BillStatus;
use crate::ledger::Side;

pub const DEFAULT_CURRENCY: &str = "USD";
pub const END_REASON_VENDOR_PAYMENT_VOIDED: &str = "vendor_payment_voided";
pub const END_REASON_UNAPPLIED: &str = "unapplied";

pub const MAX_REFERENCE_CHARS: usize = 200;
pub const MAX_NOTES_CHARS: usize = 10_000;
pub const MAX_ORIGINATED_FROM_CHARS: usize = 100;
pub const MAX_EXTERNAL_CHARS: usize = 200;
pub const MAX_REASON_CHARS: usize = 200;
pub const MAX_GL_ERROR_CHARS: usize = 1_000;

/// How the company paid the vendor.
///
/// Legacy Rails `webhook` (6) and `credit` (7) are import artifacts only and
/// map to `Other` during `import-rails`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VendorPaymentMethod {
    Cash,
    Check,
    Ach,
    Wire,
    Card,
    #[default]
    Other,
}

impl VendorPaymentMethod {
    pub const fn as_str(self) -> &'static str {
        match self {
            VendorPaymentMethod::Cash => "cash",
            VendorPaymentMethod::Check => "check",
            VendorPaymentMethod::Ach => "ach",
            VendorPaymentMethod::Wire => "wire",
            VendorPaymentMethod::Card => "card",
            VendorPaymentMethod::Other => "other",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "cash" => VendorPaymentMethod::Cash,
            "check" => VendorPaymentMethod::Check,
            "ach" => VendorPaymentMethod::Ach,
            "wire" => VendorPaymentMethod::Wire,
            "card" => VendorPaymentMethod::Card,
            "other" => VendorPaymentMethod::Other,
            _ => return None,
        })
    }

    /// Maps the legacy Rails `books_vendor_payments.method` integer enum:
    /// `0 = cash`, `1 = check`, `2 = ach`, `3 = wire`, `4 = card`, `5 = other`,
    /// `6 = webhook` (import-only -> `Other`), `7 = credit` (import-only -> `Other`).
    ///
    /// Returns `(mapped_method, legacy_name_if_mapped)`.
    pub fn from_rails_enum(raw: i32) -> Option<(Self, Option<&'static str>)> {
        Some(match raw {
            0 => (VendorPaymentMethod::Cash, None),
            1 => (VendorPaymentMethod::Check, None),
            2 => (VendorPaymentMethod::Ach, None),
            3 => (VendorPaymentMethod::Wire, None),
            4 => (VendorPaymentMethod::Card, None),
            5 => (VendorPaymentMethod::Other, None),
            6 => (VendorPaymentMethod::Other, Some("webhook")),
            7 => (VendorPaymentMethod::Other, Some("credit")),
            _ => return None,
        })
    }
}

impl fmt::Display for VendorPaymentMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for VendorPaymentMethod {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "vendor_payment_method",
            value: s.to_owned(),
        })
    }
}

/// Lifecycle state of a vendor payment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VendorPaymentStatus {
    Pending,
    #[default]
    Confirmed,
    Void,
}

impl VendorPaymentStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            VendorPaymentStatus::Pending => "pending",
            VendorPaymentStatus::Confirmed => "confirmed",
            VendorPaymentStatus::Void => "void",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "pending" => VendorPaymentStatus::Pending,
            "confirmed" => VendorPaymentStatus::Confirmed,
            "void" => VendorPaymentStatus::Void,
            _ => return None,
        })
    }

    /// Maps legacy Rails `books_vendor_payments.status` integer values
    /// (`0 = pending`, `1 = confirmed`, `2 = void`).
    pub fn from_rails_enum(raw: i32) -> Option<Self> {
        Some(match raw {
            0 => VendorPaymentStatus::Pending,
            1 => VendorPaymentStatus::Confirmed,
            2 => VendorPaymentStatus::Void,
            _ => return None,
        })
    }

    /// Both pending (e.g. payment queued/in-flight) and confirmed vendor
    /// payments may be applied to bills; void payments cannot.
    pub const fn can_apply(self) -> bool {
        matches!(self, VendorPaymentStatus::Pending | VendorPaymentStatus::Confirmed)
    }

    pub const fn can_confirm(self) -> bool {
        matches!(self, VendorPaymentStatus::Pending)
    }

    pub const fn can_void(self) -> bool {
        matches!(self, VendorPaymentStatus::Pending | VendorPaymentStatus::Confirmed)
    }
}

impl fmt::Display for VendorPaymentStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for VendorPaymentStatus {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "vendor_payment_status",
            value: s.to_owned(),
        })
    }
}

/// Derived payment progress status for a posted vendor bill.
///
/// VisiBooks collapses `bills.status` to `draft | posted | void` (#86); this
/// derived status expresses payment progress and preserves Rails' pending-
/// payment rule: a bill fully covered by a still-`pending` vendor payment
/// stays `approved` (`payment_queued = true`) rather than `closed` until that
/// payment is confirmed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BillPaymentStatus {
    /// Posted bill with nothing applied (`amount_paid_cents == 0`, `balance_due_cents > 0`).
    Unpaid,
    /// Posted bill with some amount applied and a remaining positive balance.
    PartiallyPaid,
    /// Posted bill whose balance is zero, but at least one active application
    /// belongs to a still-`pending` vendor payment (stays open/approved until
    /// confirmed, matching Rails `RecalculateTotals#awaiting_payment_confirmation?`).
    Approved,
    /// Posted bill whose balance is zero and all active vendor payments are confirmed.
    Closed,
}

impl BillPaymentStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            BillPaymentStatus::Unpaid => "unpaid",
            BillPaymentStatus::PartiallyPaid => "partially_paid",
            BillPaymentStatus::Approved => "approved",
            BillPaymentStatus::Closed => "closed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "unpaid" => BillPaymentStatus::Unpaid,
            "partially_paid" => BillPaymentStatus::PartiallyPaid,
            "approved" => BillPaymentStatus::Approved,
            "closed" => BillPaymentStatus::Closed,
            _ => return None,
        })
    }
}

impl fmt::Display for BillPaymentStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for BillPaymentStatus {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "bill_payment_status",
            value: s.to_owned(),
        })
    }
}

// ── Field validation & normalization ──────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum VendorPaymentValidationError {
    #[error("amount_cents must be greater than zero")]
    NonPositiveAmount,
    #[error("currency must be a 3-letter ISO code")]
    InvalidCurrency,
    #[error("{field} cannot exceed {max} characters")]
    TextTooLong { field: &'static str, max: usize },
    #[error("monetary calculation overflow")]
    Overflow,
}

pub fn validate_amount(amount: Cents) -> Result<Cents, VendorPaymentValidationError> {
    if amount <= Cents::ZERO {
        return Err(VendorPaymentValidationError::NonPositiveAmount);
    }
    Ok(amount)
}

pub fn normalize_currency(raw: Option<&str>) -> Result<String, VendorPaymentValidationError> {
    let trimmed = match raw {
        Some(s) => s.trim(),
        None => return Ok(DEFAULT_CURRENCY.to_owned()),
    };
    if trimmed.is_empty() {
        return Ok(DEFAULT_CURRENCY.to_owned());
    }
    if trimmed.len() != 3 || !trimmed.bytes().all(|b| b.is_ascii_alphabetic()) {
        return Err(VendorPaymentValidationError::InvalidCurrency);
    }
    Ok(trimmed.to_ascii_uppercase())
}

pub fn normalize_optional_text(
    raw: Option<&str>,
    field: &'static str,
    max_chars: usize,
) -> Result<Option<String>, VendorPaymentValidationError> {
    let Some(s) = raw else {
        return Ok(None);
    };
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > max_chars {
        return Err(VendorPaymentValidationError::TextTooLong { field, max: max_chars });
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

/// Computes remaining unapplied amount on a vendor payment (`amount_cents - active_applied`).
pub fn unapplied_cents(payment_amount: Cents, active_applied: Cents) -> Cents {
    Cents(payment_amount.0.saturating_sub(active_applied.0))
}

// ── Single pure rule for a vendor payment's clearing GL entry (#89) ───────────

#[derive(Debug, Clone)]
pub struct VendorPaymentGlInput<'a> {
    pub vendor_payment_id: Uuid,
    pub contact_id: Uuid,
    pub vendor_name: &'a str,
    pub paid_on: NaiveDate,
    pub applied_amount: Cents,
    pub ap_account_id: Option<Uuid>,
    pub clearing_account_id: Option<Uuid>,
    pub clearing_account_sub_type: Option<AccountSubType>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VendorPaymentGlLine {
    pub account_id: Uuid,
    pub side: Side,
    pub amount: Cents,
    pub memo: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltVendorPaymentGlEntry {
    pub entry_date: NaiveDate,
    pub memo: String,
    pub contact_id: Uuid,
    pub lines: Vec<VendorPaymentGlLine>,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum VendorPaymentGlError {
    #[error("No accounts payable account")]
    MissingApAccount,
    #[error("no payment clearing account configured")]
    MissingClearingAccount,
    #[error("vendor payment GL posting must credit the payment clearing account, never a bank account")]
    ClearingAccountIsBank,
}

impl VendorPaymentGlError {
    pub const fn code(&self) -> &'static str {
        match self {
            VendorPaymentGlError::MissingApAccount => "ap_account_missing",
            VendorPaymentGlError::MissingClearingAccount => "clearing_account_missing",
            VendorPaymentGlError::ClearingAccountIsBank => "clearing_account_is_bank",
        }
    }
}

/// Pure rule building the vendor payment clearing GL entry (#89):
/// - Skipped (`Ok(None)`) when `applied_amount <= 0`.
/// - Refuses if no Accounts Payable account is configured/present.
/// - Refuses if no payment clearing account is configured/present, or if the
///   resolved clearing account is a bank account (`sub_type == Bank`).
/// - Posts a balanced 2-line entry dated `paid_on`:
///   - `Dr ap_account_id` for `applied_amount`
///   - `Cr clearing_account_id` for `applied_amount`
pub fn build_vendor_payment_gl_entry(
    input: &VendorPaymentGlInput<'_>,
) -> Result<Option<BuiltVendorPaymentGlEntry>, VendorPaymentGlError> {
    if input.applied_amount <= Cents::ZERO {
        return Ok(None);
    }

    let ap_account_id = input.ap_account_id.ok_or(VendorPaymentGlError::MissingApAccount)?;
    let clearing_account_id = input
        .clearing_account_id
        .ok_or(VendorPaymentGlError::MissingClearingAccount)?;

    if input.clearing_account_sub_type == Some(AccountSubType::Bank) {
        return Err(VendorPaymentGlError::ClearingAccountIsBank);
    }

    let lines = vec![
        VendorPaymentGlLine {
            account_id: ap_account_id,
            side: Side::Debit,
            amount: input.applied_amount,
            memo: format!("Vendor payment {}", input.vendor_payment_id),
        },
        VendorPaymentGlLine {
            account_id: clearing_account_id,
            side: Side::Credit,
            amount: input.applied_amount,
            memo: "Applied to bills".to_owned(),
        },
    ];

    let vendor = input.vendor_name.trim();
    let memo = if vendor.is_empty() {
        "Vendor payment".to_owned()
    } else {
        format!("Vendor payment — {vendor}")
    };

    Ok(Some(BuiltVendorPaymentGlEntry {
        entry_date: input.paid_on,
        memo,
        contact_id: input.contact_id,
        lines,
    }))
}

// ── Bill application validation & bill payment state recomputation ────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BillApplicationTarget {
    pub bill_id: Uuid,
    pub amount: Cents,
    pub bill_status: BillStatus,
    pub bill_contact_id: Uuid,
    pub bill_total_cents: Cents,
    pub active_payment_applied_cents: Cents,
    pub active_debit_applied_cents: Cents,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum BillApplicationError {
    #[error("vendor payment is void and cannot be applied")]
    PaymentVoid,
    #[error("at least one bill application is required")]
    NoApplications,
    #[error("duplicate bill {bill_id} in application list")]
    DuplicateBill { bill_id: Uuid },
    #[error("vendor payment already has an active application to bill {bill_id}")]
    AlreadyAppliedToBill { bill_id: Uuid },
    #[error("application amount must be greater than zero")]
    NonPositiveAmount,
    #[error("bill {bill_id} is voided")]
    BillVoid { bill_id: Uuid },
    #[error("bill {bill_id} is not in a payable state (status: {status})")]
    BillNotPayable { bill_id: Uuid, status: BillStatus },
    #[error("bill {bill_id} belongs to a different vendor")]
    DifferentVendor { bill_id: Uuid },
    #[error(
        "vendor payment is in {payment_currency} but bill {bill_id} is in {bill_currency}; apply it only to bills in the same currency"
    )]
    CurrencyMismatch {
        bill_id: Uuid,
        payment_currency: String,
        bill_currency: String,
    },
    #[error("applications total {requested_total} exceeds vendor payment amount {payment_amount}")]
    ExceedsPaymentAmount {
        requested_total: Cents,
        payment_amount: Cents,
    },
    #[error("application of {amount} exceeds bill {bill_id} remaining balance of {remaining_balance}")]
    ExceedsBillBalance {
        bill_id: Uuid,
        amount: Cents,
        remaining_balance: Cents,
    },
    #[error("monetary calculation overflow")]
    Overflow,
}

impl BillApplicationError {
    pub const fn code(&self) -> &'static str {
        match self {
            BillApplicationError::PaymentVoid => "vendor_payment_void",
            BillApplicationError::NoApplications => "no_applications",
            BillApplicationError::DuplicateBill { .. } => "duplicate_bill",
            BillApplicationError::AlreadyAppliedToBill { .. } => "application_already_exists",
            BillApplicationError::NonPositiveAmount => "invalid_amount",
            BillApplicationError::BillVoid { .. } => "bill_void",
            BillApplicationError::BillNotPayable { .. } => "bill_not_payable",
            BillApplicationError::DifferentVendor { .. } => "different_vendor",
            BillApplicationError::CurrencyMismatch { .. } => "currency_mismatch",
            BillApplicationError::ExceedsPaymentAmount { .. } => "exceeds_payment_amount",
            BillApplicationError::ExceedsBillBalance { .. } => "exceeds_bill_balance",
            BillApplicationError::Overflow => "amount_overflow",
        }
    }
}

/// Single payable-bill rule shared by vendor payments and vendor debit notes.
///
/// A bill can receive a payment or debit-note application iff:
/// - `amount > 0`,
/// - its status is `Posted` (which in VisiBooks covers Rails `posted`,
///   `matched`, `approved`, and `partially_paid`; `Draft` and `Void` are refused),
/// - it belongs to `expected_contact_id`, and
/// - `active_payment_applied_cents + active_debit_applied_cents + amount <= bill_total_cents`.
pub fn ensure_bill_payable_for_application(
    t: &BillApplicationTarget,
    expected_contact_id: Uuid,
) -> Result<(), BillApplicationError> {
    if t.amount <= Cents::ZERO {
        return Err(BillApplicationError::NonPositiveAmount);
    }
    match t.bill_status {
        BillStatus::Void => return Err(BillApplicationError::BillVoid { bill_id: t.bill_id }),
        BillStatus::Draft => {
            return Err(BillApplicationError::BillNotPayable {
                bill_id: t.bill_id,
                status: t.bill_status,
            });
        }
        BillStatus::Posted => {}
    }
    if t.bill_contact_id != expected_contact_id {
        return Err(BillApplicationError::DifferentVendor { bill_id: t.bill_id });
    }
    let already_settled = t
        .active_payment_applied_cents
        .checked_add(t.active_debit_applied_cents)
        .ok_or(BillApplicationError::Overflow)?;
    let projected = already_settled
        .checked_add(t.amount)
        .ok_or(BillApplicationError::Overflow)?;
    if projected > t.bill_total_cents {
        let remaining = Cents(t.bill_total_cents.0.saturating_sub(already_settled.0));
        return Err(BillApplicationError::ExceedsBillBalance {
            bill_id: t.bill_id,
            amount: t.amount,
            remaining_balance: remaining,
        });
    }
    Ok(())
}

/// Ensures a vendor payment and target bill share the same 3-letter ISO
/// currency (case-insensitive). Amounts are cents of one currency and are
/// never silently cross-applied across currencies.
pub fn ensure_bill_currency_matches(
    payment_currency: &str,
    bill_id: Uuid,
    bill_currency: &str,
) -> Result<(), BillApplicationError> {
    if !payment_currency.eq_ignore_ascii_case(bill_currency) {
        return Err(BillApplicationError::CurrencyMismatch {
            bill_id,
            payment_currency: payment_currency.to_ascii_uppercase(),
            bill_currency: bill_currency.to_ascii_uppercase(),
        });
    }
    Ok(())
}

/// Validates a batch of bill applications against payment status, bill payable
/// state, vendor identity, active-application uniqueness, payment headroom, and
/// each bill's remaining balance (accounting for both existing active bill
/// applications and any debit-note credits).
///
/// Returns the total `Cents` being applied in this batch on success.
pub fn validate_bill_application_batch(
    payment_status: VendorPaymentStatus,
    payment_contact_id: Uuid,
    payment_amount: Cents,
    already_applied_on_payment: Cents,
    existing_active_bill_ids: &HashSet<Uuid>,
    targets: &[BillApplicationTarget],
) -> Result<Cents, BillApplicationError> {
    if !payment_status.can_apply() {
        return Err(BillApplicationError::PaymentVoid);
    }

    if targets.is_empty() {
        return Err(BillApplicationError::NoApplications);
    }

    let mut seen_bills = HashSet::with_capacity(targets.len());
    let mut batch_total = Cents::ZERO;

    for t in targets {
        if !seen_bills.insert(t.bill_id) {
            return Err(BillApplicationError::DuplicateBill { bill_id: t.bill_id });
        }
        if existing_active_bill_ids.contains(&t.bill_id) {
            return Err(BillApplicationError::AlreadyAppliedToBill { bill_id: t.bill_id });
        }
        if t.amount <= Cents::ZERO {
            return Err(BillApplicationError::NonPositiveAmount);
        }
        match t.bill_status {
            BillStatus::Void => return Err(BillApplicationError::BillVoid { bill_id: t.bill_id }),
            BillStatus::Draft => {
                return Err(BillApplicationError::BillNotPayable {
                    bill_id: t.bill_id,
                    status: t.bill_status,
                });
            }
            BillStatus::Posted => {}
        }
        if t.bill_contact_id != payment_contact_id {
            return Err(BillApplicationError::DifferentVendor { bill_id: t.bill_id });
        }
        batch_total = batch_total
            .checked_add(t.amount)
            .ok_or(BillApplicationError::Overflow)?;
    }

    let new_applied_total = already_applied_on_payment
        .checked_add(batch_total)
        .ok_or(BillApplicationError::Overflow)?;
    if new_applied_total > payment_amount {
        return Err(BillApplicationError::ExceedsPaymentAmount {
            requested_total: new_applied_total,
            payment_amount,
        });
    }

    for t in targets {
        ensure_bill_payable_for_application(t, payment_contact_id)?;
    }

    Ok(batch_total)
}

/// Recomputed payment-side balances and derived payment status for a bill.
/// Document totals (`subtotal_cents`, `tax_cents`, `total_cents`) are never
/// recomputed or modified here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecomputedBillPaymentState {
    pub amount_paid_cents: Cents,
    pub balance_due_cents: Cents,
    pub payment_queued: bool,
    pub payment_status: Option<BillPaymentStatus>,
}

/// Derives the payment-progress status for a bill from its accounting status,
/// active paid/remaining amounts, and whether any active application belongs
/// to a still-`pending` vendor payment.
pub fn derive_bill_payment_status(
    bill_status: BillStatus,
    amount_paid_cents: Cents,
    balance_due_cents: Cents,
    has_pending_payment: bool,
) -> Option<BillPaymentStatus> {
    match bill_status {
        BillStatus::Draft | BillStatus::Void => None,
        BillStatus::Posted => {
            if balance_due_cents <= Cents::ZERO && has_pending_payment {
                Some(BillPaymentStatus::Approved)
            } else if balance_due_cents <= Cents::ZERO {
                Some(BillPaymentStatus::Closed)
            } else if amount_paid_cents > Cents::ZERO {
                Some(BillPaymentStatus::PartiallyPaid)
            } else {
                Some(BillPaymentStatus::Unpaid)
            }
        }
    }
}

/// Recomputes a bill's `amount_paid_cents`, `balance_due_cents`,
/// `payment_queued`, and `payment_status` strictly from its stored
/// `total_cents`, its active applications, and whether any active vendor
/// payment application is still `pending`.
pub fn recompute_bill_payment_state(
    bill_total_cents: Cents,
    bill_status: BillStatus,
    active_payment_applied_cents: Cents,
    active_debit_applied_cents: Cents,
    has_pending_payment: bool,
) -> Result<RecomputedBillPaymentState, VendorPaymentValidationError> {
    if active_payment_applied_cents < Cents::ZERO || active_debit_applied_cents < Cents::ZERO {
        return Err(VendorPaymentValidationError::NonPositiveAmount);
    }
    let amount_paid_cents = active_payment_applied_cents
        .checked_add(active_debit_applied_cents)
        .ok_or(VendorPaymentValidationError::Overflow)?;
    let balance_due_cents = if bill_status == BillStatus::Void {
        Cents::ZERO
    } else {
        bill_total_cents
            .checked_sub(amount_paid_cents)
            .ok_or(VendorPaymentValidationError::Overflow)?
    };
    let payment_queued = bill_status == BillStatus::Posted && has_pending_payment;
    let payment_status =
        derive_bill_payment_status(bill_status, amount_paid_cents, balance_due_cents, has_pending_payment);

    Ok(RecomputedBillPaymentState {
        amount_paid_cents,
        balance_due_cents,
        payment_queued,
        payment_status,
    })
}

// ── Event & webhook payload helpers ───────────────────────────────────────────

/// Builds the compacted `bill.paid` payload (omitting `null` optional fields
/// such as `external_id` and `external_source`, and carrying both unambiguous
/// calendar date `paid_on` and instant `paid_at`).
///
/// Matches legacy Rails `VendorPayments::Apply` (`zero_amount_and_null_external_id_spec.rb`
/// and `webhook_paid_at_spec.rb`): an explicit `null` `external_id` collides
/// downstream dedupe keys, and a timestamp alone shifts west of UTC.
#[allow(clippy::too_many_arguments)]
pub fn build_bill_paid_payload(
    bill_id: Uuid,
    bill_number: Option<&str>,
    vendor_invoice_number: Option<&str>,
    external_id: Option<&str>,
    external_source: Option<&str>,
    total_cents: Cents,
    contact_id: Uuid,
    paid_at: DateTime<Utc>,
) -> Value {
    let mut map = Map::new();
    map.insert("bill_id".to_owned(), json!(bill_id));
    if let Some(bn) = bill_number {
        map.insert("bill_number".to_owned(), json!(bn));
    }
    if let Some(vin) = vendor_invoice_number {
        map.insert("vendor_invoice_number".to_owned(), json!(vin));
    }
    if let Some(eid) = external_id {
        map.insert("external_id".to_owned(), json!(eid));
    }
    if let Some(esrc) = external_source {
        map.insert("external_source".to_owned(), json!(esrc));
    }
    map.insert("total_cents".to_owned(), json!(total_cents));
    map.insert("contact_id".to_owned(), json!(contact_id));
    map.insert("paid_on".to_owned(), json!(paid_at.date_naive().to_string()));
    map.insert("paid_at".to_owned(), json!(paid_at.to_rfc3339()));
    Value::Object(map)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use proptest::prelude::*;

    fn id(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    #[test]
    fn method_round_trips_and_maps_legacy_rails_enums() {
        for (s, expected) in [
            ("cash", VendorPaymentMethod::Cash),
            ("check", VendorPaymentMethod::Check),
            ("ach", VendorPaymentMethod::Ach),
            ("wire", VendorPaymentMethod::Wire),
            ("card", VendorPaymentMethod::Card),
            ("other", VendorPaymentMethod::Other),
        ] {
            assert_eq!(VendorPaymentMethod::parse(s), Some(expected));
            assert_eq!(s.parse::<VendorPaymentMethod>().unwrap(), expected);
            assert_eq!(expected.to_string(), s);
        }
        // Legacy webhook and credit are NOT live methods.
        assert_eq!(VendorPaymentMethod::parse("webhook"), None);
        assert_eq!(VendorPaymentMethod::parse("credit"), None);

        // On import, Rails 6 (webhook) and 7 (credit) map to Other with a legacy label.
        assert_eq!(
            VendorPaymentMethod::from_rails_enum(6),
            Some((VendorPaymentMethod::Other, Some("webhook")))
        );
        assert_eq!(
            VendorPaymentMethod::from_rails_enum(7),
            Some((VendorPaymentMethod::Other, Some("credit")))
        );
        assert_eq!(VendorPaymentMethod::from_rails_enum(8), None);
    }

    #[test]
    fn status_capabilities() {
        assert!(VendorPaymentStatus::Pending.can_apply());
        assert!(VendorPaymentStatus::Confirmed.can_apply());
        assert!(!VendorPaymentStatus::Void.can_apply());

        assert!(VendorPaymentStatus::Pending.can_confirm());
        assert!(!VendorPaymentStatus::Confirmed.can_confirm());
        assert!(!VendorPaymentStatus::Void.can_confirm());

        assert!(VendorPaymentStatus::Pending.can_void());
        assert!(VendorPaymentStatus::Confirmed.can_void());
        assert!(!VendorPaymentStatus::Void.can_void());
    }

    #[test]
    fn build_gl_entry_debits_ap_and_credits_clearing() {
        let vp_id = id(1);
        let contact = id(2);
        let ap = id(10);
        let clearing = id(11);
        let paid_on = NaiveDate::from_ymd_opt(2026, 3, 20).unwrap();

        let entry = build_vendor_payment_gl_entry(&VendorPaymentGlInput {
            vendor_payment_id: vp_id,
            contact_id: contact,
            vendor_name: "Acme Hauling",
            paid_on,
            applied_amount: Cents(40_000),
            ap_account_id: Some(ap),
            clearing_account_id: Some(clearing),
            clearing_account_sub_type: Some(AccountSubType::Cash),
        })
        .unwrap()
        .expect("entry built");

        assert_eq!(entry.entry_date, paid_on);
        assert_eq!(entry.contact_id, contact);
        assert_eq!(entry.memo, "Vendor payment — Acme Hauling");
        assert_eq!(entry.lines.len(), 2);
        assert_eq!(entry.lines[0].account_id, ap);
        assert_eq!(entry.lines[0].side, Side::Debit);
        assert_eq!(entry.lines[0].amount, Cents(40_000));
        assert_eq!(entry.lines[1].account_id, clearing);
        assert_eq!(entry.lines[1].side, Side::Credit);
        assert_eq!(entry.lines[1].amount, Cents(40_000));
    }

    #[test]
    fn build_gl_entry_refuses_missing_ap_clearing_or_bank_account() {
        let base = VendorPaymentGlInput {
            vendor_payment_id: id(1),
            contact_id: id(2),
            vendor_name: "Vendor",
            paid_on: NaiveDate::from_ymd_opt(2026, 3, 20).unwrap(),
            applied_amount: Cents(10_000),
            ap_account_id: Some(id(10)),
            clearing_account_id: Some(id(11)),
            clearing_account_sub_type: Some(AccountSubType::Cash),
        };

        // Zero amount skips.
        let mut zero = base.clone();
        zero.applied_amount = Cents::ZERO;
        assert_eq!(build_vendor_payment_gl_entry(&zero).unwrap(), None);

        // Missing AP.
        let mut no_ap = base.clone();
        no_ap.ap_account_id = None;
        let err = build_vendor_payment_gl_entry(&no_ap).unwrap_err();
        assert_eq!(err.code(), "ap_account_missing");
        assert_eq!(err.to_string(), "No accounts payable account");

        // Missing clearing.
        let mut no_clearing = base.clone();
        no_clearing.clearing_account_id = None;
        let err = build_vendor_payment_gl_entry(&no_clearing).unwrap_err();
        assert_eq!(err.code(), "clearing_account_missing");

        // Bank account refused (never credit a bank account).
        let mut bank = base;
        bank.clearing_account_sub_type = Some(AccountSubType::Bank);
        let err = build_vendor_payment_gl_entry(&bank).unwrap_err();
        assert_eq!(err.code(), "clearing_account_is_bank");
    }

    #[test]
    fn pending_payment_keeps_bill_approved_until_confirmed() {
        // Fully covered by a pending vendor payment -> stays approved with payment_queued = true.
        let pending_full =
            recompute_bill_payment_state(Cents(50_000), BillStatus::Posted, Cents(50_000), Cents::ZERO, true).unwrap();
        assert_eq!(pending_full.amount_paid_cents, Cents(50_000));
        assert_eq!(pending_full.balance_due_cents, Cents::ZERO);
        assert!(pending_full.payment_queued);
        assert_eq!(pending_full.payment_status, Some(BillPaymentStatus::Approved));

        // Once confirmed (has_pending_payment = false) -> transitions to closed.
        let confirmed_full =
            recompute_bill_payment_state(Cents(50_000), BillStatus::Posted, Cents(50_000), Cents::ZERO, false).unwrap();
        assert_eq!(confirmed_full.amount_paid_cents, Cents(50_000));
        assert_eq!(confirmed_full.balance_due_cents, Cents::ZERO);
        assert!(!confirmed_full.payment_queued);
        assert_eq!(confirmed_full.payment_status, Some(BillPaymentStatus::Closed));

        // Partially paid -> partially_paid.
        let partial =
            recompute_bill_payment_state(Cents(50_000), BillStatus::Posted, Cents(20_000), Cents::ZERO, false).unwrap();
        assert_eq!(partial.balance_due_cents, Cents(30_000));
        assert!(!partial.payment_queued);
        assert_eq!(partial.payment_status, Some(BillPaymentStatus::PartiallyPaid));

        // Payments removed -> back to unpaid.
        let unpaid =
            recompute_bill_payment_state(Cents(50_000), BillStatus::Posted, Cents::ZERO, Cents::ZERO, false).unwrap();
        assert_eq!(unpaid.amount_paid_cents, Cents::ZERO);
        assert_eq!(unpaid.balance_due_cents, Cents(50_000));
        assert!(!unpaid.payment_queued);
        assert_eq!(unpaid.payment_status, Some(BillPaymentStatus::Unpaid));
    }

    #[test]
    fn validate_application_batch_enforces_all_limits() {
        let vendor = id(1);
        let other_vendor = id(2);
        let bill1 = id(10);
        let empty = HashSet::new();

        let target = BillApplicationTarget {
            bill_id: bill1,
            amount: Cents(10_000),
            bill_status: BillStatus::Posted,
            bill_contact_id: vendor,
            bill_total_cents: Cents(10_000),
            active_payment_applied_cents: Cents::ZERO,
            active_debit_applied_cents: Cents::ZERO,
        };

        // Void payment refused.
        assert_eq!(
            validate_bill_application_batch(
                VendorPaymentStatus::Void,
                vendor,
                Cents(10_000),
                Cents::ZERO,
                &empty,
                &[target],
            )
            .unwrap_err()
            .code(),
            "vendor_payment_void"
        );

        // Pending payment IS allowed to apply.
        assert_eq!(
            validate_bill_application_batch(
                VendorPaymentStatus::Pending,
                vendor,
                Cents(10_000),
                Cents::ZERO,
                &empty,
                &[target],
            )
            .unwrap(),
            Cents(10_000)
        );

        // Different vendor refused.
        let mut wrong_vendor = target;
        wrong_vendor.bill_contact_id = other_vendor;
        assert_eq!(
            validate_bill_application_batch(
                VendorPaymentStatus::Confirmed,
                vendor,
                Cents(10_000),
                Cents::ZERO,
                &empty,
                &[wrong_vendor],
            )
            .unwrap_err()
            .code(),
            "different_vendor"
        );

        // Draft bill refused as not payable; void bill refused as bill_void.
        let mut draft = target;
        draft.bill_status = BillStatus::Draft;
        assert_eq!(
            validate_bill_application_batch(
                VendorPaymentStatus::Confirmed,
                vendor,
                Cents(10_000),
                Cents::ZERO,
                &empty,
                &[draft],
            )
            .unwrap_err()
            .code(),
            "bill_not_payable"
        );

        let mut void_bill = target;
        void_bill.bill_status = BillStatus::Void;
        assert_eq!(
            validate_bill_application_batch(
                VendorPaymentStatus::Confirmed,
                vendor,
                Cents(10_000),
                Cents::ZERO,
                &empty,
                &[void_bill],
            )
            .unwrap_err()
            .code(),
            "bill_void"
        );

        // Payments + debit-note credits cannot exceed bill total.
        let mut credited = target;
        credited.active_debit_applied_cents = Cents(3_000);
        credited.amount = Cents(8_000);
        assert_eq!(
            validate_bill_application_batch(
                VendorPaymentStatus::Confirmed,
                vendor,
                Cents(10_000),
                Cents::ZERO,
                &empty,
                &[credited],
            )
            .unwrap_err()
            .code(),
            "exceeds_bill_balance"
        );

        // Exceeding payment unapplied headroom refused.
        assert_eq!(
            validate_bill_application_batch(
                VendorPaymentStatus::Confirmed,
                vendor,
                Cents(10_000),
                Cents(5_000),
                &empty,
                &[target],
            )
            .unwrap_err()
            .code(),
            "exceeds_payment_amount"
        );
    }

    #[test]
    fn bill_paid_payload_omits_null_external_id_and_preserves_calendar_date() {
        let paid_at = Utc.with_ymd_and_hms(2026, 3, 31, 0, 0, 0).unwrap();
        let payload = build_bill_paid_payload(
            id(1),
            Some("BILL-00001"),
            None,
            None,
            None,
            Cents(24_700),
            id(2),
            paid_at,
        );
        let obj = payload.as_object().unwrap();
        assert!(!obj.contains_key("external_id"));
        assert!(!obj.contains_key("external_source"));
        assert!(!obj.contains_key("vendor_invoice_number"));
        assert_eq!(obj["paid_on"], "2026-03-31");
        assert!(obj["paid_at"].as_str().unwrap().starts_with("2026-03-31T"));

        let with_ext = build_bill_paid_payload(
            id(1),
            Some("BILL-00001"),
            Some("INV-99"),
            Some("ext_129"),
            Some("sync"),
            Cents(24_700),
            id(2),
            paid_at,
        );
        assert_eq!(with_ext["external_id"], "ext_129");
        assert_eq!(with_ext["external_source"], "sync");
    }

    #[test]
    fn currency_match_accepts_same_case_insensitively_and_refuses_mismatch() {
        assert_eq!(ensure_bill_currency_matches("USD", id(1), "USD"), Ok(()));
        assert_eq!(ensure_bill_currency_matches("usd", id(1), "USD"), Ok(()));
        let err = ensure_bill_currency_matches("EUR", id(1), "USD").unwrap_err();
        assert_eq!(err.code(), "currency_mismatch");
        assert_eq!(
            err,
            BillApplicationError::CurrencyMismatch {
                bill_id: id(1),
                payment_currency: "EUR".to_owned(),
                bill_currency: "USD".to_owned(),
            }
        );
    }

    proptest! {
        #[test]
        fn gl_entry_always_balances_for_positive_amounts(amount in 1i64..=100_000_000i64) {
            let entry = build_vendor_payment_gl_entry(&VendorPaymentGlInput {
                vendor_payment_id: id(1),
                contact_id: id(2),
                vendor_name: "Test Vendor",
                paid_on: NaiveDate::from_ymd_opt(2026, 6, 15).unwrap(),
                applied_amount: Cents(amount),
                ap_account_id: Some(id(10)),
                clearing_account_id: Some(id(11)),
                clearing_account_sub_type: Some(AccountSubType::Cash),
            })
            .unwrap()
            .unwrap();

            let debits: i64 = entry.lines.iter().filter(|l| l.side == Side::Debit).map(|l| l.amount.0).sum();
            let credits: i64 = entry.lines.iter().filter(|l| l.side == Side::Credit).map(|l| l.amount.0).sum();
            prop_assert_eq!(debits, amount);
            prop_assert_eq!(credits, amount);
            prop_assert_eq!(debits, credits);
        }

        #[test]
        fn recompute_bill_balance_invariant(
            total in 1i64..=10_000_000i64,
            paid_pct in 0u8..=100u8,
            pending in any::<bool>(),
        ) {
            let paid = (total * i64::from(paid_pct)) / 100;
            let state = recompute_bill_payment_state(
                Cents(total),
                BillStatus::Posted,
                Cents(paid),
                Cents::ZERO,
                pending,
            )
            .unwrap();
            prop_assert_eq!(state.amount_paid_cents.0 + state.balance_due_cents.0, total);
            prop_assert_eq!(state.payment_queued, pending);
            if state.balance_due_cents == Cents::ZERO {
                if pending {
                    prop_assert_eq!(state.payment_status, Some(BillPaymentStatus::Approved));
                } else {
                    prop_assert_eq!(state.payment_status, Some(BillPaymentStatus::Closed));
                }
            } else if state.amount_paid_cents > Cents::ZERO {
                prop_assert_eq!(state.payment_status, Some(BillPaymentStatus::PartiallyPaid));
            } else {
                prop_assert_eq!(state.payment_status, Some(BillPaymentStatus::Unpaid));
            }
        }
    }
}

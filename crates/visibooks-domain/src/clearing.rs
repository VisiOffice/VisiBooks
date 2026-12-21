//! Pure payment clearing (undeposited funds) settlement rules.
//!
//! Customer and vendor payments recorded before money moves through the bank
//! post through a clearing account (e.g. Undeposited Funds). When the bank row
//! arrives, it settles one or more awaiting payments to the exact cent so the
//! clearing balance returns to zero.
//!
//! Pure domain logic: no I/O, no clock, no database.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, Duration, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use thiserror::Error;
use uuid::Uuid;

use crate::Cents;
use crate::account::ParseEnumError;
use crate::bank_transaction::TransactionStatus;
use crate::invariants::{CHECK_CLEARING_COMES_BACK_TO_ZERO, CheckFailure, CheckOutcome, Severity, format_dollars};
use crate::ledger::EntryStatus;
use crate::payment::{GlStatus, PaymentStatus};
use crate::vendor_payment::VendorPaymentStatus;

/// Single-payment candidate window: `±14` calendar days around the bank row's
/// `posted_on` date (inclusive).
pub const DATE_WINDOW_DAYS: i64 = 14;

/// Default maximum single-payment candidates returned by `clearing.candidates`.
pub const DEFAULT_CANDIDATE_LIMIT: usize = 10;

/// Hard maximum single-payment candidates accepted by `clearing.candidates`.
pub const MAX_CANDIDATE_LIMIT: usize = 100;

/// Group candidate lookback window: up to 180 days before `posted_on` (and up
/// to `DATE_WINDOW_DAYS` after), inclusive. Covers checks dated months before
/// deposit that pay several invoices on one day.
pub const GROUP_LOOKBACK_DAYS: i64 = 180;

/// Maximum same-contact same-day payment groups returned by
/// `clearing.candidates`.
pub const GROUP_LIMIT: usize = 5;

/// Score penalty added when a candidate payment's contact does not match the
/// bank row's contact (or the bank row has no contact yet).
pub const CONTACT_MISMATCH_PENALTY: i64 = 500;

/// Age threshold (in days) above which a non-zero clearing balance escalates
/// from `warning` to `critical` in `clearing_comes_back_to_zero`.
pub const INVARIANT_CRITICAL_AGE_DAYS: i64 = 30;

/// Which payment subledger a clearing settlement belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaymentKind {
    Customer,
    Vendor,
}

impl PaymentKind {
    pub const ALL: [PaymentKind; 2] = [PaymentKind::Customer, PaymentKind::Vendor];

    pub const fn as_str(self) -> &'static str {
        match self {
            PaymentKind::Customer => "customer",
            PaymentKind::Vendor => "vendor",
        }
    }

    pub fn parse(s: &str) -> Option<PaymentKind> {
        match s {
            "customer" => Some(PaymentKind::Customer),
            "vendor" => Some(PaymentKind::Vendor),
            _ => None,
        }
    }

    /// Legacy Rails `payment_type` label (`"payment"` / `"vendor_payment"`),
    /// preserved in candidate and settlement responses for MCP/agent parity.
    pub const fn rails_payment_type(self) -> &'static str {
        match self {
            PaymentKind::Customer => "payment",
            PaymentKind::Vendor => "vendor_payment",
        }
    }

    /// Expected payment kind for a bank transaction's signed amount:
    /// positive inflows settle customer payments; negative outflows settle
    /// vendor payments.
    pub fn expected_for_bank_amount(amount: Cents) -> Result<PaymentKind, ClearingError> {
        if amount.0 > 0 {
            Ok(PaymentKind::Customer)
        } else if amount.0 < 0 {
            Ok(PaymentKind::Vendor)
        } else {
            Err(ClearingError::ZeroAmountTransaction)
        }
    }
}

impl fmt::Display for PaymentKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for PaymentKind {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "payment_kind",
            value: s.to_owned(),
        })
    }
}

/// Pure domain refusal errors for payment clearing settlement.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ClearingError {
    #[error("Transaction is not pending (current status: {0})")]
    TransactionNotPending(TransactionStatus),
    #[error("Cannot settle a zero-amount transaction")]
    ZeroAmountTransaction,
    #[error("No payments given to settle")]
    NoPayments,
    #[error("Duplicate payment_id {payment_id} in settlement request")]
    DuplicatePayment { payment_id: Uuid },
    #[error("Wrong kind of payment for this transaction — {}", direction_message(*.expected))]
    WrongPaymentDirection { expected: PaymentKind },
    #[error("Payment {payment_id} has already been settled")]
    AlreadySettled { payment_id: Uuid },
    #[error("Payment {payment_id} did not post through clearing, so it has nothing to settle")]
    NotAwaitingSettlement { payment_id: Uuid },
    #[error("Selected payments total {} but the transaction is {}", format_dollars(*.selected_total), format_dollars(*.transaction_amount))]
    AmountMismatch {
        selected_total: Cents,
        transaction_amount: Cents,
    },
    #[error("Clearing amount overflows supported range")]
    AmountOverflow,
}

const fn direction_message(expected: PaymentKind) -> &'static str {
    match expected {
        PaymentKind::Customer => "money arriving settles customer payments",
        PaymentKind::Vendor => "money leaving settles vendor payments",
    }
}

impl ClearingError {
    /// Stable error code for callers.
    pub const fn code(&self) -> &'static str {
        match self {
            ClearingError::TransactionNotPending(_) => "transaction_not_pending",
            ClearingError::ZeroAmountTransaction => "zero_amount_transaction",
            ClearingError::NoPayments => "no_payments",
            ClearingError::DuplicatePayment { .. } => "duplicate_payment",
            ClearingError::WrongPaymentDirection { .. } => "wrong_payment_direction",
            ClearingError::AlreadySettled { .. } => "payment_already_settled",
            ClearingError::NotAwaitingSettlement { .. } => "payment_not_in_clearing",
            ClearingError::AmountMismatch { .. } => "amount_mismatch",
            ClearingError::AmountOverflow => "amount_overflow",
        }
    }
}

/// Validates the optional `limit` argument on `clearing.candidates`.
pub fn validate_candidates_limit(limit: Option<usize>) -> Result<usize, &'static str> {
    match limit {
        None => Ok(DEFAULT_CANDIDATE_LIMIT),
        Some(n) if (1..=MAX_CANDIDATE_LIMIT).contains(&n) => Ok(n),
        Some(_) => Err("limit must be between 1 and 100"),
    }
}

// ── Awaiting-settlement predicate & clearing amount calculation ──────────────

/// One line on a payment's posted journal entry used to read the exact amount
/// sitting in the clearing account (net of any processor fee booked at the time).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClearingEntryLine {
    pub account_id: Uuid,
    pub amount_cents: Cents,
}

fn abs_cents(c: Cents) -> Option<Cents> {
    c.0.checked_abs().map(Cents)
}

/// Computes the amount sitting in `clearing_account_id` from a payment's
/// journal entry lines (matches Rails `SUM(debit_amount_minor + credit_amount_minor)`
/// on the clearing account).
pub fn clearing_amount_from_lines(
    lines: &[ClearingEntryLine],
    clearing_account_id: Uuid,
) -> Result<Cents, ClearingError> {
    let mut total = Cents::ZERO;
    for line in lines {
        if line.account_id == clearing_account_id {
            let abs = abs_cents(line.amount_cents).ok_or(ClearingError::AmountOverflow)?;
            total = total.checked_add(abs).ok_or(ClearingError::AmountOverflow)?;
        }
    }
    Ok(total)
}

/// Facts needed to decide whether one payment is awaiting clearing settlement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AwaitingCheck {
    pub payment_status: PaymentStatus,
    pub gl_status: Option<GlStatus>,
    pub journal_entry_status: Option<EntryStatus>,
    pub clearing_amount_cents: Cents,
    pub already_settled: bool,
}

impl AwaitingCheck {
    /// Builds an [`AwaitingCheck`] for a vendor payment by mapping its
    /// [`VendorPaymentStatus`] onto the shared awaiting-settlement lifecycle.
    pub const fn for_vendor(
        status: VendorPaymentStatus,
        gl_status: Option<GlStatus>,
        journal_entry_status: Option<EntryStatus>,
        clearing_amount_cents: Cents,
        already_settled: bool,
    ) -> Self {
        let payment_status = match status {
            VendorPaymentStatus::Pending => PaymentStatus::Pending,
            VendorPaymentStatus::Confirmed => PaymentStatus::Confirmed,
            VendorPaymentStatus::Void => PaymentStatus::Void,
        };
        Self {
            payment_status,
            gl_status,
            journal_entry_status,
            clearing_amount_cents,
            already_settled,
        }
    }
}

/// Returns `true` iff the payment is confirmed, has a posted clearing journal
/// entry that touches the clearing account for a positive amount, and has not
/// yet been settled.
pub fn is_awaiting_settlement(check: &AwaitingCheck) -> bool {
    // A partly refunded payment still has money in clearing to settle (#75).
    matches!(
        check.payment_status,
        PaymentStatus::Confirmed | PaymentStatus::PartiallyRefunded
    ) && check.gl_status == Some(GlStatus::Posted)
        && check.journal_entry_status == Some(EntryStatus::Posted)
        && check.clearing_amount_cents.0 > 0
        && !check.already_settled
}

// ── Candidate ranking & group discovery ──────────────────────────────────────

/// Minimal bank row facts required for clearing candidate scoring.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BankRowContext {
    pub id: Uuid,
    pub posted_on: NaiveDate,
    pub amount_cents: Cents,
    pub contact_id: Option<Uuid>,
}

/// One payment currently awaiting clearing settlement, with its clearing amount
/// already read from its posted journal entry lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AwaitingPayment {
    pub id: Uuid,
    pub payment_kind: PaymentKind,
    pub contact_id: Uuid,
    pub contact_name: Option<String>,
    pub dated_on: NaiveDate,
    pub clearing_amount_cents: Cents,
    pub external_source: Option<String>,
    pub reference: Option<String>,
}

/// A scored single-payment clearing candidate. Lower `score` is better.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ScoredCandidate {
    pub payment_id: Uuid,
    pub payment_kind: PaymentKind,
    pub payment_type: &'static str,
    pub contact_id: Uuid,
    pub contact_name: Option<String>,
    pub dated_on: NaiveDate,
    pub clearing_amount_cents: Cents,
    pub clearing_amount_minor: Cents,
    pub score: i64,
    pub days_apart: i64,
    pub external_source: Option<String>,
    pub reference: Option<String>,
}

/// Same-contact same-day payment group whose clearing amounts sum exactly to
/// `|bank_row.amount_cents|`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CandidateGroup {
    pub payment_ids: Vec<Uuid>,
    pub payment_kind: PaymentKind,
    pub payment_type: &'static str,
    pub contact_id: Uuid,
    pub contact_name: Option<String>,
    pub dated_on: NaiveDate,
    pub total_cents: Cents,
    pub total_minor: Cents,
    pub days_apart: i64,
}

/// Inclusive single-candidate date window `[posted_on - 14d, posted_on + 14d]`.
pub fn single_candidate_window(posted_on: NaiveDate) -> (NaiveDate, NaiveDate) {
    (
        posted_on - Duration::days(DATE_WINDOW_DAYS),
        posted_on + Duration::days(DATE_WINDOW_DAYS),
    )
}

/// Inclusive group-candidate date window `[posted_on - 180d, posted_on + 14d]`.
pub fn group_candidate_window(posted_on: NaiveDate) -> (NaiveDate, NaiveDate) {
    (
        posted_on - Duration::days(GROUP_LOOKBACK_DAYS),
        posted_on + Duration::days(DATE_WINDOW_DAYS),
    )
}

/// Computes the ranking score for one candidate payment against `bank_row`.
///
/// `score = |clearing_amount - |row_amount|| + |days_apart| + contact_penalty`
/// where `contact_penalty` is `0` when both sides share the same contact and
/// `500` otherwise. Lower is better.
pub fn score_candidate(bank_row: &BankRowContext, payment: &AwaitingPayment) -> (i64, i64) {
    let target = bank_row.amount_cents.0.saturating_abs();
    let amount_gap = payment.clearing_amount_cents.0.saturating_sub(target).saturating_abs();
    let days_apart = (payment.dated_on - bank_row.posted_on).num_days().abs();
    let same_contact = bank_row.contact_id.is_some() && bank_row.contact_id == Some(payment.contact_id);
    let contact_penalty = if same_contact { 0 } else { CONTACT_MISMATCH_PENALTY };
    let score = amount_gap.saturating_add(days_apart).saturating_add(contact_penalty);
    (score, days_apart)
}

/// Ranks awaiting payments within `±14` days of `bank_row.posted_on` matching
/// the bank row's direction, returning up to `limit` singles lowest score first.
pub fn rank_candidates(bank_row: &BankRowContext, awaiting: &[AwaitingPayment], limit: usize) -> Vec<ScoredCandidate> {
    let Ok(expected_kind) = PaymentKind::expected_for_bank_amount(bank_row.amount_cents) else {
        return Vec::new();
    };
    if limit == 0 {
        return Vec::new();
    }
    let (from, to) = single_candidate_window(bank_row.posted_on);

    let mut ranked: Vec<ScoredCandidate> = awaiting
        .iter()
        .filter(|p| {
            p.payment_kind == expected_kind && p.clearing_amount_cents.0 > 0 && p.dated_on >= from && p.dated_on <= to
        })
        .map(|p| {
            let (score, days_apart) = score_candidate(bank_row, p);
            ScoredCandidate {
                payment_id: p.id,
                payment_kind: p.payment_kind,
                payment_type: p.payment_kind.rails_payment_type(),
                contact_id: p.contact_id,
                contact_name: p.contact_name.clone(),
                dated_on: p.dated_on,
                clearing_amount_cents: p.clearing_amount_cents,
                clearing_amount_minor: p.clearing_amount_cents,
                score,
                days_apart,
                external_source: p.external_source.clone(),
                reference: p.reference.clone(),
            }
        })
        .collect();

    ranked.sort_by_key(|c| (c.score, c.days_apart, c.dated_on, c.payment_id));
    ranked.truncate(limit);
    ranked
}

/// Finds same-contact, same-day payment groups within `[posted_on - 180d,
/// posted_on + 14d]` whose clearing amounts sum **exactly** to
/// `|bank_row.amount_cents|`, preferring same-contact then fewest days apart,
/// capped at [`GROUP_LIMIT`] (5).
pub fn find_candidate_groups(bank_row: &BankRowContext, awaiting: &[AwaitingPayment]) -> Vec<CandidateGroup> {
    let Ok(expected_kind) = PaymentKind::expected_for_bank_amount(bank_row.amount_cents) else {
        return Vec::new();
    };
    let Some(target) = abs_cents(bank_row.amount_cents) else {
        return Vec::new();
    };
    let (from, to) = group_candidate_window(bank_row.posted_on);

    let mut by_key: BTreeMap<(Uuid, NaiveDate), Vec<&AwaitingPayment>> = BTreeMap::new();
    for p in awaiting {
        if p.payment_kind == expected_kind && p.clearing_amount_cents.0 > 0 && p.dated_on >= from && p.dated_on <= to {
            by_key.entry((p.contact_id, p.dated_on)).or_default().push(p);
        }
    }

    let mut groups: Vec<(u8, CandidateGroup)> = Vec::new();
    for ((contact_id, dated_on), mut members) in by_key {
        let mut total: i128 = 0;
        for m in &members {
            total += i128::from(m.clearing_amount_cents.0);
        }
        if total != i128::from(target.0) {
            continue;
        }
        members.sort_by_key(|m| m.id);
        let same_contact_rank = if bank_row.contact_id.is_some() && bank_row.contact_id == Some(contact_id) {
            0
        } else {
            1
        };
        let days_apart = (dated_on - bank_row.posted_on).num_days().abs();
        let contact_name = members.first().and_then(|m| m.contact_name.clone());
        let payment_ids = members.iter().map(|m| m.id).collect();
        groups.push((
            same_contact_rank,
            CandidateGroup {
                payment_ids,
                payment_kind: expected_kind,
                payment_type: expected_kind.rails_payment_type(),
                contact_id,
                contact_name,
                dated_on,
                total_cents: target,
                total_minor: target,
                days_apart,
            },
        ));
    }

    groups.sort_by_key(|(contact_rank, g)| (*contact_rank, g.days_apart, g.dated_on, g.contact_id));
    groups.into_iter().take(GROUP_LIMIT).map(|(_, g)| g).collect()
}

// ── Settlement validation & memo ─────────────────────────────────────────────

/// One selected payment passed into [`validate_settle`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettlePaymentInput {
    pub id: Uuid,
    pub payment_kind: PaymentKind,
    pub check: AwaitingCheck,
}

/// Validates a settlement request:
/// - transaction is pending and non-zero
/// - at least one payment, no duplicates
/// - every payment matches the direction (`inflow -> customer`, `outflow -> vendor`)
/// - every payment is not already settled and is awaiting clearing settlement
/// - sum of `clearing_amount_cents` equals `|transaction_amount|` to the cent
pub fn validate_settle(
    transaction_status: TransactionStatus,
    transaction_amount: Cents,
    payments: &[SettlePaymentInput],
) -> Result<(PaymentKind, Cents), ClearingError> {
    if transaction_status != TransactionStatus::Pending {
        return Err(ClearingError::TransactionNotPending(transaction_status));
    }
    let expected_kind = PaymentKind::expected_for_bank_amount(transaction_amount)?;
    let target = abs_cents(transaction_amount).ok_or(ClearingError::AmountOverflow)?;
    if payments.is_empty() {
        return Err(ClearingError::NoPayments);
    }

    let mut seen = HashSet::with_capacity(payments.len());
    for p in payments {
        if !seen.insert((p.payment_kind, p.id)) {
            return Err(ClearingError::DuplicatePayment { payment_id: p.id });
        }
        if p.payment_kind != expected_kind {
            return Err(ClearingError::WrongPaymentDirection {
                expected: expected_kind,
            });
        }
    }

    for p in payments {
        if p.check.already_settled {
            return Err(ClearingError::AlreadySettled { payment_id: p.id });
        }
        if !is_awaiting_settlement(&p.check) {
            return Err(ClearingError::NotAwaitingSettlement { payment_id: p.id });
        }
    }

    let mut total = Cents::ZERO;
    for p in payments {
        total = total
            .checked_add(p.check.clearing_amount_cents)
            .ok_or(ClearingError::AmountOverflow)?;
    }

    if total != target {
        return Err(ClearingError::AmountMismatch {
            selected_total: total,
            transaction_amount: target,
        });
    }

    Ok((expected_kind, target))
}

/// Builds the settlement journal entry memo matching Rails `Clearing::Settle#memo`.
pub fn build_settlement_memo(kind: PaymentKind, contact_names: &[Option<&str>], payment_count: usize) -> String {
    let mut unique: Vec<&str> = Vec::new();
    for name in contact_names.iter().flatten() {
        let trimmed = name.trim();
        if !trimmed.is_empty() && !unique.contains(&trimmed) {
            unique.push(trimmed);
        }
    }
    let subject = if unique.len() == 1 {
        unique[0].to_owned()
    } else {
        format!("{payment_count} payments")
    };
    match kind {
        PaymentKind::Customer => format!("Deposit settling {subject}"),
        PaymentKind::Vendor => format!("Payment settling {subject}"),
    }
}

// ── Autopilot unique-match selection ─────────────────────────────────────────

/// One unambiguous 1-to-1 clearing settlement chosen by nightly autopilot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutopilotSettlement {
    pub transaction_id: Uuid,
    pub payment_kind: PaymentKind,
    pub payment_id: Uuid,
    pub amount_cents: Cents,
}

/// Selects unambiguous 1-to-1 `(pending bank row, awaiting payment)` pairs for
/// nightly autopilot settlement:
/// - matching direction (`inflow <-> customer`, `outflow <-> vendor`)
/// - within `±14` days (`DATE_WINDOW_DAYS`)
/// - exact amount to the cent (`clearing_amount_cents == |row.amount_cents|`)
/// - the bank row has **only one** such exact payment candidate, AND
/// - that payment is claimed by **only one** pending bank row
///
/// Anything looser is left pending for a person.
pub fn select_autopilot_settlements(
    pending_rows: &[BankRowContext],
    awaiting: &[AwaitingPayment],
) -> Vec<AutopilotSettlement> {
    if pending_rows.is_empty() || awaiting.is_empty() {
        return Vec::new();
    }

    let waiting_amounts: HashSet<(PaymentKind, i64)> = awaiting
        .iter()
        .filter(|p| p.clearing_amount_cents.0 > 0)
        .map(|p| (p.payment_kind, p.clearing_amount_cents.0))
        .collect();
    if waiting_amounts.is_empty() {
        return Vec::new();
    }

    let mut matches: Vec<(&BankRowContext, Vec<&AwaitingPayment>)> = Vec::new();
    let mut claims: HashMap<(PaymentKind, Uuid), usize> = HashMap::new();

    for row in pending_rows {
        let Ok(expected_kind) = PaymentKind::expected_for_bank_amount(row.amount_cents) else {
            continue;
        };
        let Some(target) = abs_cents(row.amount_cents) else {
            continue;
        };
        if !waiting_amounts.contains(&(expected_kind, target.0)) {
            continue;
        }
        let (from, to) = single_candidate_window(row.posted_on);
        let exact: Vec<&AwaitingPayment> = awaiting
            .iter()
            .filter(|p| {
                p.payment_kind == expected_kind
                    && p.clearing_amount_cents == target
                    && p.dated_on >= from
                    && p.dated_on <= to
            })
            .collect();

        for p in &exact {
            *claims.entry((p.payment_kind, p.id)).or_insert(0) += 1;
        }
        matches.push((row, exact));
    }

    let mut chosen: Vec<(&BankRowContext, &AwaitingPayment)> = matches
        .into_iter()
        .filter_map(|(row, exact)| {
            if exact.len() == 1 {
                let payment = exact[0];
                if claims.get(&(payment.payment_kind, payment.id)) == Some(&1) {
                    return Some((row, payment));
                }
            }
            None
        })
        .collect();

    chosen.sort_by_key(|(row, _)| (row.posted_on, row.id));
    chosen
        .into_iter()
        .map(|(row, p)| AutopilotSettlement {
            transaction_id: row.id,
            payment_kind: p.payment_kind,
            payment_id: p.id,
            amount_cents: p.clearing_amount_cents,
        })
        .collect()
}

// ── Inbox `clearing_match` suggestion engine ─────────────────────────────────

/// Minimal pending bank transaction facts for `clearing_match` inbox hints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClearingMatchTransaction {
    pub id: Uuid,
    pub posted_on: NaiveDate,
    pub created_at: DateTime<Utc>,
    pub amount_cents: Cents,
    pub contact_id: Option<Uuid>,
    pub status: TransactionStatus,
}

/// An inbox `clearing_match` hint suggesting one awaiting clearing payment that
/// matches a pending bank row's exact amount and direction (preferring same
/// contact, then closest date). Outranks invoice suggestions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClearingMatchSuggestion {
    pub payment_id: Uuid,
    pub payment_kind: PaymentKind,
    pub payment_type: String,
    pub contact_name: Option<String>,
    pub amount_cents: Cents,
    pub dated_on: NaiveDate,
    pub external_source: Option<String>,
}

/// Computes `clearing_match` suggestions across pending bank transactions.
///
/// Processes transactions oldest-first (`posted_on ASC, created_at ASC, id ASC`),
/// claiming each awaiting payment at most once, preferring same contact when
/// present, then smallest `|dated_on - posted_on|`.
pub fn compute_clearing_matches(
    transactions: &[ClearingMatchTransaction],
    awaiting: &[AwaitingPayment],
) -> HashMap<Uuid, ClearingMatchSuggestion> {
    if transactions.is_empty() || awaiting.is_empty() {
        return HashMap::new();
    }

    let mut by_kind_amount: HashMap<(PaymentKind, i64), Vec<&AwaitingPayment>> = HashMap::new();
    for p in awaiting {
        if p.clearing_amount_cents.0 > 0 {
            by_kind_amount
                .entry((p.payment_kind, p.clearing_amount_cents.0))
                .or_default()
                .push(p);
        }
    }

    let mut pending: Vec<&ClearingMatchTransaction> = transactions
        .iter()
        .filter(|t| t.status == TransactionStatus::Pending && !t.amount_cents.is_zero())
        .collect();
    pending.sort_by_key(|t| (t.posted_on, t.created_at, t.id));

    let mut claimed: HashSet<(PaymentKind, Uuid)> = HashSet::new();
    let mut out = HashMap::new();

    for txn in pending {
        let Ok(kind) = PaymentKind::expected_for_bank_amount(txn.amount_cents) else {
            continue;
        };
        let Some(target) = abs_cents(txn.amount_cents) else {
            continue;
        };
        let Some(pool) = by_kind_amount.get(&(kind, target.0)) else {
            continue;
        };
        let available: Vec<&AwaitingPayment> = pool
            .iter()
            .copied()
            .filter(|p| !claimed.contains(&(p.payment_kind, p.id)))
            .collect();
        if available.is_empty() {
            continue;
        }

        let same_contact: Vec<&AwaitingPayment> = match txn.contact_id {
            Some(cid) => available.iter().copied().filter(|p| p.contact_id == cid).collect(),
            None => Vec::new(),
        };
        let scoped = if same_contact.is_empty() {
            &available
        } else {
            &same_contact
        };

        let Some(best) = scoped
            .iter()
            .copied()
            .min_by_key(|p| ((p.dated_on - txn.posted_on).num_days().abs(), p.dated_on, p.id))
        else {
            continue;
        };

        claimed.insert((best.payment_kind, best.id));
        out.insert(
            txn.id,
            ClearingMatchSuggestion {
                payment_id: best.id,
                payment_kind: best.payment_kind,
                payment_type: best.payment_kind.rails_payment_type().to_owned(),
                contact_name: best.contact_name.clone(),
                amount_cents: best.clearing_amount_cents,
                dated_on: best.dated_on,
                external_source: best.external_source.clone(),
            },
        );
    }

    out
}

// ── Invariant: `clearing_comes_back_to_zero` ─────────────────────────────────

/// Snapshot passed to [`check_clearing_comes_back_to_zero`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClearingInvariantInput {
    pub account_number: String,
    pub account_name: String,
    /// Net debit balance (`debit - credit`) of the clearing account across all
    /// posted and reversed journal entries.
    pub balance_cents: Cents,
    pub awaiting_customer_count: i64,
    pub awaiting_vendor_count: i64,
    pub oldest_awaiting_at: Option<DateTime<Utc>>,
}

/// Evaluates `clearing_comes_back_to_zero`:
/// - `None` (no clearing account) or zero balance -> `Passed`.
/// - Non-zero balance -> `Warning`, escalating to `Critical` when the oldest
///   awaiting payment is strictly more than 30 days old (`age_days > 30`).
pub fn check_clearing_comes_back_to_zero(input: Option<&ClearingInvariantInput>, today: NaiveDate) -> CheckOutcome {
    let Some(info) = input else {
        return CheckOutcome::Passed;
    };
    if info.balance_cents.is_zero() {
        return CheckOutcome::Passed;
    }

    let age_days = info.oldest_awaiting_at.map(|ts| (today - ts.date_naive()).num_days());
    let severity = if age_days.is_some_and(|d| d > INVARIANT_CRITICAL_AGE_DAYS) {
        Severity::Critical
    } else {
        Severity::Warning
    };
    let account_label = format!("{} {}", info.account_number, info.account_name);
    let summary = format!("{account_label} is holding {}", format_dollars(info.balance_cents));

    CheckOutcome::failed(CheckFailure {
        check: CHECK_CLEARING_COMES_BACK_TO_ZERO.to_owned(),
        severity,
        summary,
        evidence: json!({
            "account": account_label,
            "balance_minor": info.balance_cents,
            "awaiting_settlement": {
                "customer payments": info.awaiting_customer_count,
                "vendor payments": info.awaiting_vendor_count,
            },
            "oldest_at": info.oldest_awaiting_at,
            "oldest_age_days": age_days,
        }),
        fix_hint: "Each of these is a payment a sync recognised and no bank row has settled. \
                   Match the deposit to it, or find out why the money never arrived."
            .to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use proptest::prelude::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    fn uid(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn awaiting_customer(id: u128, contact: u128, dated_on: NaiveDate, cents: i64) -> AwaitingPayment {
        AwaitingPayment {
            id: uid(id),
            payment_kind: PaymentKind::Customer,
            contact_id: uid(contact),
            contact_name: Some(format!("Customer {contact}")),
            dated_on,
            clearing_amount_cents: Cents(cents),
            external_source: None,
            reference: None,
        }
    }

    fn awaiting_vendor(id: u128, contact: u128, dated_on: NaiveDate, cents: i64) -> AwaitingPayment {
        AwaitingPayment {
            id: uid(id),
            payment_kind: PaymentKind::Vendor,
            contact_id: uid(contact),
            contact_name: Some(format!("Vendor {contact}")),
            dated_on,
            clearing_amount_cents: Cents(cents),
            external_source: None,
            reference: None,
        }
    }

    fn ok_check(cents: i64) -> AwaitingCheck {
        AwaitingCheck {
            payment_status: PaymentStatus::Confirmed,
            gl_status: Some(GlStatus::Posted),
            journal_entry_status: Some(EntryStatus::Posted),
            clearing_amount_cents: Cents(cents),
            already_settled: false,
        }
    }

    #[test]
    fn payment_kind_roundtrip_and_direction() {
        for kind in PaymentKind::ALL {
            assert_eq!(PaymentKind::parse(kind.as_str()), Some(kind));
            assert_eq!(kind.to_string().parse::<PaymentKind>().unwrap(), kind);
        }
        assert_eq!(PaymentKind::Customer.rails_payment_type(), "payment");
        assert_eq!(PaymentKind::Vendor.rails_payment_type(), "vendor_payment");

        assert_eq!(
            PaymentKind::expected_for_bank_amount(Cents(100)),
            Ok(PaymentKind::Customer)
        );
        assert_eq!(
            PaymentKind::expected_for_bank_amount(Cents(-100)),
            Ok(PaymentKind::Vendor)
        );
        assert_eq!(
            PaymentKind::expected_for_bank_amount(Cents(0)),
            Err(ClearingError::ZeroAmountTransaction)
        );
    }

    #[test]
    fn clearing_amount_reads_only_clearing_account_net_of_fee() {
        let clearing = uid(1);
        let fee = uid(2);
        let ar = uid(3);
        // Gross payment 495_600 with 500 fee -> Dr clearing 495_100, Dr fee 500, Cr A/R 495_600.
        let lines = [
            ClearingEntryLine {
                account_id: clearing,
                amount_cents: Cents(495_100),
            },
            ClearingEntryLine {
                account_id: fee,
                amount_cents: Cents(500),
            },
            ClearingEntryLine {
                account_id: ar,
                amount_cents: Cents(495_600),
            },
        ];
        assert_eq!(clearing_amount_from_lines(&lines, clearing), Ok(Cents(495_100)));
        assert_eq!(clearing_amount_from_lines(&lines, uid(99)), Ok(Cents::ZERO));
    }

    #[test]
    fn awaiting_settlement_requires_confirmed_posted_touching_clearing_and_unsettled() {
        assert!(is_awaiting_settlement(&ok_check(10_000)));
        assert!(!is_awaiting_settlement(&AwaitingCheck {
            payment_status: PaymentStatus::Pending,
            ..ok_check(10_000)
        }));
        assert!(!is_awaiting_settlement(&AwaitingCheck {
            payment_status: PaymentStatus::Void,
            ..ok_check(10_000)
        }));
        assert!(!is_awaiting_settlement(&AwaitingCheck {
            gl_status: Some(GlStatus::Failed),
            ..ok_check(10_000)
        }));
        assert!(!is_awaiting_settlement(&AwaitingCheck {
            journal_entry_status: Some(EntryStatus::Reversed),
            ..ok_check(10_000)
        }));
        assert!(!is_awaiting_settlement(&AwaitingCheck {
            clearing_amount_cents: Cents::ZERO,
            ..ok_check(10_000)
        }));
        assert!(!is_awaiting_settlement(&AwaitingCheck {
            already_settled: true,
            ..ok_check(10_000)
        }));
    }

    #[test]
    fn candidates_score_exact_same_contact_first_and_enforce_14_day_window_and_limit() {
        let row = BankRowContext {
            id: uid(1),
            posted_on: d(2026, 4, 15),
            amount_cents: Cents(120_000),
            contact_id: Some(uid(10)),
        };
        let awaiting = vec![
            // Outside window (-15 days): excluded.
            awaiting_customer(100, 10, d(2026, 3, 31), 120_000),
            // Outside window (+15 days): excluded.
            awaiting_customer(101, 10, d(2026, 4, 30), 120_000),
            // Wrong direction (vendor): excluded.
            awaiting_vendor(102, 10, d(2026, 4, 15), 120_000),
            // Exact amount, different contact, same day -> score = 0 + 0 + 500 = 500.
            awaiting_customer(103, 20, d(2026, 4, 15), 120_000),
            // Exact amount, same contact, 2 days earlier -> score = 0 + 2 + 0 = 2.
            awaiting_customer(104, 10, d(2026, 4, 13), 120_000),
            // Off by $1, same contact, same day -> score = 100 + 0 + 0 = 100.
            awaiting_customer(105, 10, d(2026, 4, 15), 120_100),
            // Exact boundary (-14 days), same contact -> score = 0 + 14 + 0 = 14.
            awaiting_customer(106, 10, d(2026, 4, 1), 120_000),
        ];

        let ranked = rank_candidates(&row, &awaiting, DEFAULT_CANDIDATE_LIMIT);
        let ids: Vec<Uuid> = ranked.iter().map(|c| c.payment_id).collect();
        assert_eq!(ids, vec![uid(104), uid(106), uid(105), uid(103)]);
        assert_eq!(ranked[0].score, 2);
        assert_eq!(ranked[1].score, 14);
        assert_eq!(ranked[2].score, 100);
        assert_eq!(ranked[3].score, 500);

        // Cap at limit.
        let many: Vec<AwaitingPayment> = (1u128..=20)
            .map(|i| awaiting_customer(i, 10, d(2026, 4, 15), 120_000 + (i as i64)))
            .collect();
        assert_eq!(rank_candidates(&row, &many, DEFAULT_CANDIDATE_LIMIT).len(), 10);
    }

    #[test]
    fn groups_find_same_contact_same_day_exact_sums_up_to_180_days_back() {
        // Ported from agent_clearing_spec.rb: 4 work orders paid on 2026-05-21,
        // deposited 2026-08-21 (92 days later).
        let deposit = BankRowContext {
            id: uid(1),
            posted_on: d(2026, 8, 21),
            amount_cents: Cents(194_535),
            contact_id: None,
        };
        let awaiting = vec![
            awaiting_customer(11, 10, d(2026, 5, 21), 81_972),
            awaiting_customer(12, 10, d(2026, 5, 21), 44_649),
            awaiting_customer(13, 10, d(2026, 5, 21), 38_907),
            awaiting_customer(14, 10, d(2026, 5, 21), 29_007),
            // Different customer on same day should not pollute customer 10's group.
            awaiting_customer(15, 20, d(2026, 5, 21), 10_000),
            // Past 180 days (2026-01-05 is 228 days before 2026-08-21): excluded.
            awaiting_customer(16, 30, d(2026, 1, 5), 194_535),
        ];

        let groups = find_candidate_groups(&deposit, &awaiting);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].payment_ids, vec![uid(11), uid(12), uid(13), uid(14)]);
        assert_eq!(groups[0].total_cents, Cents(194_535));
        assert_eq!(groups[0].dated_on, d(2026, 5, 21));
        assert_eq!(groups[0].days_apart, 92);
    }

    #[test]
    fn validate_settle_enforces_direction_awaiting_and_exact_sum() {
        let p1 = SettlePaymentInput {
            id: uid(1),
            payment_kind: PaymentKind::Customer,
            check: ok_check(50_000),
        };
        let p2 = SettlePaymentInput {
            id: uid(2),
            payment_kind: PaymentKind::Customer,
            check: ok_check(70_000),
        };

        assert_eq!(
            validate_settle(TransactionStatus::Pending, Cents(120_000), &[p1.clone(), p2.clone()]),
            Ok((PaymentKind::Customer, Cents(120_000)))
        );

        // Non-pending rejected.
        assert_eq!(
            validate_settle(
                TransactionStatus::Categorized,
                Cents(120_000),
                &[p1.clone(), p2.clone()]
            ),
            Err(ClearingError::TransactionNotPending(TransactionStatus::Categorized))
        );

        // Wrong direction rejected.
        assert_eq!(
            validate_settle(TransactionStatus::Pending, Cents(-50_000), std::slice::from_ref(&p1)),
            Err(ClearingError::WrongPaymentDirection {
                expected: PaymentKind::Vendor
            })
        );

        // Duplicate rejected.
        assert_eq!(
            validate_settle(TransactionStatus::Pending, Cents(100_000), &[p1.clone(), p1.clone()]),
            Err(ClearingError::DuplicatePayment { payment_id: uid(1) })
        );

        // Already settled rejected.
        let settled = SettlePaymentInput {
            id: uid(3),
            payment_kind: PaymentKind::Customer,
            check: AwaitingCheck {
                already_settled: true,
                ..ok_check(50_000)
            },
        };
        assert_eq!(
            validate_settle(TransactionStatus::Pending, Cents(50_000), &[settled]),
            Err(ClearingError::AlreadySettled { payment_id: uid(3) })
        );

        // Amount mismatch rejected.
        assert_eq!(
            validate_settle(TransactionStatus::Pending, Cents(100_000), &[p1, p2]),
            Err(ClearingError::AmountMismatch {
                selected_total: Cents(120_000),
                transaction_amount: Cents(100_000),
            })
        );
    }

    #[test]
    fn autopilot_settles_only_mutual_unique_exact_matches() {
        let p1 = awaiting_customer(1, 10, d(2026, 10, 8), 495_100);
        let row1 = BankRowContext {
            id: uid(100),
            posted_on: d(2026, 10, 8),
            amount_cents: Cents(495_100),
            contact_id: None,
        };
        let row2 = BankRowContext {
            id: uid(101),
            posted_on: d(2026, 10, 9),
            amount_cents: Cents(495_100),
            contact_id: None,
        };

        // Single row + single payment -> settled.
        let one = select_autopilot_settlements(&[row1], std::slice::from_ref(&p1));
        assert_eq!(
            one,
            vec![AutopilotSettlement {
                transaction_id: uid(100),
                payment_kind: PaymentKind::Customer,
                payment_id: uid(1),
                amount_cents: Cents(495_100),
            }]
        );

        // Two rows claiming same payment -> neither settled.
        assert!(select_autopilot_settlements(&[row1, row2], std::slice::from_ref(&p1)).is_empty());

        // One row matching two payments of same amount -> not settled.
        let p2 = awaiting_customer(2, 20, d(2026, 10, 9), 495_100);
        assert!(select_autopilot_settlements(&[row1], &[p1, p2]).is_empty());
    }

    #[test]
    fn invariant_warns_up_to_30_days_and_escalates_after_30_days() {
        let today = d(2026, 5, 10);
        assert_eq!(check_clearing_comes_back_to_zero(None, today), CheckOutcome::Passed);

        let zero = ClearingInvariantInput {
            account_number: "1150".into(),
            account_name: "Undeposited Funds".into(),
            balance_cents: Cents::ZERO,
            awaiting_customer_count: 0,
            awaiting_vendor_count: 0,
            oldest_awaiting_at: None,
        };
        assert_eq!(
            check_clearing_comes_back_to_zero(Some(&zero), today),
            CheckOutcome::Passed
        );

        // Exactly 30 days old -> warning.
        let at_30 = ClearingInvariantInput {
            account_number: "1150".into(),
            account_name: "Undeposited Funds".into(),
            balance_cents: Cents(120_000),
            awaiting_customer_count: 1,
            awaiting_vendor_count: 0,
            oldest_awaiting_at: Some(Utc.with_ymd_and_hms(2026, 4, 10, 12, 0, 0).unwrap()),
        };
        let CheckOutcome::Failed(f30) = check_clearing_comes_back_to_zero(Some(&at_30), today) else {
            panic!("expected failure");
        };
        assert_eq!(f30[0].severity, Severity::Warning);
        assert_eq!(f30[0].evidence["oldest_age_days"], 30);

        // 31 days old -> critical.
        let at_31 = ClearingInvariantInput {
            oldest_awaiting_at: Some(Utc.with_ymd_and_hms(2026, 4, 9, 12, 0, 0).unwrap()),
            ..at_30
        };
        let CheckOutcome::Failed(f31) = check_clearing_comes_back_to_zero(Some(&at_31), today) else {
            panic!("expected failure");
        };
        assert_eq!(f31[0].severity, Severity::Critical);
        assert_eq!(f31[0].evidence["oldest_age_days"], 31);
    }

    #[test]
    fn vendor_awaiting_candidates_settle_autopilot_and_invariant() {
        // AwaitingCheck::for_vendor maps confirmed/pending/void accurately.
        let vp_ok = AwaitingCheck::for_vendor(
            VendorPaymentStatus::Confirmed,
            Some(GlStatus::Posted),
            Some(EntryStatus::Posted),
            Cents(75_000),
            false,
        );
        assert!(is_awaiting_settlement(&vp_ok));
        assert!(!is_awaiting_settlement(&AwaitingCheck::for_vendor(
            VendorPaymentStatus::Pending,
            Some(GlStatus::Posted),
            Some(EntryStatus::Posted),
            Cents(75_000),
            false,
        )));
        assert!(!is_awaiting_settlement(&AwaitingCheck::for_vendor(
            VendorPaymentStatus::Void,
            Some(GlStatus::Posted),
            Some(EntryStatus::Posted),
            Cents(75_000),
            false,
        )));

        // Outflow ranks vendor payments only and ignores customer payments.
        let outflow = BankRowContext {
            id: uid(500),
            posted_on: d(2026, 4, 15),
            amount_cents: Cents(-75_000),
            contact_id: Some(uid(30)),
        };
        let awaiting = vec![
            awaiting_customer(1, 30, d(2026, 4, 15), 75_000),
            awaiting_vendor(2, 30, d(2026, 4, 14), 75_000),
            awaiting_vendor(3, 40, d(2026, 4, 15), 75_000),
        ];
        let ranked = rank_candidates(&outflow, &awaiting, DEFAULT_CANDIDATE_LIMIT);
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0].payment_id, uid(2));
        assert_eq!(ranked[0].payment_kind, PaymentKind::Vendor);
        assert_eq!(ranked[0].payment_type, "vendor_payment");
        assert_eq!(ranked[0].score, 1);
        assert_eq!(ranked[1].payment_id, uid(3));
        assert_eq!(ranked[1].score, CONTACT_MISMATCH_PENALTY);

        // validate_settle accepts vendor payments for negative bank rows and rejects for inflows.
        let vp_input = SettlePaymentInput {
            id: uid(2),
            payment_kind: PaymentKind::Vendor,
            check: vp_ok,
        };
        assert_eq!(
            validate_settle(
                TransactionStatus::Pending,
                Cents(-75_000),
                std::slice::from_ref(&vp_input)
            ),
            Ok((PaymentKind::Vendor, Cents(75_000)))
        );
        assert_eq!(
            validate_settle(
                TransactionStatus::Pending,
                Cents(75_000),
                std::slice::from_ref(&vp_input)
            ),
            Err(ClearingError::WrongPaymentDirection {
                expected: PaymentKind::Customer
            })
        );
        assert_eq!(
            build_settlement_memo(PaymentKind::Vendor, &[Some("Supply Co")], 1),
            "Payment settling Supply Co"
        );

        // Autopilot selects unique vendor outflow match.
        let chosen = select_autopilot_settlements(&[outflow], &awaiting[..2]);
        assert_eq!(
            chosen,
            vec![AutopilotSettlement {
                transaction_id: uid(500),
                payment_kind: PaymentKind::Vendor,
                payment_id: uid(2),
                amount_cents: Cents(75_000),
            }]
        );

        // Invariant reports negative clearing balance + vendor payment count.
        let today = d(2026, 5, 20);
        let vendor_inv = ClearingInvariantInput {
            account_number: "1150".into(),
            account_name: "Undeposited Funds".into(),
            balance_cents: Cents(-75_000),
            awaiting_customer_count: 0,
            awaiting_vendor_count: 1,
            oldest_awaiting_at: Some(Utc.with_ymd_and_hms(2026, 4, 14, 12, 0, 0).unwrap()),
        };
        let CheckOutcome::Failed(fv) = check_clearing_comes_back_to_zero(Some(&vendor_inv), today) else {
            panic!("expected critical failure for 36-day-old vendor clearing balance");
        };
        assert_eq!(fv[0].severity, Severity::Critical);
        assert_eq!(fv[0].evidence["balance_minor"], -75_000);
        assert_eq!(fv[0].evidence["awaiting_settlement"]["vendor payments"], 1);
        assert_eq!(fv[0].evidence["oldest_age_days"], 36);
    }

    proptest! {
        #[test]
        fn ranked_candidates_are_monotonically_ordered_and_within_window(
            row_amt in 1i64..1_000_000,
            day_offsets in prop::collection::vec(-30i64..31, 0..25),
            amounts in prop::collection::vec(1i64..1_000_000, 0..25),
        ) {
            let posted_on = d(2026, 6, 15);
            let row = BankRowContext {
                id: uid(1),
                posted_on,
                amount_cents: Cents(row_amt),
                contact_id: Some(uid(10)),
            };
            let awaiting: Vec<AwaitingPayment> = day_offsets
                .into_iter()
                .zip(amounts)
                .enumerate()
                .map(|(i, (offset, amt))| {
                    let contact = if i % 2 == 0 { 10 } else { 20 };
                    awaiting_customer((i as u128) + 100, contact, posted_on + Duration::days(offset), amt)
                })
                .collect();

            let ranked = rank_candidates(&row, &awaiting, DEFAULT_CANDIDATE_LIMIT);
            prop_assert!(ranked.len() <= DEFAULT_CANDIDATE_LIMIT);
            for w in ranked.windows(2) {
                prop_assert!(w[0].score <= w[1].score);
            }
            for c in &ranked {
                prop_assert!(c.days_apart <= DATE_WINDOW_DAYS);
                prop_assert_eq!(c.payment_kind, PaymentKind::Customer);
            }
        }

        #[test]
        fn validate_settle_accepts_iff_exact_sum_and_all_valid(
            amounts in prop::collection::vec(1i64..100_000, 1..8),
            delta in -500i64..500,
        ) {
            let sum: i64 = amounts.iter().sum();
            let txn_amt = (sum + delta).max(1);
            let inputs: Vec<SettlePaymentInput> = amounts
                .iter()
                .enumerate()
                .map(|(i, &amt)| SettlePaymentInput {
                    id: uid((i as u128) + 1),
                    payment_kind: PaymentKind::Customer,
                    check: ok_check(amt),
                })
                .collect();

            let res = validate_settle(TransactionStatus::Pending, Cents(txn_amt), &inputs);
            if txn_amt == sum {
                prop_assert_eq!(res, Ok((PaymentKind::Customer, Cents(sum))));
            } else {
                let is_mismatch = matches!(res, Err(ClearingError::AmountMismatch { .. }));
                prop_assert!(is_mismatch);
            }
        }

        #[test]
        fn autopilot_never_assigns_same_row_or_payment_twice(
            row_specs in prop::collection::vec((-5i64..6, 1i64..20), 0..12),
            pay_specs in prop::collection::vec((-5i64..6, 1i64..20), 0..12),
        ) {
            let base = d(2026, 6, 15);
            let rows: Vec<BankRowContext> = row_specs
                .into_iter()
                .enumerate()
                .map(|(i, (off, amt))| BankRowContext {
                    id: uid((i as u128) + 1),
                    posted_on: base + Duration::days(off),
                    amount_cents: Cents(amt * 100),
                    contact_id: None,
                })
                .collect();
            let pays: Vec<AwaitingPayment> = pay_specs
                .into_iter()
                .enumerate()
                .map(|(i, (off, amt))| awaiting_customer((i as u128) + 1000, 10, base + Duration::days(off), amt * 100))
                .collect();

            let chosen = select_autopilot_settlements(&rows, &pays);
            let mut seen_rows = HashSet::new();
            let mut seen_pays = HashSet::new();
            for s in chosen {
                prop_assert!(seen_rows.insert(s.transaction_id));
                prop_assert!(seen_pays.insert((s.payment_kind, s.payment_id)));
            }
        }
    }
}

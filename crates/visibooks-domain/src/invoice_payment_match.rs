//! Pure rules for matching pending bank deposits to open posted customer
//! invoices (`bank_transaction.invoice_candidates`,
//! `bank_transaction.apply_invoice_payment`) and recording returned/bounced
//! customer deposits (`bank_transaction.apply_payment_return`) — issue #76.
//!
//! Pure domain logic: no I/O, no clock, and no database.

use std::collections::{BTreeMap, HashSet};

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::Cents;
use crate::bank_transaction::{MAX_MEMO_CHARS, TransactionStatus};
use crate::invoice::InvoiceStatus;
use crate::payment::{MAX_REFERENCE_CHARS, PaymentStatus};

/// Default and maximum number of single-invoice candidates returned by
/// `bank_transaction.invoice_candidates`.
pub const DEFAULT_CANDIDATE_LIMIT: usize = 10;
pub const MAX_CANDIDATE_LIMIT: usize = 10;

/// Bounds for cheap exact sum-of-several invoice suggestions per customer.
pub const MIN_GROUP_INVOICES: usize = 2;
pub const MAX_GROUP_INVOICES: usize = 4;
pub const MAX_PER_CONTACT_GROUP_SCAN: usize = 20;
pub const MAX_GROUP_SEARCH_NODES: usize = 2_000;
pub const MAX_GROUPS_PER_CONTACT: usize = 2;
pub const MAX_CANDIDATE_GROUPS: usize = 5;

/// Default payment note recorded when matching a bank deposit to invoices.
pub const DEFAULT_MATCH_NOTE: &str = "Matched from bank feed";

/// Validates the optional `limit` argument on `bank_transaction.invoice_candidates`.
pub fn validate_candidates_limit(limit: Option<usize>) -> Result<usize, &'static str> {
    match limit {
        None => Ok(DEFAULT_CANDIDATE_LIMIT),
        Some(n) if (1..=MAX_CANDIDATE_LIMIT).contains(&n) => Ok(n),
        Some(_) => Err("limit must be between 1 and 10"),
    }
}

// ── Candidate ranking & sum-of-several discovery ──────────────────────────────

/// Minimal bank transaction context for candidate ranking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CandidateRowContext<'a> {
    pub status: TransactionStatus,
    pub posted_on: NaiveDate,
    pub amount_cents: Cents,
    pub currency: &'a str,
    pub contact_id: Option<Uuid>,
}

/// Open invoice projection passed to candidate ranking and group discovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvoiceCandidateRow {
    pub id: Uuid,
    pub invoice_number: Option<String>,
    pub contact_id: Uuid,
    pub contact_name: String,
    pub status: InvoiceStatus,
    pub issue_date: NaiveDate,
    pub due_date: NaiveDate,
    pub currency: String,
    pub total_cents: Cents,
    pub amount_paid_cents: Cents,
    pub balance_due_cents: Cents,
}

/// Ranked single-invoice match candidate with explicit signed difference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ScoredInvoiceCandidate {
    pub id: Uuid,
    pub invoice_id: Uuid,
    pub invoice_number: Option<String>,
    pub contact_id: Uuid,
    pub contact_name: String,
    pub issue_date: NaiveDate,
    pub due_date: NaiveDate,
    pub currency: String,
    pub total_cents: Cents,
    pub amount_paid_cents: Cents,
    pub balance_due_cents: Cents,
    /// Signed `deposit_cents - balance_due_cents`.
    /// Positive means deposit exceeds invoice balance (overpayment);
    /// negative means deposit is less than invoice balance (short/partial payment);
    /// zero means exact match.
    pub difference_cents: Cents,
    pub abs_difference_cents: Cents,
    pub exact_match: bool,
    pub due_date_distance_days: i64,
}

/// One invoice inside a multi-invoice exact-sum suggestion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InvoiceCandidateGroupMember {
    pub invoice_id: Uuid,
    pub invoice_number: Option<String>,
    pub due_date: NaiveDate,
    pub balance_due_cents: Cents,
}

/// Same-customer combination of 2..=4 open invoices whose remaining balances sum
/// **exactly** to the deposit amount.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InvoiceCandidateGroup {
    pub contact_id: Uuid,
    pub contact_name: String,
    pub currency: String,
    pub invoice_ids: Vec<Uuid>,
    pub invoices: Vec<InvoiceCandidateGroupMember>,
    pub total_balance_due_cents: Cents,
    pub difference_cents: Cents,
    pub invoice_count: usize,
    pub avg_due_date_distance_days: i64,
}

/// Returns prerequisite refusal reason codes when a bank row is ineligible for
/// invoice deposit matching (empty when eligible).
pub fn check_candidate_row_prerequisites(status: TransactionStatus, amount_cents: Cents) -> Vec<&'static str> {
    let mut reasons = Vec::new();
    if status != TransactionStatus::Pending {
        reasons.push("transaction_not_pending");
    }
    if amount_cents <= Cents::ZERO {
        reasons.push("transaction_not_positive");
    }
    reasons
}

fn invoice_is_eligible(row: &CandidateRowContext<'_>, inv: &InvoiceCandidateRow) -> bool {
    if inv.status != InvoiceStatus::Posted || inv.balance_due_cents <= Cents::ZERO {
        return false;
    }
    if !inv.currency.eq_ignore_ascii_case(row.currency) {
        return false;
    }
    if let Some(cid) = row.contact_id
        && inv.contact_id != cid
    {
        return false;
    }
    true
}

/// Ranks eligible open posted invoices in `row.currency` (narrowed to
/// `row.contact_id` if set) by `|deposit - balance_due|` ascending, then
/// `|due_date - posted_on|` ascending, then deterministic tie-breakers, capped
/// at `limit.min(MAX_CANDIDATE_LIMIT)`.
///
/// No $1 tolerance filter is applied; every candidate surfaces its signed
/// `difference_cents` explicitly.
pub fn rank_invoice_candidates(
    row: &CandidateRowContext<'_>,
    open_invoices: &[InvoiceCandidateRow],
    limit: usize,
) -> Vec<ScoredInvoiceCandidate> {
    if row.status != TransactionStatus::Pending || row.amount_cents <= Cents::ZERO || limit == 0 {
        return Vec::new();
    }
    let cap = limit.min(MAX_CANDIDATE_LIMIT);

    let mut ranked: Vec<ScoredInvoiceCandidate> = open_invoices
        .iter()
        .filter(|inv| invoice_is_eligible(row, inv))
        .filter_map(|inv| {
            let diff = row.amount_cents.0.checked_sub(inv.balance_due_cents.0)?;
            let abs_diff = diff.checked_abs()?;
            let due_dist = (inv.due_date - row.posted_on).num_days().abs();
            Some(ScoredInvoiceCandidate {
                id: inv.id,
                invoice_id: inv.id,
                invoice_number: inv.invoice_number.clone(),
                contact_id: inv.contact_id,
                contact_name: inv.contact_name.clone(),
                issue_date: inv.issue_date,
                due_date: inv.due_date,
                currency: inv.currency.to_ascii_uppercase(),
                total_cents: inv.total_cents,
                amount_paid_cents: inv.amount_paid_cents,
                balance_due_cents: inv.balance_due_cents,
                difference_cents: Cents(diff),
                abs_difference_cents: Cents(abs_diff),
                exact_match: diff == 0,
                due_date_distance_days: due_dist,
            })
        })
        .collect();

    ranked.sort_by(|a, b| {
        a.abs_difference_cents
            .cmp(&b.abs_difference_cents)
            .then_with(|| a.due_date_distance_days.cmp(&b.due_date_distance_days))
            .then_with(|| a.due_date.cmp(&b.due_date))
            .then_with(|| a.invoice_number.cmp(&b.invoice_number))
            .then_with(|| a.id.cmp(&b.id))
    });
    ranked.truncate(cap);
    ranked
}

/// Finds exact-sum combinations of `2..=4` open invoices belonging to the same
/// customer whose balances sum exactly to `row.amount_cents`.
///
/// Strictly bounded per customer (oldest [`MAX_PER_CONTACT_GROUP_SCAN`] open
/// invoices strictly smaller than the deposit, at most
/// [`MAX_GROUP_SEARCH_NODES`] DFS steps and [`MAX_GROUPS_PER_CONTACT`] matches
/// per customer, capped globally at [`MAX_CANDIDATE_GROUPS`]).
pub fn find_invoice_candidate_groups(
    row: &CandidateRowContext<'_>,
    open_invoices: &[InvoiceCandidateRow],
) -> Vec<InvoiceCandidateGroup> {
    if row.status != TransactionStatus::Pending || row.amount_cents <= Cents::ZERO {
        return Vec::new();
    }
    let target = row.amount_cents.0;

    let mut by_contact: BTreeMap<Uuid, Vec<&InvoiceCandidateRow>> = BTreeMap::new();
    for inv in open_invoices {
        if invoice_is_eligible(row, inv) && inv.balance_due_cents.0 < target {
            by_contact.entry(inv.contact_id).or_default().push(inv);
        }
    }

    let mut groups: Vec<InvoiceCandidateGroup> = Vec::new();

    for (contact_id, mut list) in by_contact {
        if list.len() < MIN_GROUP_INVOICES {
            continue;
        }
        // Take the oldest open invoices first, then order largest-balance first
        // for tight branch-and-bound pruning.
        list.sort_by_key(|inv| (inv.due_date, inv.id));
        list.truncate(MAX_PER_CONTACT_GROUP_SCAN);
        list.sort_by(|a, b| {
            b.balance_due_cents
                .cmp(&a.balance_due_cents)
                .then_with(|| a.due_date.cmp(&b.due_date))
                .then_with(|| a.id.cmp(&b.id))
        });

        // Precompute suffix sums of the remaining items for O(1) lower/upper pruning.
        let n = list.len();
        let mut suffix_sum = vec![0i128; n + 1];
        for i in (0..n).rev() {
            suffix_sum[i] = suffix_sum[i + 1] + i128::from(list[i].balance_due_cents.0);
        }
        if suffix_sum[0] < i128::from(target) {
            continue;
        }

        let mut picked: Vec<usize> = Vec::with_capacity(MAX_GROUP_INVOICES);
        let mut found_for_contact: Vec<Vec<usize>> = Vec::new();
        let mut nodes_visited = 0usize;

        #[allow(clippy::too_many_arguments)]
        fn dfs(
            start: usize,
            remaining: i128,
            list: &[&InvoiceCandidateRow],
            suffix_sum: &[i128],
            picked: &mut Vec<usize>,
            found: &mut Vec<Vec<usize>>,
            nodes: &mut usize,
        ) {
            if found.len() >= MAX_GROUPS_PER_CONTACT || *nodes >= MAX_GROUP_SEARCH_NODES {
                return;
            }
            if remaining == 0 {
                if picked.len() >= MIN_GROUP_INVOICES {
                    found.push(picked.clone());
                }
                return;
            }
            if picked.len() >= MAX_GROUP_INVOICES || start >= list.len() {
                return;
            }
            if suffix_sum[start] < remaining {
                return;
            }

            let slots_left = MAX_GROUP_INVOICES - picked.len();
            // Because `list` is sorted descending, the largest possible sum
            // with `slots_left` items starting at `start` is bounded by the
            // first `slots_left` items from `start`.
            let max_possible: i128 = list[start..]
                .iter()
                .take(slots_left)
                .map(|inv| i128::from(inv.balance_due_cents.0))
                .sum();
            if max_possible < remaining {
                return;
            }

            for idx in start..list.len() {
                if found.len() >= MAX_GROUPS_PER_CONTACT || *nodes >= MAX_GROUP_SEARCH_NODES {
                    return;
                }
                *nodes += 1;
                let bal = i128::from(list[idx].balance_due_cents.0);
                if bal > remaining {
                    continue;
                }
                if suffix_sum[idx] < remaining {
                    break;
                }
                picked.push(idx);
                dfs(idx + 1, remaining - bal, list, suffix_sum, picked, found, nodes);
                picked.pop();
            }
        }

        dfs(
            0,
            i128::from(target),
            &list,
            &suffix_sum,
            &mut picked,
            &mut found_for_contact,
            &mut nodes_visited,
        );

        for combo in found_for_contact {
            let mut members: Vec<&InvoiceCandidateRow> = combo.into_iter().map(|i| list[i]).collect();
            members.sort_by_key(|m| (m.due_date, m.id));
            let invoice_count = members.len();
            let dist_sum: i64 = members
                .iter()
                .map(|m| (m.due_date - row.posted_on).num_days().abs())
                .sum();
            let avg_due_date_distance_days = dist_sum / (invoice_count as i64);
            let contact_name = members[0].contact_name.clone();
            let currency = members[0].currency.to_ascii_uppercase();
            let invoice_ids: Vec<Uuid> = members.iter().map(|m| m.id).collect();
            let invoices: Vec<InvoiceCandidateGroupMember> = members
                .into_iter()
                .map(|m| InvoiceCandidateGroupMember {
                    invoice_id: m.id,
                    invoice_number: m.invoice_number.clone(),
                    due_date: m.due_date,
                    balance_due_cents: m.balance_due_cents,
                })
                .collect();

            groups.push(InvoiceCandidateGroup {
                contact_id,
                contact_name,
                currency,
                invoice_ids,
                invoices,
                total_balance_due_cents: Cents(target),
                difference_cents: Cents::ZERO,
                invoice_count,
                avg_due_date_distance_days,
            });
        }
    }

    groups.sort_by(|a, b| {
        a.invoice_count
            .cmp(&b.invoice_count)
            .then_with(|| a.avg_due_date_distance_days.cmp(&b.avg_due_date_distance_days))
            .then_with(|| a.contact_id.cmp(&b.contact_id))
            .then_with(|| a.invoice_ids.cmp(&b.invoice_ids))
    });
    groups.truncate(MAX_CANDIDATE_GROUPS);
    groups
}

// ── Apply invoice payment validation & planning ───────────────────────────────

/// Explicit choice for handling any non-zero difference between the bank
/// deposit amount and the sum of invoice applications (`deposit - applied`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DifferenceHandling {
    /// Leave an overpayment (`deposit > applied`) as unapplied customer credit
    /// on the confirmed payment, posted on a dedicated `Cr A/R` line so AR
    /// aging control tie-out, cash-basis `UNAPPLIED-AR`, later `payment.apply`,
    /// `payment.refund`, and `bank_transaction.apply_payment_return` all agree.
    Unapplied,
    /// Book the difference (`deposit - applied`, positive or negative) to the
    /// caller's named `write_off_account_id` (must be an active non-AR/AP GL
    /// account distinct from the bank account). Payment `amount_cents` equals
    /// the applied total so no unapplied customer credit is left behind.
    WriteOff,
}

impl DifferenceHandling {
    pub const fn as_str(self) -> &'static str {
        match self {
            DifferenceHandling::Unapplied => "unapplied",
            DifferenceHandling::WriteOff => "write_off",
        }
    }
}

/// One target invoice in a `bank_transaction.apply_invoice_payment` request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvoicePaymentTarget<'a> {
    pub invoice_id: Uuid,
    pub invoice_number: Option<&'a str>,
    pub invoice_status: InvoiceStatus,
    pub invoice_contact_id: Uuid,
    pub invoice_currency: &'a str,
    pub invoice_balance_due: Cents,
    pub apply_amount: Cents,
}

/// Pure refusal errors for `bank_transaction.apply_invoice_payment`.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum InvoicePaymentError {
    #[error("transaction is not pending (current status: {0})")]
    TransactionNotPending(TransactionStatus),
    #[error("transaction amount must be positive to apply an invoice payment")]
    TransactionNotPositive,
    #[error("at least one invoice application is required")]
    NoApplications,
    #[error("duplicate invoice {invoice_id} in applications")]
    DuplicateInvoice { invoice_id: Uuid },
    #[error("application amount must be greater than zero")]
    NonPositiveAmount,
    #[error("invoice {invoice_id} is not posted (status: {status})")]
    InvoiceNotPosted { invoice_id: Uuid, status: InvoiceStatus },
    #[error("invoice {invoice_id} is already fully paid")]
    InvoiceAlreadyPaid { invoice_id: Uuid },
    #[error("all invoices must belong to the same customer")]
    MixedCustomers,
    #[error(
        "invoice {invoice_id} currency ({invoice_currency}) does not match bank transaction currency ({row_currency})"
    )]
    CurrencyMismatch {
        invoice_id: Uuid,
        invoice_currency: String,
        row_currency: String,
    },
    #[error("application of {amount} exceeds invoice {invoice_id} remaining balance of {balance_due}")]
    ExceedsInvoiceBalance {
        invoice_id: Uuid,
        amount: Cents,
        balance_due: Cents,
    },
    #[error(
        "deposit ({deposit_cents}) differs from applied total ({applied_cents}) by {difference_cents}; \
         choose difference_handling=\"unapplied\" (for overpayments) or difference_handling=\"write_off\" \
         with write_off_account_id"
    )]
    DifferenceRequiresHandling {
        deposit_cents: Cents,
        applied_cents: Cents,
        difference_cents: Cents,
    },
    #[error(
        "difference_handling=\"unapplied\" only applies when deposit ({deposit_cents}) exceeds \
         applied total ({applied_cents}); use difference_handling=\"write_off\" with write_off_account_id \
         or reduce the applied amounts"
    )]
    UnappliedRequiresOverpayment { deposit_cents: Cents, applied_cents: Cents },
    #[error("write_off_account_id is required when difference_handling=\"write_off\"")]
    WriteOffAccountRequired,
    #[error("write_off_account_id is only allowed when difference_handling=\"write_off\"")]
    UnexpectedWriteOffAccount,
    #[error("deposit equals applied total; omit difference_handling and write_off_account_id")]
    NoDifference,
    #[error("monetary calculation overflow")]
    AmountOverflow,
}

impl InvoicePaymentError {
    /// Stable error codes for callers.
    pub const fn code(&self) -> &'static str {
        match self {
            InvoicePaymentError::TransactionNotPending(_) => "transaction_not_pending",
            InvoicePaymentError::TransactionNotPositive => "transaction_not_positive",
            InvoicePaymentError::NoApplications => "NO_APPLICATIONS",
            InvoicePaymentError::DuplicateInvoice { .. } => "duplicate_invoice",
            InvoicePaymentError::NonPositiveAmount => "invalid_amount",
            InvoicePaymentError::InvoiceNotPosted { .. } => "INVOICE_NOT_POSTED",
            InvoicePaymentError::InvoiceAlreadyPaid { .. } => "invoice_already_paid",
            InvoicePaymentError::MixedCustomers => "MIXED_CUSTOMERS",
            InvoicePaymentError::CurrencyMismatch { .. } => "currency_mismatch",
            InvoicePaymentError::ExceedsInvoiceBalance { .. } => "EXCEEDS_INVOICE_BALANCE",
            InvoicePaymentError::DifferenceRequiresHandling { .. } => "difference_requires_handling",
            InvoicePaymentError::UnappliedRequiresOverpayment { .. } => "unapplied_requires_overpayment",
            InvoicePaymentError::WriteOffAccountRequired => "write_off_account_required",
            InvoicePaymentError::UnexpectedWriteOffAccount => "unexpected_write_off_account",
            InvoicePaymentError::NoDifference => "no_difference",
            InvoicePaymentError::AmountOverflow => "amount_overflow",
        }
    }
}

/// Validated, exact-cent execution plan for `bank_transaction.apply_invoice_payment`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvoicePaymentPlan {
    pub contact_id: Uuid,
    pub currency: String,
    pub deposit_cents: Cents,
    pub applied_cents: Cents,
    /// Signed `deposit_cents - applied_cents`.
    pub difference_cents: Cents,
    /// Amount recorded on the created `payments` row:
    /// - `deposit_cents` when exact or `DifferenceHandling::Unapplied`
    /// - `applied_cents` when `DifferenceHandling::WriteOff`
    pub payment_amount_cents: Cents,
    /// Customer credit left unapplied on the payment (`payment_amount_cents - applied_cents`).
    pub unapplied_cents: Cents,
    /// Signed write-off line amount (`> 0` credits write-off account on
    /// overpayment; `< 0` debits write-off account on short payment; `0` when
    /// not writing off).
    pub write_off_cents: Cents,
    pub difference_handling: Option<DifferenceHandling>,
}

/// Validates a pending positive bank row, one or more invoice application
/// targets, and explicit difference handling (with NO $1 tolerance).
pub fn validate_and_plan_invoice_payment(
    row_status: TransactionStatus,
    deposit_cents: Cents,
    row_currency: &str,
    targets: &[InvoicePaymentTarget<'_>],
    difference_handling: Option<DifferenceHandling>,
    write_off_account_id: Option<Uuid>,
) -> Result<InvoicePaymentPlan, InvoicePaymentError> {
    if row_status != TransactionStatus::Pending {
        return Err(InvoicePaymentError::TransactionNotPending(row_status));
    }
    if deposit_cents <= Cents::ZERO {
        return Err(InvoicePaymentError::TransactionNotPositive);
    }
    if targets.is_empty() {
        return Err(InvoicePaymentError::NoApplications);
    }

    let normalized_currency = row_currency.trim().to_ascii_uppercase();
    let mut seen_ids = HashSet::with_capacity(targets.len());
    let mut customer_id: Option<Uuid> = None;
    let mut applied_cents = Cents::ZERO;

    for t in targets {
        if !seen_ids.insert(t.invoice_id) {
            return Err(InvoicePaymentError::DuplicateInvoice {
                invoice_id: t.invoice_id,
            });
        }
        if t.apply_amount <= Cents::ZERO {
            return Err(InvoicePaymentError::NonPositiveAmount);
        }
        if t.invoice_status != InvoiceStatus::Posted {
            return Err(InvoicePaymentError::InvoiceNotPosted {
                invoice_id: t.invoice_id,
                status: t.invoice_status,
            });
        }
        if t.invoice_balance_due <= Cents::ZERO {
            return Err(InvoicePaymentError::InvoiceAlreadyPaid {
                invoice_id: t.invoice_id,
            });
        }
        match customer_id {
            None => customer_id = Some(t.invoice_contact_id),
            Some(cid) if cid != t.invoice_contact_id => return Err(InvoicePaymentError::MixedCustomers),
            Some(_) => {}
        }
        if !t.invoice_currency.trim().eq_ignore_ascii_case(&normalized_currency) {
            return Err(InvoicePaymentError::CurrencyMismatch {
                invoice_id: t.invoice_id,
                invoice_currency: t.invoice_currency.trim().to_ascii_uppercase(),
                row_currency: normalized_currency,
            });
        }
        if t.apply_amount > t.invoice_balance_due {
            return Err(InvoicePaymentError::ExceedsInvoiceBalance {
                invoice_id: t.invoice_id,
                amount: t.apply_amount,
                balance_due: t.invoice_balance_due,
            });
        }
        applied_cents = applied_cents
            .checked_add(t.apply_amount)
            .ok_or(InvoicePaymentError::AmountOverflow)?;
    }

    let contact_id = customer_id.expect("non-empty targets checked above");
    let difference_cents = deposit_cents
        .checked_sub(applied_cents)
        .ok_or(InvoicePaymentError::AmountOverflow)?;

    if difference_cents == Cents::ZERO {
        if difference_handling.is_some() || write_off_account_id.is_some() {
            return Err(InvoicePaymentError::NoDifference);
        }
        return Ok(InvoicePaymentPlan {
            contact_id,
            currency: normalized_currency,
            deposit_cents,
            applied_cents,
            difference_cents: Cents::ZERO,
            payment_amount_cents: deposit_cents,
            unapplied_cents: Cents::ZERO,
            write_off_cents: Cents::ZERO,
            difference_handling: None,
        });
    }

    match difference_handling {
        None => Err(InvoicePaymentError::DifferenceRequiresHandling {
            deposit_cents,
            applied_cents,
            difference_cents,
        }),
        Some(DifferenceHandling::Unapplied) => {
            if difference_cents < Cents::ZERO {
                return Err(InvoicePaymentError::UnappliedRequiresOverpayment {
                    deposit_cents,
                    applied_cents,
                });
            }
            if write_off_account_id.is_some() {
                return Err(InvoicePaymentError::UnexpectedWriteOffAccount);
            }
            Ok(InvoicePaymentPlan {
                contact_id,
                currency: normalized_currency,
                deposit_cents,
                applied_cents,
                difference_cents,
                payment_amount_cents: deposit_cents,
                unapplied_cents: difference_cents,
                write_off_cents: Cents::ZERO,
                difference_handling: Some(DifferenceHandling::Unapplied),
            })
        }
        Some(DifferenceHandling::WriteOff) => {
            if write_off_account_id.is_none() {
                return Err(InvoicePaymentError::WriteOffAccountRequired);
            }
            Ok(InvoicePaymentPlan {
                contact_id,
                currency: normalized_currency,
                deposit_cents,
                applied_cents,
                difference_cents,
                payment_amount_cents: applied_cents,
                unapplied_cents: Cents::ZERO,
                write_off_cents: difference_cents,
                difference_handling: Some(DifferenceHandling::WriteOff),
            })
        }
    }
}

// ── Payment return validation ─────────────────────────────────────────────────

/// Pure refusal errors for `bank_transaction.apply_payment_return`.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PaymentReturnError {
    #[error("transaction is not pending (current status: {0})")]
    TransactionNotPending(TransactionStatus),
    #[error("transaction amount must be negative (outflow) for a returned payment")]
    TransactionNotNegative,
    #[error("payment is already void")]
    PaymentAlreadyVoid,
    #[error("cannot return a payment that has refunds; void its refunds first")]
    PaymentRefunded,
    #[error("payment is pending and cannot be returned")]
    PaymentPending,
    #[error("payment currency ({payment_currency}) does not match bank transaction currency ({row_currency})")]
    CurrencyMismatch {
        payment_currency: String,
        row_currency: String,
    },
    #[error("returned deposit amount ({row_amount_abs}) must equal payment amount ({payment_amount})")]
    AmountMismatch {
        row_amount_abs: Cents,
        payment_amount: Cents,
    },
    #[error("monetary calculation overflow")]
    AmountOverflow,
}

impl PaymentReturnError {
    /// Stable error codes for callers.
    pub const fn code(&self) -> &'static str {
        match self {
            PaymentReturnError::TransactionNotPending(_) => "transaction_not_pending",
            PaymentReturnError::TransactionNotNegative => "transaction_not_negative",
            PaymentReturnError::PaymentAlreadyVoid => "payment_already_void",
            PaymentReturnError::PaymentRefunded => "payment_refunded",
            PaymentReturnError::PaymentPending => "payment_pending",
            PaymentReturnError::CurrencyMismatch { .. } => "currency_mismatch",
            PaymentReturnError::AmountMismatch { .. } => "amount_mismatch",
            PaymentReturnError::AmountOverflow => "amount_overflow",
        }
    }
}

/// Validates a pending negative bank row against the payment being returned.
/// Returns the positive return amount `|row_amount_cents|` on success.
#[allow(clippy::too_many_arguments)]
pub fn validate_payment_return(
    row_status: TransactionStatus,
    row_amount_cents: Cents,
    row_currency: &str,
    payment_status: PaymentStatus,
    payment_amount_cents: Cents,
    payment_refunded_cents: Cents,
    has_active_refunds: bool,
    payment_currency: &str,
) -> Result<Cents, PaymentReturnError> {
    if row_status != TransactionStatus::Pending {
        return Err(PaymentReturnError::TransactionNotPending(row_status));
    }
    if row_amount_cents >= Cents::ZERO {
        return Err(PaymentReturnError::TransactionNotNegative);
    }
    let row_amount_abs = Cents(
        row_amount_cents
            .0
            .checked_abs()
            .ok_or(PaymentReturnError::AmountOverflow)?,
    );

    if payment_status == PaymentStatus::Void {
        return Err(PaymentReturnError::PaymentAlreadyVoid);
    }
    if payment_status.has_refunds() || payment_refunded_cents > Cents::ZERO || has_active_refunds {
        return Err(PaymentReturnError::PaymentRefunded);
    }
    if payment_status == PaymentStatus::Pending {
        return Err(PaymentReturnError::PaymentPending);
    }

    let row_cur = row_currency.trim().to_ascii_uppercase();
    let pay_cur = payment_currency.trim().to_ascii_uppercase();
    if row_cur != pay_cur {
        return Err(PaymentReturnError::CurrencyMismatch {
            payment_currency: pay_cur,
            row_currency: row_cur,
        });
    }

    if row_amount_abs != payment_amount_cents {
        return Err(PaymentReturnError::AmountMismatch {
            row_amount_abs,
            payment_amount: payment_amount_cents,
        });
    }

    Ok(row_amount_abs)
}

// ── Text formatting helpers ───────────────────────────────────────────────────

/// Trims a bank transaction description for `payments.payment_reference` and
/// truncates safely to [`MAX_REFERENCE_CHARS`] (200 chars), returning `None`
/// when blank.
pub fn truncate_payment_reference(description: Option<&str>) -> Option<String> {
    let trimmed = description?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let truncated: String = trimmed.chars().take(MAX_REFERENCE_CHARS).collect();
    let final_trimmed = truncated.trim();
    if final_trimmed.is_empty() {
        None
    } else {
        Some(final_trimmed.to_owned())
    }
}

fn truncate_memo(s: String) -> String {
    if s.chars().count() <= MAX_MEMO_CHARS {
        s
    } else {
        s.chars().take(MAX_MEMO_CHARS).collect()
    }
}

/// Builds the default journal entry memo for `bank_transaction.apply_invoice_payment`.
pub fn build_invoice_payment_memo(invoice_numbers: &[Option<&str>]) -> String {
    let numbers: Vec<&str> = invoice_numbers
        .iter()
        .filter_map(|n| n.map(str::trim).filter(|s| !s.is_empty()))
        .collect();
    let raw = match numbers.as_slice() {
        [single] if invoice_numbers.len() == 1 => format!("Payment for Invoice {single}"),
        many if !many.is_empty() => format!("Payment for Invoices {}", many.join(", ")),
        _ if invoice_numbers.len() == 1 => "Payment for Invoice".to_owned(),
        _ => format!("Payment for {} invoices", invoice_numbers.len()),
    };
    truncate_memo(raw)
}

/// Builds the default journal entry memo for `bank_transaction.apply_payment_return`.
pub fn build_payment_return_memo(invoice_numbers: &[Option<&str>], payment_reference: Option<&str>) -> String {
    let numbers: Vec<&str> = invoice_numbers
        .iter()
        .filter_map(|n| n.map(str::trim).filter(|s| !s.is_empty()))
        .collect();
    let raw = match numbers.as_slice() {
        [single] if invoice_numbers.len() == 1 => format!("Returned payment for Invoice {single}"),
        many if !many.is_empty() => format!("Returned payment for Invoices {}", many.join(", ")),
        _ => match payment_reference.map(str::trim).filter(|s| !s.is_empty()) {
            Some(reference) => format!("Returned payment {reference}"),
            None => "Returned payment".to_owned(),
        },
    };
    truncate_memo(raw)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    fn uid(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn open_inv(
        id: u128,
        contact_id: u128,
        num: &str,
        due_date: NaiveDate,
        balance: i64,
        currency: &str,
    ) -> InvoiceCandidateRow {
        InvoiceCandidateRow {
            id: uid(id),
            invoice_number: Some(num.to_owned()),
            contact_id: uid(contact_id),
            contact_name: format!("Customer {contact_id}"),
            status: InvoiceStatus::Posted,
            issue_date: due_date - chrono::Duration::days(30),
            due_date,
            currency: currency.to_owned(),
            total_cents: Cents(balance),
            amount_paid_cents: Cents::ZERO,
            balance_due_cents: Cents(balance),
        }
    }

    #[test]
    fn rank_candidates_filters_currency_contact_and_orders_without_one_dollar_cutoff() {
        let row = CandidateRowContext {
            status: TransactionStatus::Pending,
            posted_on: d(2026, 4, 10),
            amount_cents: Cents(10_000),
            currency: "USD",
            contact_id: None,
        };
        let invoices = vec![
            // Exact match, due 5 days ago
            open_inv(1, 10, "INV-001", d(2026, 4, 5), 10_000, "USD"),
            // Exact match, due 1 day ago (wins over INV-001 on due date closeness)
            open_inv(2, 10, "INV-002", d(2026, 4, 9), 10_000, "USD"),
            // $50 away (still returned — no $1 cutoff!)
            open_inv(3, 11, "INV-003", d(2026, 4, 10), 15_000, "USD"),
            // $5 away (overpayment +500)
            open_inv(4, 12, "INV-004", d(2026, 4, 10), 9_500, "USD"),
            // Wrong currency (excluded)
            open_inv(5, 10, "INV-005", d(2026, 4, 10), 10_000, "EUR"),
            // Draft (excluded)
            InvoiceCandidateRow {
                status: InvoiceStatus::Draft,
                ..open_inv(6, 10, "INV-006", d(2026, 4, 10), 10_000, "USD")
            },
            // Zero balance (excluded)
            open_inv(7, 10, "INV-007", d(2026, 4, 10), 0, "USD"),
        ];

        let ranked = rank_invoice_candidates(&row, &invoices, 10);
        let nums: Vec<&str> = ranked.iter().map(|c| c.invoice_number.as_deref().unwrap()).collect();
        assert_eq!(nums, vec!["INV-002", "INV-001", "INV-004", "INV-003"]);
        assert_eq!(ranked[0].difference_cents, Cents(0));
        assert!(ranked[0].exact_match);
        assert_eq!(ranked[2].difference_cents, Cents(500));
        assert!(!ranked[2].exact_match);
        assert_eq!(ranked[3].difference_cents, Cents(-5_000));

        // Narrowed to contact 11 returns only INV-003.
        let narrowed = CandidateRowContext {
            contact_id: Some(uid(11)),
            ..row
        };
        let ranked_narrowed = rank_invoice_candidates(&narrowed, &invoices, 10);
        assert_eq!(ranked_narrowed.len(), 1);
        assert_eq!(ranked_narrowed[0].invoice_id, uid(3));
    }

    #[test]
    fn find_candidate_groups_discovers_same_customer_multi_invoice_exact_sums() {
        let row = CandidateRowContext {
            status: TransactionStatus::Pending,
            posted_on: d(2026, 4, 15),
            amount_cents: Cents(30_000),
            currency: "USD",
            contact_id: None,
        };
        let invoices = vec![
            open_inv(1, 10, "INV-001", d(2026, 4, 1), 10_000, "USD"),
            open_inv(2, 10, "INV-002", d(2026, 4, 10), 20_000, "USD"),
            // Different customer: cannot combine across customers!
            open_inv(3, 11, "INV-003", d(2026, 4, 12), 15_000, "USD"),
            open_inv(4, 12, "INV-004", d(2026, 4, 12), 15_000, "USD"),
            // Customer 13 pays 3 invoices summing to 30_000
            open_inv(5, 13, "INV-005", d(2026, 4, 13), 10_000, "USD"),
            open_inv(6, 13, "INV-006", d(2026, 4, 14), 10_000, "USD"),
            open_inv(7, 13, "INV-007", d(2026, 4, 15), 10_000, "USD"),
        ];

        let groups = find_invoice_candidate_groups(&row, &invoices);
        assert_eq!(groups.len(), 2);
        // 2-invoice group ranks before 3-invoice group.
        assert_eq!(groups[0].contact_id, uid(10));
        assert_eq!(groups[0].invoice_ids, vec![uid(1), uid(2)]);
        assert_eq!(groups[0].total_balance_due_cents, Cents(30_000));
        assert_eq!(groups[0].difference_cents, Cents::ZERO);

        assert_eq!(groups[1].contact_id, uid(13));
        assert_eq!(groups[1].invoice_ids, vec![uid(5), uid(6), uid(7)]);
    }

    #[test]
    fn validate_and_plan_refuses_silent_one_cent_difference() {
        let target = InvoicePaymentTarget {
            invoice_id: uid(1),
            invoice_number: Some("INV-001"),
            invoice_status: InvoiceStatus::Posted,
            invoice_contact_id: uid(10),
            invoice_currency: "USD",
            invoice_balance_due: Cents(10_000),
            apply_amount: Cents(10_000),
        };

        // Even 1 cent overpayment without difference_handling is refused!
        let err =
            validate_and_plan_invoice_payment(TransactionStatus::Pending, Cents(10_001), "USD", &[target], None, None)
                .unwrap_err();
        assert_eq!(err.code(), "difference_requires_handling");

        // Even 1 cent short-pay without difference_handling is refused!
        let err =
            validate_and_plan_invoice_payment(TransactionStatus::Pending, Cents(9_999), "USD", &[target], None, None)
                .unwrap_err();
        assert_eq!(err.code(), "difference_requires_handling");

        // Unapplied refused on short-pay.
        let err = validate_and_plan_invoice_payment(
            TransactionStatus::Pending,
            Cents(9_999),
            "USD",
            &[target],
            Some(DifferenceHandling::Unapplied),
            None,
        )
        .unwrap_err();
        assert_eq!(err.code(), "unapplied_requires_overpayment");

        // Unapplied succeeds on overpayment.
        let plan = validate_and_plan_invoice_payment(
            TransactionStatus::Pending,
            Cents(12_000),
            "USD",
            &[target],
            Some(DifferenceHandling::Unapplied),
            None,
        )
        .unwrap();
        assert_eq!(plan.payment_amount_cents, Cents(12_000));
        assert_eq!(plan.applied_cents, Cents(10_000));
        assert_eq!(plan.unapplied_cents, Cents(2_000));
        assert_eq!(plan.write_off_cents, Cents::ZERO);

        // Write-off requires write_off_account_id.
        let err = validate_and_plan_invoice_payment(
            TransactionStatus::Pending,
            Cents(9_500),
            "USD",
            &[target],
            Some(DifferenceHandling::WriteOff),
            None,
        )
        .unwrap_err();
        assert_eq!(err.code(), "write_off_account_required");

        // Write-off succeeds for both short-pay (negative write_off_cents) and overpayment (positive).
        let short_plan = validate_and_plan_invoice_payment(
            TransactionStatus::Pending,
            Cents(9_500),
            "USD",
            &[target],
            Some(DifferenceHandling::WriteOff),
            Some(uid(99)),
        )
        .unwrap();
        assert_eq!(short_plan.payment_amount_cents, Cents(10_000));
        assert_eq!(short_plan.applied_cents, Cents(10_000));
        assert_eq!(short_plan.unapplied_cents, Cents::ZERO);
        assert_eq!(short_plan.write_off_cents, Cents(-500));

        let over_plan = validate_and_plan_invoice_payment(
            TransactionStatus::Pending,
            Cents(10_500),
            "USD",
            &[target],
            Some(DifferenceHandling::WriteOff),
            Some(uid(99)),
        )
        .unwrap();
        assert_eq!(over_plan.payment_amount_cents, Cents(10_000));
        assert_eq!(over_plan.applied_cents, Cents(10_000));
        assert_eq!(over_plan.unapplied_cents, Cents::ZERO);
        assert_eq!(over_plan.write_off_cents, Cents(500));

        // Exact match refuses unnecessary difference_handling.
        let err = validate_and_plan_invoice_payment(
            TransactionStatus::Pending,
            Cents(10_000),
            "USD",
            &[target],
            Some(DifferenceHandling::Unapplied),
            None,
        )
        .unwrap_err();
        assert_eq!(err.code(), "no_difference");
    }

    #[test]
    fn validate_payment_return_checks_all_guards() {
        assert_eq!(
            validate_payment_return(
                TransactionStatus::Pending,
                Cents(-10_000),
                "USD",
                PaymentStatus::Confirmed,
                Cents(10_000),
                Cents::ZERO,
                false,
                "USD",
            ),
            Ok(Cents(10_000))
        );

        assert_eq!(
            validate_payment_return(
                TransactionStatus::Pending,
                Cents(10_000),
                "USD",
                PaymentStatus::Confirmed,
                Cents(10_000),
                Cents::ZERO,
                false,
                "USD",
            )
            .unwrap_err()
            .code(),
            "transaction_not_negative"
        );

        assert_eq!(
            validate_payment_return(
                TransactionStatus::Pending,
                Cents(-10_000),
                "USD",
                PaymentStatus::Void,
                Cents(10_000),
                Cents::ZERO,
                false,
                "USD",
            )
            .unwrap_err()
            .code(),
            "payment_already_void"
        );

        assert_eq!(
            validate_payment_return(
                TransactionStatus::Pending,
                Cents(-10_000),
                "USD",
                PaymentStatus::PartiallyRefunded,
                Cents(10_000),
                Cents(2_000),
                true,
                "USD",
            )
            .unwrap_err()
            .code(),
            "payment_refunded"
        );

        assert_eq!(
            validate_payment_return(
                TransactionStatus::Pending,
                Cents(-9_999),
                "USD",
                PaymentStatus::Confirmed,
                Cents(10_000),
                Cents::ZERO,
                false,
                "USD",
            )
            .unwrap_err()
            .code(),
            "amount_mismatch"
        );
    }

    proptest! {
        #[test]
        fn planned_split_amounts_always_sum_to_deposit_cents(
            deposit in 1i64..=100_000_000i64,
            applied in 1i64..=100_000_000i64,
            use_write_off in any::<bool>(),
        ) {
            let target = InvoicePaymentTarget {
                invoice_id: uid(1),
                invoice_number: Some("INV-1"),
                invoice_status: InvoiceStatus::Posted,
                invoice_contact_id: uid(10),
                invoice_currency: "USD",
                invoice_balance_due: Cents(applied),
                apply_amount: Cents(applied),
            };
            let (handling, wo_acct) = if deposit == applied {
                (None, None)
            } else if use_write_off || deposit < applied {
                (Some(DifferenceHandling::WriteOff), Some(uid(99)))
            } else {
                (Some(DifferenceHandling::Unapplied), None)
            };

            let plan = validate_and_plan_invoice_payment(
                TransactionStatus::Pending,
                Cents(deposit),
                "USD",
                &[target],
                handling,
                wo_acct,
            )
            .unwrap();

            // Key accounting invariant:
            // applied + unapplied + write_off == deposit
            prop_assert_eq!(
                plan.applied_cents.0 + plan.unapplied_cents.0 + plan.write_off_cents.0,
                deposit
            );
            // Key subledger invariant:
            // payment_amount_cents == applied_cents + unapplied_cents (never negative unapplied)
            prop_assert_eq!(
                plan.payment_amount_cents.0,
                plan.applied_cents.0 + plan.unapplied_cents.0
            );
            prop_assert!(plan.unapplied_cents >= Cents::ZERO);
        }

        #[test]
        fn candidate_groups_always_sum_exactly_to_deposit_within_one_customer(
            balances in prop::collection::vec(100i64..=5_000i64, 2..10),
            target_idx_a in 0usize..10,
            target_idx_b in 0usize..10,
        ) {
            let len = balances.len();
            let a = target_idx_a % len;
            let b = target_idx_b % len;
            prop_assume!(a != b);
            let target = balances[a] + balances[b];
            let invoices: Vec<InvoiceCandidateRow> = balances
                .iter()
                .enumerate()
                .map(|(i, &bal)| open_inv((i + 1) as u128, 42, &format!("INV-{i}"), d(2026, 4, 1 + (i as u32)), bal, "USD"))
                .collect();
            let row = CandidateRowContext {
                status: TransactionStatus::Pending,
                posted_on: d(2026, 4, 15),
                amount_cents: Cents(target),
                currency: "USD",
                contact_id: None,
            };
            let groups = find_invoice_candidate_groups(&row, &invoices);
            prop_assert!(!groups.is_empty());
            for g in &groups {
                let sum: i64 = g.invoices.iter().map(|m| m.balance_due_cents.0).sum();
                prop_assert_eq!(sum, target);
                prop_assert_eq!(g.total_balance_due_cents, Cents(target));
                prop_assert_eq!(g.difference_cents, Cents::ZERO);
                prop_assert!(g.invoice_count >= MIN_GROUP_INVOICES && g.invoice_count <= MAX_GROUP_INVOICES);
            }
        }
    }
}

//! Pure Stripe Connect payout settlement rules (issue #59).
//!
//! When a company collects invoice payments through Stripe Connect, each
//! payment posts to clearing. Later, Stripe sends one bank deposit covering
//! several payments net of fees. This module holds the pure matching and
//! breakdown rules:
//!
//! - Candidate bank rows are pending, positive rows with no journal entry.
//! - Match on exact amount AND payout `arrival_date` within `±5` calendar days
//!   of `posted_on`. Exactly one unused payout must match; mentioning `"stripe"`
//!   in the description is only a tie-breaker when multiple candidate deposits
//!   compete for the same payout.
//! - Every charge/payment balance transaction must map to a Stripe Connect
//!   customer payment still waiting in clearing whose clearing amount equals
//!   either Stripe's net (fee already booked) or Stripe's gross (unbooked fee
//!   moved to processing fees at settlement).
//! - Stripe fee rows (`stripe_fee`, `stripe_fx_fee`) go to processing fees.
//! - Any other balance transaction type (refund, dispute, adjustment, etc.)
//!   causes the payout to skip.
//! - The resulting split parts must sum to the deposit to the exact cent.
//!
//! No I/O, no clock, no database.

use std::collections::{HashMap, HashSet};

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::Cents;

/// Maximum calendar-day distance (inclusive) between a bank deposit's
/// `posted_on` date and a Stripe payout's UTC `arrival_date`.
pub const DATE_WINDOW_DAYS: i64 = 5;

/// `payments.external_source` value stamped on customer payments recorded from
/// Stripe Connect checkout.
pub const STRIPE_CONNECT_SOURCE: &str = "stripe_connect";

/// Stripe balance transaction `type` values representing customer payments.
pub const PAYMENT_BALANCE_TXN_TYPES: &[&str] = &["charge", "payment"];

/// Stripe balance transaction `type` values representing Stripe-assessed fees
/// deducted directly from a payout.
pub const FEE_BALANCE_TXN_TYPES: &[&str] = &["stripe_fee", "stripe_fx_fee"];

/// Paid Stripe payout returned by [`StripePayouts`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StripePayout {
    pub id: String,
    pub amount_cents: Cents,
    pub arrival_date: NaiveDate,
    pub currency: String,
}

/// One balance transaction belonging to a Stripe payout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StripeBalanceTransaction {
    pub id: String,
    /// Stripe balance transaction `type` (e.g. `"payout"`, `"charge"`,
    /// `"payment"`, `"stripe_fee"`, `"stripe_fx_fee"`, `"refund"`, etc.).
    pub kind: String,
    /// Gross amount in minor units (negative for payout and fee rows).
    pub amount_cents: Cents,
    /// Fee in minor units (`>= 0` on charges/payments).
    pub fee_cents: Cents,
    /// Net amount in minor units (`amount - fee`).
    pub net_cents: Cents,
    /// PaymentIntent ID extracted from `source.payment_intent`, when present.
    pub payment_intent_id: Option<String>,
}

/// Pending, positive, unlinked bank transaction eligible for payout matching.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StripeCandidateRow {
    pub id: Uuid,
    pub posted_on: NaiveDate,
    pub amount_cents: Cents,
    pub description: Option<String>,
}

/// Customer payment recorded with `external_source = "stripe_connect"` and its
/// current clearing state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StripeAwaitingPayment {
    pub id: Uuid,
    pub contact_id: Uuid,
    pub contact_archived: bool,
    pub payment_intent_id: String,
    pub clearing_amount_cents: Cents,
    pub waiting_in_clearing: bool,
}

/// Unambiguous 1-to-1 match between a candidate bank row and a Stripe payout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PayoutMatch {
    pub transaction_id: Uuid,
    pub payout: StripePayout,
}

/// Reason a candidate bank row could not be matched to a unique Stripe payout.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PayoutMatchSkipReason {
    #[error("no payout of {}", amount_cents.0)]
    NoMatchingPayout { amount_cents: Cents },
    #[error("{count} payouts of {}", amount_cents.0)]
    MultipleMatchingPayouts { count: usize, amount_cents: Cents },
    #[error("payout {payout_id} matched another deposit mentioning Stripe")]
    LostTieBreaker { payout_id: String },
    #[error("{count} deposits match payout {payout_id}")]
    AmbiguousDepositMatch { count: usize, payout_id: String },
}

impl PayoutMatchSkipReason {
    pub const fn code(&self) -> &'static str {
        match self {
            PayoutMatchSkipReason::NoMatchingPayout { .. } => "no_matching_payout",
            PayoutMatchSkipReason::MultipleMatchingPayouts { .. } => "multiple_matching_payouts",
            PayoutMatchSkipReason::LostTieBreaker { .. } => "ambiguous_deposit_match",
            PayoutMatchSkipReason::AmbiguousDepositMatch { .. } => "ambiguous_deposit_match",
        }
    }

    pub fn payout_id(&self) -> Option<&str> {
        match self {
            PayoutMatchSkipReason::LostTieBreaker { payout_id }
            | PayoutMatchSkipReason::AmbiguousDepositMatch { payout_id, .. } => Some(payout_id.as_str()),
            PayoutMatchSkipReason::NoMatchingPayout { .. } | PayoutMatchSkipReason::MultipleMatchingPayouts { .. } => {
                None
            }
        }
    }
}

/// One candidate row skipped during payout-to-deposit matching.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PayoutMatchSkip {
    pub transaction_id: Uuid,
    pub reason: PayoutMatchSkipReason,
}

/// Partition of candidate rows into unique payout matches and recorded skips.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PayoutMatchOutcome {
    pub matched: Vec<PayoutMatch>,
    pub skipped: Vec<PayoutMatchSkip>,
}

/// One customer payment settled inside an explained payout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettledStripePayment {
    pub payment_id: Uuid,
    pub payment_intent_id: String,
    pub contact_id: Uuid,
    pub contact_archived: bool,
    /// Positive amount cleared from the clearing account (credit side of deposit).
    pub clearing_amount_cents: Cents,
    /// Fee that was not yet booked when the payment posted (`0` or `bt.fee`).
    pub unbooked_fee_cents: Cents,
}

/// Fully verified breakdown of a Stripe payout ready to post as a bank
/// categorization plus per-payment clearing settlements.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExplainedPayout {
    pub payout_id: String,
    pub payments: Vec<SettledStripePayment>,
    /// Signed fee split on the deposit's credit side (negative means debit to
    /// processing fees; zero means no fee line is needed).
    pub fee_split_cents: Cents,
    /// Sum of `clearing_amount_cents` across `payments`.
    pub total_clearing_cents: Cents,
}

/// Refusal reason when a Stripe payout's balance transactions cannot be
/// explained cleanly to the cent.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PayoutExplainError {
    #[error("payout {payout_id} has a payment we don't know ({balance_transaction_id})")]
    UnknownPayment {
        payout_id: String,
        balance_transaction_id: String,
    },
    #[error("payout {payout_id} references payment {payment_id} more than once")]
    DuplicatePaymentInPayout { payout_id: String, payment_id: Uuid },
    #[error("payment {payment_id} is not waiting in clearing")]
    PaymentNotWaitingInClearing { payment_id: Uuid },
    #[error("payment {payment_id}: clearing {}, Stripe net {}", clearing_cents.0, stripe_net_cents.0)]
    ClearingAmountMismatch {
        payment_id: Uuid,
        clearing_cents: Cents,
        stripe_net_cents: Cents,
    },
    #[error("payout {payout_id} holds a {kind}")]
    UnsupportedBalanceTransactionType { payout_id: String, kind: String },
    #[error("payout {payout_id} holds no payments")]
    NoPaymentsInPayout { payout_id: String },
    #[error("parts sum to {parts_sum}, deposit is {}", deposit_cents.0)]
    PartsSumMismatch { parts_sum: i128, deposit_cents: Cents },
    #[error("amount overflow while explaining payout {payout_id}")]
    AmountOverflow { payout_id: String },
}

impl PayoutExplainError {
    pub const fn code(&self) -> &'static str {
        match self {
            PayoutExplainError::UnknownPayment { .. } => "unknown_stripe_payment",
            PayoutExplainError::DuplicatePaymentInPayout { .. } => "duplicate_payment_in_payout",
            PayoutExplainError::PaymentNotWaitingInClearing { .. } => "payment_not_waiting_in_clearing",
            PayoutExplainError::ClearingAmountMismatch { .. } => "clearing_amount_mismatch",
            PayoutExplainError::UnsupportedBalanceTransactionType { .. } => "unsupported_balance_transaction_type",
            PayoutExplainError::NoPaymentsInPayout { .. } => "payout_has_no_payments",
            PayoutExplainError::PartsSumMismatch { .. } => "payout_parts_sum_mismatch",
            PayoutExplainError::AmountOverflow { .. } => "amount_overflow",
        }
    }
}

/// True when `description` contains `"stripe"` (ASCII case-insensitive).
///
/// Used ONLY as a tie-breaker when multiple candidate deposits compete for the
/// same Stripe payout — never as a mandatory pre-filter.
pub fn mentions_stripe(description: Option<&str>) -> bool {
    description.is_some_and(|d| d.to_ascii_lowercase().contains("stripe"))
}

/// True when a candidate bank deposit and a paid Stripe payout match on exact
/// amount and UTC arrival date within `±DATE_WINDOW_DAYS` (inclusive).
pub fn within_match_window(row: &StripeCandidateRow, payout: &StripePayout) -> bool {
    payout.amount_cents == row.amount_cents
        && (payout.arrival_date - row.posted_on).num_days().abs() <= DATE_WINDOW_DAYS
}

/// Computes the inclusive `[from, to]` arrival-date window to request from
/// Stripe for a non-empty slice of candidate rows.
pub fn payout_query_window(rows: &[StripeCandidateRow]) -> Option<(NaiveDate, NaiveDate)> {
    let min_date = rows.iter().map(|r| r.posted_on).min()?;
    let max_date = rows.iter().map(|r| r.posted_on).max()?;
    let window = chrono::Duration::days(DATE_WINDOW_DAYS);
    Some((min_date - window, max_date + window))
}

/// Matches pending, positive bank rows to paid Stripe payouts using exact
/// amount + `±5` day arrival window.
///
/// Rules:
/// - Each row must match exactly one payout (0 -> `NoMatchingPayout`,
///   >=2 -> `MultipleMatchingPayouts`).
/// - Each payout may be used at most once. When multiple candidate rows fall
///   within the amount/date window of the same payout, a description mentioning
///   `"stripe"` breaks the tie ONLY if exactly one competing row mentions
///   `"stripe"`; otherwise every competing row skips with
///   `AmbiguousDepositMatch`.
pub fn match_rows_to_payouts(rows: &[StripeCandidateRow], payouts: &[StripePayout]) -> PayoutMatchOutcome {
    let mut row_to_payouts: Vec<Vec<usize>> = vec![Vec::new(); rows.len()];
    let mut payout_to_rows: Vec<Vec<usize>> = vec![Vec::new(); payouts.len()];

    for (r_idx, row) in rows.iter().enumerate() {
        for (p_idx, payout) in payouts.iter().enumerate() {
            if within_match_window(row, payout) {
                row_to_payouts[r_idx].push(p_idx);
                payout_to_rows[p_idx].push(r_idx);
            }
        }
    }

    let mut matched = Vec::new();
    let mut skipped = Vec::new();

    for (r_idx, row) in rows.iter().enumerate() {
        let candidates = &row_to_payouts[r_idx];
        if candidates.is_empty() {
            skipped.push(PayoutMatchSkip {
                transaction_id: row.id,
                reason: PayoutMatchSkipReason::NoMatchingPayout {
                    amount_cents: row.amount_cents,
                },
            });
            continue;
        }
        if candidates.len() > 1 {
            skipped.push(PayoutMatchSkip {
                transaction_id: row.id,
                reason: PayoutMatchSkipReason::MultipleMatchingPayouts {
                    count: candidates.len(),
                    amount_cents: row.amount_cents,
                },
            });
            continue;
        }

        let p_idx = candidates[0];
        let payout = &payouts[p_idx];
        let competitors = &payout_to_rows[p_idx];

        if competitors.len() == 1 {
            matched.push(PayoutMatch {
                transaction_id: row.id,
                payout: payout.clone(),
            });
            continue;
        }

        // Multiple candidate deposits fall in this payout's amount/date window.
        // Use description mentioning "stripe" strictly as a tie-breaker.
        let stripe_competitors: Vec<usize> = competitors
            .iter()
            .copied()
            .filter(|&c_idx| mentions_stripe(rows[c_idx].description.as_deref()))
            .collect();

        if stripe_competitors.len() == 1 {
            if stripe_competitors[0] == r_idx {
                matched.push(PayoutMatch {
                    transaction_id: row.id,
                    payout: payout.clone(),
                });
            } else {
                skipped.push(PayoutMatchSkip {
                    transaction_id: row.id,
                    reason: PayoutMatchSkipReason::LostTieBreaker {
                        payout_id: payout.id.clone(),
                    },
                });
            }
        } else {
            skipped.push(PayoutMatchSkip {
                transaction_id: row.id,
                reason: PayoutMatchSkipReason::AmbiguousDepositMatch {
                    count: competitors.len(),
                    payout_id: payout.id.clone(),
                },
            });
        }
    }

    PayoutMatchOutcome { matched, skipped }
}

/// Validates and breaks down a Stripe payout's balance transactions against our
/// recorded Stripe Connect customer payments waiting in clearing.
///
/// Every component must be accounted for and sum to `deposit_cents` to the
/// exact cent, or an error describing why the payout was skipped is returned.
pub fn explain_payout(
    payout: &StripePayout,
    deposit_cents: Cents,
    balance_transactions: &[StripeBalanceTransaction],
    payments_by_intent: &HashMap<String, StripeAwaitingPayment>,
) -> Result<ExplainedPayout, PayoutExplainError> {
    let mut payments: Vec<SettledStripePayment> = Vec::new();
    let mut seen_payment_ids: HashSet<Uuid> = HashSet::new();
    let mut total_clearing: i128 = 0;
    let mut fee_split: i128 = 0;

    for bt in balance_transactions {
        if bt.kind == "payout" {
            continue;
        }

        if PAYMENT_BALANCE_TXN_TYPES.contains(&bt.kind.as_str()) {
            let payment = bt
                .payment_intent_id
                .as_deref()
                .and_then(|intent| payments_by_intent.get(intent))
                .ok_or_else(|| PayoutExplainError::UnknownPayment {
                    payout_id: payout.id.clone(),
                    balance_transaction_id: bt.id.clone(),
                })?;

            if !seen_payment_ids.insert(payment.id) {
                return Err(PayoutExplainError::DuplicatePaymentInPayout {
                    payout_id: payout.id.clone(),
                    payment_id: payment.id,
                });
            }

            let in_clearing = if payment.waiting_in_clearing {
                payment.clearing_amount_cents
            } else {
                Cents::ZERO
            };
            if in_clearing <= Cents::ZERO {
                return Err(PayoutExplainError::PaymentNotWaitingInClearing { payment_id: payment.id });
            }

            // Clearing holds Stripe's net when the fee was known at payment
            // posting, or gross when the fee wasn't known yet (e.g. ACH fee).
            let unbooked_fee =
                in_clearing
                    .0
                    .checked_sub(bt.net_cents.0)
                    .ok_or_else(|| PayoutExplainError::AmountOverflow {
                        payout_id: payout.id.clone(),
                    })?;

            let fee_matches = unbooked_fee == 0 || (bt.fee_cents.0 >= 0 && unbooked_fee == bt.fee_cents.0);
            if !fee_matches {
                return Err(PayoutExplainError::ClearingAmountMismatch {
                    payment_id: payment.id,
                    clearing_cents: in_clearing,
                    stripe_net_cents: bt.net_cents,
                });
            }

            total_clearing = total_clearing.checked_add(i128::from(in_clearing.0)).ok_or_else(|| {
                PayoutExplainError::AmountOverflow {
                    payout_id: payout.id.clone(),
                }
            })?;
            fee_split =
                fee_split
                    .checked_sub(i128::from(unbooked_fee))
                    .ok_or_else(|| PayoutExplainError::AmountOverflow {
                        payout_id: payout.id.clone(),
                    })?;

            payments.push(SettledStripePayment {
                payment_id: payment.id,
                payment_intent_id: payment.payment_intent_id.clone(),
                contact_id: payment.contact_id,
                contact_archived: payment.contact_archived,
                clearing_amount_cents: in_clearing,
                unbooked_fee_cents: Cents(unbooked_fee),
            });
        } else if FEE_BALANCE_TXN_TYPES.contains(&bt.kind.as_str()) {
            fee_split = fee_split.checked_add(i128::from(bt.net_cents.0)).ok_or_else(|| {
                PayoutExplainError::AmountOverflow {
                    payout_id: payout.id.clone(),
                }
            })?;
        } else {
            return Err(PayoutExplainError::UnsupportedBalanceTransactionType {
                payout_id: payout.id.clone(),
                kind: bt.kind.clone(),
            });
        }
    }

    if payments.is_empty() {
        return Err(PayoutExplainError::NoPaymentsInPayout {
            payout_id: payout.id.clone(),
        });
    }

    let parts_sum = total_clearing
        .checked_add(fee_split)
        .ok_or_else(|| PayoutExplainError::AmountOverflow {
            payout_id: payout.id.clone(),
        })?;
    if parts_sum != i128::from(deposit_cents.0) {
        return Err(PayoutExplainError::PartsSumMismatch {
            parts_sum,
            deposit_cents,
        });
    }

    let total_clearing_cents =
        i64::try_from(total_clearing)
            .map(Cents)
            .map_err(|_| PayoutExplainError::AmountOverflow {
                payout_id: payout.id.clone(),
            })?;
    let fee_split_cents = i64::try_from(fee_split)
        .map(Cents)
        .map_err(|_| PayoutExplainError::AmountOverflow {
            payout_id: payout.id.clone(),
        })?;

    Ok(ExplainedPayout {
        payout_id: payout.id.clone(),
        payments,
        fee_split_cents,
        total_clearing_cents,
    })
}

/// Builds the journal entry memo for a settled Stripe payout.
pub fn build_payout_memo(payout_id: &str, payment_count: usize) -> String {
    let noun = if payment_count == 1 { "payment" } else { "payments" };
    format!("Stripe payout {payout_id} ({payment_count} {noun})")
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    fn row(amount: i64, day: u32, desc: Option<&str>) -> StripeCandidateRow {
        StripeCandidateRow {
            id: Uuid::now_v7(),
            posted_on: d(2026, 10, day),
            amount_cents: Cents(amount),
            description: desc.map(str::to_owned),
        }
    }

    fn payout(id: &str, amount: i64, day: u32) -> StripePayout {
        StripePayout {
            id: id.to_owned(),
            amount_cents: Cents(amount),
            arrival_date: d(2026, 10, day),
            currency: "usd".to_owned(),
        }
    }

    fn bt(kind: &str, amount: i64, fee: i64, intent: Option<&str>) -> StripeBalanceTransaction {
        StripeBalanceTransaction {
            id: format!("txn_{kind}_{amount}"),
            kind: kind.to_owned(),
            amount_cents: Cents(amount),
            fee_cents: Cents(fee),
            net_cents: Cents(amount - fee),
            payment_intent_id: intent.map(str::to_owned),
        }
    }

    fn awaiting(intent: &str, clearing_amount: i64, waiting: bool) -> (String, StripeAwaitingPayment) {
        (
            intent.to_owned(),
            StripeAwaitingPayment {
                id: Uuid::now_v7(),
                contact_id: Uuid::now_v7(),
                contact_archived: false,
                payment_intent_id: intent.to_owned(),
                clearing_amount_cents: Cents(clearing_amount),
                waiting_in_clearing: waiting,
            },
        )
    }

    #[test]
    fn matches_on_amount_and_date_without_requiring_stripe_in_description() {
        let r = row(473_450, 7, Some("ACH CREDIT 1800948598"));
        let p = payout("po_alpha", 473_450, 12); // +5 days inclusive

        let outcome = match_rows_to_payouts(std::slice::from_ref(&r), std::slice::from_ref(&p));
        assert_eq!(outcome.matched.len(), 1);
        assert_eq!(outcome.matched[0].transaction_id, r.id);
        assert_eq!(outcome.matched[0].payout.id, "po_alpha");
        assert!(outcome.skipped.is_empty());

        // 6 days away does not match.
        let far = payout("po_far", 473_450, 13);
        let outcome = match_rows_to_payouts(std::slice::from_ref(&r), &[far]);
        assert!(outcome.matched.is_empty());
        assert_eq!(outcome.skipped.len(), 1);
        assert_eq!(outcome.skipped[0].reason.code(), "no_matching_payout");
    }

    #[test]
    fn description_mentioning_stripe_is_only_a_tie_breaker() {
        let non_stripe = row(100_000, 7, Some("ACME WIRE DEPOSIT"));
        let stripe = row(100_000, 8, Some("ORIG CO NAME:STRIPE TRANSFER"));
        let p = payout("po_1", 100_000, 7);

        // Order doesn't matter: the row mentioning Stripe wins the tie-breaker.
        let outcome = match_rows_to_payouts(&[non_stripe.clone(), stripe.clone()], std::slice::from_ref(&p));
        assert_eq!(outcome.matched.len(), 1);
        assert_eq!(outcome.matched[0].transaction_id, stripe.id);
        assert_eq!(outcome.skipped.len(), 1);
        assert_eq!(outcome.skipped[0].transaction_id, non_stripe.id);
        assert_eq!(outcome.skipped[0].reason.code(), "ambiguous_deposit_match");

        // Neither mentions Stripe -> both skip.
        let wire_a = row(100_000, 7, Some("WIRE A"));
        let wire_b = row(100_000, 8, Some("WIRE B"));
        let outcome = match_rows_to_payouts(&[wire_a, wire_b], std::slice::from_ref(&p));
        assert!(outcome.matched.is_empty());
        assert_eq!(outcome.skipped.len(), 2);
        assert!(
            outcome
                .skipped
                .iter()
                .all(|s| s.reason.code() == "ambiguous_deposit_match")
        );

        // Both mention Stripe -> both skip.
        let s1 = row(100_000, 7, Some("STRIPE TRANSFER 1"));
        let s2 = row(100_000, 8, Some("Stripe Transfer 2"));
        let outcome = match_rows_to_payouts(&[s1, s2], &[p]);
        assert!(outcome.matched.is_empty());
        assert_eq!(outcome.skipped.len(), 2);
    }

    #[test]
    fn multiple_matching_payouts_for_one_row_skips() {
        let r = row(100_000, 7, Some("STRIPE TRANSFER"));
        let p1 = payout("po_1", 100_000, 6);
        let p2 = payout("po_2", 100_000, 8);

        let outcome = match_rows_to_payouts(std::slice::from_ref(&r), &[p1, p2]);
        assert!(outcome.matched.is_empty());
        assert_eq!(outcome.skipped.len(), 1);
        assert_eq!(outcome.skipped[0].reason.code(), "multiple_matching_payouts");
        assert_eq!(outcome.skipped[0].reason.to_string(), "2 payouts of 100000");
    }

    #[test]
    fn explain_payout_handles_unbooked_fee_booked_fee_and_stripe_fee_rows() {
        let p = payout("po_1", 473_450, 7);
        let bts = vec![
            bt("payout", -473_450, 0, None),
            bt("payment", 474_100, 500, Some("pi_alpha")),
            bt("stripe_fee", -150, 0, None),
        ];

        // Case 1: unbooked ACH fee (clearing holds gross 474_100).
        let map_gross: HashMap<_, _> = [awaiting("pi_alpha", 474_100, true)].into_iter().collect();
        let explained = explain_payout(&p, Cents(473_450), &bts, &map_gross).unwrap();
        assert_eq!(explained.total_clearing_cents, Cents(474_100));
        assert_eq!(explained.fee_split_cents, Cents(-650));
        assert_eq!(explained.payments.len(), 1);
        assert_eq!(explained.payments[0].unbooked_fee_cents, Cents(500));

        // Case 2: fee already booked (clearing holds net 473_600).
        let map_net: HashMap<_, _> = [awaiting("pi_alpha", 473_600, true)].into_iter().collect();
        let explained = explain_payout(&p, Cents(473_450), &bts, &map_net).unwrap();
        assert_eq!(explained.total_clearing_cents, Cents(473_600));
        assert_eq!(explained.fee_split_cents, Cents(-150));
        assert_eq!(explained.payments[0].unbooked_fee_cents, Cents::ZERO);
    }

    #[test]
    fn explain_payout_rejects_unknown_refund_unsettled_mismatch_and_sum_errors() {
        let p = payout("po_err", 100_000, 7);
        let empty = HashMap::new();

        // Unknown payment.
        let err = explain_payout(
            &p,
            Cents(100_000),
            &[bt("charge", 100_500, 500, Some("pi_unknown"))],
            &empty,
        )
        .unwrap_err();
        assert_eq!(err.code(), "unknown_stripe_payment");
        assert!(err.to_string().contains("don't know"));

        // Unsupported type (refund, dispute, adjustment).
        for bad_kind in ["refund", "dispute", "adjustment"] {
            let err = explain_payout(&p, Cents(100_000), &[bt(bad_kind, -5_000, 0, None)], &empty).unwrap_err();
            assert_eq!(err.code(), "unsupported_balance_transaction_type");
            assert!(err.to_string().contains(bad_kind));
        }

        // Not waiting in clearing.
        let settled_map: HashMap<_, _> = [awaiting("pi_1", 100_000, false)].into_iter().collect();
        let err = explain_payout(
            &p,
            Cents(100_000),
            &[bt("payment", 100_500, 500, Some("pi_1"))],
            &settled_map,
        )
        .unwrap_err();
        assert_eq!(err.code(), "payment_not_waiting_in_clearing");

        // Clearing amount mismatch.
        let wrong_amt: HashMap<_, _> = [awaiting("pi_1", 100_200, true)].into_iter().collect();
        let err = explain_payout(
            &p,
            Cents(100_000),
            &[bt("payment", 100_500, 500, Some("pi_1"))],
            &wrong_amt,
        )
        .unwrap_err();
        assert_eq!(err.code(), "clearing_amount_mismatch");

        // No payments (only payout + fee).
        let err = explain_payout(
            &p,
            Cents(100_000),
            &[bt("payout", -100_000, 0, None), bt("stripe_fee", -150, 0, None)],
            &empty,
        )
        .unwrap_err();
        assert_eq!(err.code(), "payout_has_no_payments");

        // Parts sum mismatch.
        let ok_map: HashMap<_, _> = [awaiting("pi_1", 100_000, true)].into_iter().collect();
        let err = explain_payout(&p, Cents(99_900), &[bt("payment", 100_500, 500, Some("pi_1"))], &ok_map).unwrap_err();
        assert_eq!(err.code(), "payout_parts_sum_mismatch");
    }

    proptest! {
        #[test]
        fn match_rows_to_payouts_is_one_to_one_and_partitions_rows(
            row_specs in prop::collection::vec((1i64..=5, 1u32..=20, any::<bool>()), 0..10),
            payout_specs in prop::collection::vec((1i64..=5, 1u32..=20), 0..10),
        ) {
            let rows: Vec<StripeCandidateRow> = row_specs
                .into_iter()
                .map(|(amt, day, is_stripe)| row(amt * 100, day, if is_stripe { Some("STRIPE") } else { Some("WIRE") }))
                .collect();
            let payouts: Vec<StripePayout> = payout_specs
                .into_iter()
                .enumerate()
                .map(|(i, (amt, day))| payout(&format!("po_{i}"), amt * 100, day))
                .collect();

            let outcome = match_rows_to_payouts(&rows, &payouts);
            prop_assert_eq!(outcome.matched.len() + outcome.skipped.len(), rows.len());

            let mut seen_rows = HashSet::new();
            let mut seen_payouts = HashSet::new();
            for m in &outcome.matched {
                prop_assert!(seen_rows.insert(m.transaction_id));
                prop_assert!(seen_payouts.insert(m.payout.id.clone()));
            }
            for s in &outcome.skipped {
                prop_assert!(seen_rows.insert(s.transaction_id));
            }
        }

        #[test]
        fn explained_payout_splits_always_sum_to_deposit(
            payments_spec in prop::collection::vec((100i64..=100_000, 0i64..=500, any::<bool>()), 1..6),
            extra_fees in prop::collection::vec(1i64..=500, 0..3),
        ) {
            let mut bts = Vec::new();
            let mut map = HashMap::new();
            let mut deposit: i64 = 0;

            for (i, (gross, fee, unbooked)) in payments_spec.into_iter().enumerate() {
                let fee = fee.min(gross - 1);
                let net = gross - fee;
                deposit += net;
                let intent = format!("pi_{i}");
                let clearing_amt = if unbooked { gross } else { net };
                bts.push(bt("payment", gross, fee, Some(&intent)));
                let (k, v) = awaiting(&intent, clearing_amt, true);
                map.insert(k, v);
            }
            for (i, ef) in extra_fees.into_iter().enumerate() {
                deposit -= ef;
                bts.push(StripeBalanceTransaction {
                    id: format!("txn_fee_{i}"),
                    kind: if i % 2 == 0 { "stripe_fee".into() } else { "stripe_fx_fee".into() },
                    amount_cents: Cents(-ef),
                    fee_cents: Cents::ZERO,
                    net_cents: Cents(-ef),
                    payment_intent_id: None,
                });
            }
            prop_assume!(deposit > 0);
            bts.insert(0, bt("payout", -deposit, 0, None));

            let p = payout("po_prop", deposit, 7);
            let explained = explain_payout(&p, Cents(deposit), &bts, &map).unwrap();
            prop_assert_eq!(explained.total_clearing_cents.0 + explained.fee_split_cents.0, deposit);
            let sum_per_payment: i64 = explained.payments.iter().map(|p| p.clearing_amount_cents.0).sum();
            prop_assert_eq!(sum_per_payment, explained.total_clearing_cents.0);
        }
    }
}

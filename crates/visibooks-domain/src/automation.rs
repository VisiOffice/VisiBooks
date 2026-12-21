//! Pure post-import automation pipeline definitions, autopilot phases, and
//! automation statistics calculations.
//!
//! No I/O, no clock, no database. Everything here is deterministic and tested
//! without Postgres.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Ordered steps of the post-import automation pipeline (issue #55).
///
/// Each step operates only on pending rows not yet claimed by an earlier step
/// or held for overlap review. Step 4 from legacy Rails (single-customer
/// Rentvine payment-gateway deposit explanation) is intentionally not carried
/// over.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PipelineStep {
    /// Step 1: Transfer matching (suggests pairs). Seam for #57.
    TransferMatching,
    /// Step 2: Printed-check auto-match. Seam until checks exist in the ledger.
    PrintedCheckMatch,
    /// Step 3: Active loan scheduled payment exact-tie auto-match.
    LoanPaymentMatch,
    /// Step 4 (Rails step 5): Stripe Connect payout settlement (issue #59).
    StripePayoutSettle,
    /// Step 5 (Rails step 6): Active `auto_apply` categorization rules, oldest first.
    AutoApplyRules,
    /// Step 6 (Rails step 7): Eligible merchant mappings (without re-learning).
    MerchantMappings,
    /// Step 7 (Rails step 8): Batch AI categorization enqueue. Seam for #54.
    AiBatchCategorize,
}

impl PipelineStep {
    pub const fn as_str(self) -> &'static str {
        match self {
            PipelineStep::TransferMatching => "transfer_matching",
            PipelineStep::PrintedCheckMatch => "printed_check_match",
            PipelineStep::LoanPaymentMatch => "loan_payment_match",
            PipelineStep::StripePayoutSettle => "stripe_payout_settle",
            PipelineStep::AutoApplyRules => "auto_apply_rules",
            PipelineStep::MerchantMappings => "merchant_mappings",
            PipelineStep::AiBatchCategorize => "ai_batch_categorize",
        }
    }

    /// True when this step is implemented; false when it is a marked seam
    /// awaiting a sibling feature.
    pub const fn is_implemented(self) -> bool {
        matches!(
            self,
            PipelineStep::LoanPaymentMatch
                | PipelineStep::StripePayoutSettle
                | PipelineStep::AutoApplyRules
                | PipelineStep::MerchantMappings
        )
    }
}

/// The canonical, explicit order of the post-import automation pipeline.
pub const POST_IMPORT_PIPELINE: &[PipelineStep] = &[
    PipelineStep::TransferMatching,
    PipelineStep::PrintedCheckMatch,
    PipelineStep::LoanPaymentMatch,
    PipelineStep::StripePayoutSettle,
    PipelineStep::AutoApplyRules,
    PipelineStep::MerchantMappings,
    PipelineStep::AiBatchCategorize,
];

/// Ordered phases of the nightly autopilot pass for one company (issue #55).
///
/// Legacy Rails phase 4 (vendor statement AP autopilot) is intentionally not
/// carried over.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutopilotPhase {
    /// Phase 1: Re-run transfer matching and confirm unambiguous pairs. Seam for #57.
    TransferConfirm,
    /// Phase 2: Settle clearing when one pending row and one waiting payment
    /// are unique candidates for each other to the cent. Seam for clearing.
    ClearingSettle,
    /// Phase 3: Run the full post-import pipeline over the entire pending backlog.
    PostImportBacklog,
}

impl AutopilotPhase {
    pub const fn as_str(self) -> &'static str {
        match self {
            AutopilotPhase::TransferConfirm => "transfer_confirm",
            AutopilotPhase::ClearingSettle => "clearing_settle",
            AutopilotPhase::PostImportBacklog => "post_import_backlog",
        }
    }

    pub const fn is_implemented(self) -> bool {
        matches!(self, AutopilotPhase::PostImportBacklog)
    }
}

/// The canonical, explicit order of nightly autopilot phases.
pub const AUTOPILOT_PHASES: &[AutopilotPhase] = &[
    AutopilotPhase::TransferConfirm,
    AutopilotPhase::ClearingSettle,
    AutopilotPhase::PostImportBacklog,
];

/// Aggregate import statistics for a time window (`last_30d` or `all_time`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImportWindowStats {
    pub imports: i64,
    pub imported: i64,
    pub auto_applied: i64,
    pub merchant_applied: i64,
    pub avg_auto_pct: f64,
}

impl Default for ImportWindowStats {
    fn default() -> Self {
        Self {
            imports: 0,
            imported: 0,
            auto_applied: 0,
            merchant_applied: 0,
            avg_auto_pct: 0.0,
        }
    }
}

/// Current inbox coverage snapshot for `automation.stats`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CurrentInboxStats {
    pub pending_count: i64,
    pub total_transactions: i64,
    pub auto_handled_pct: f64,
}

/// Full response payload for `automation.stats` (issue #65).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AutomationStats {
    pub last_30d: ImportWindowStats,
    pub all_time: ImportWindowStats,
    pub current: CurrentInboxStats,
    pub last_inbox_zero_at: Option<DateTime<Utc>>,
    pub last_import_at: Option<DateTime<Utc>>,
}

/// Computes `(handled / total) * 100` rounded half-up to 1 decimal place using
/// exact integer arithmetic, clamped to `0.0..=100.0`. Returns `0.0` when
/// `total == 0`.
pub fn auto_handled_pct(handled: u64, total: u64) -> f64 {
    if total == 0 {
        return 0.0;
    }
    let clamped = handled.min(total);
    let num = u128::from(clamped) * 1000 + (u128::from(total) / 2);
    let tenths = num / u128::from(total);
    (tenths as f64) / 10.0
}

/// Rounds a floating-point percentage (such as an SQL `AVG`) to 1 decimal
/// place (half-away-from-zero, matching Ruby `Float#round(1)`), normalizing
/// `-0.0` and non-finite inputs to `0.0`.
pub fn round_one_decimal(value: f64) -> f64 {
    if !value.is_finite() {
        return 0.0;
    }
    let rounded = (value * 10.0).round() / 10.0;
    if rounded == 0.0 { 0.0 } else { rounded }
}

/// Builds the `current` inbox stats block from raw counts.
///
/// `auto_handled_pct` is the share of all imported transactions that are no
/// longer `pending`, rounded to 1 decimal place (`0.0` when no transactions
/// exist).
pub fn build_current_inbox_stats(pending_count: i64, total_transactions: i64) -> CurrentInboxStats {
    let pending = pending_count.max(0);
    let total = total_transactions.max(0);
    let handled = total.saturating_sub(pending) as u64;
    CurrentInboxStats {
        pending_count: pending,
        total_transactions: total,
        auto_handled_pct: auto_handled_pct(handled, total as u64),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn post_import_pipeline_order_matches_issue_55_spec() {
        let names: Vec<&str> = POST_IMPORT_PIPELINE.iter().map(|s| s.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "transfer_matching",
                "printed_check_match",
                "loan_payment_match",
                "stripe_payout_settle",
                "auto_apply_rules",
                "merchant_mappings",
                "ai_batch_categorize",
            ]
        );
        // Loans must precede rules; rules must precede merchant mappings;
        // merchant mappings must precede AI batch.
        let pos = |step: PipelineStep| POST_IMPORT_PIPELINE.iter().position(|&s| s == step).unwrap();
        assert!(pos(PipelineStep::TransferMatching) < pos(PipelineStep::PrintedCheckMatch));
        assert!(pos(PipelineStep::PrintedCheckMatch) < pos(PipelineStep::LoanPaymentMatch));
        assert!(pos(PipelineStep::LoanPaymentMatch) < pos(PipelineStep::StripePayoutSettle));
        assert!(pos(PipelineStep::StripePayoutSettle) < pos(PipelineStep::AutoApplyRules));
        assert!(pos(PipelineStep::AutoApplyRules) < pos(PipelineStep::MerchantMappings));
        assert!(pos(PipelineStep::MerchantMappings) < pos(PipelineStep::AiBatchCategorize));
    }

    #[test]
    fn autopilot_phase_order_matches_issue_55_spec() {
        let names: Vec<&str> = AUTOPILOT_PHASES.iter().map(|p| p.as_str()).collect();
        assert_eq!(
            names,
            vec!["transfer_confirm", "clearing_settle", "post_import_backlog"]
        );
    }

    #[test]
    fn auto_handled_pct_handles_zero_boundaries_and_half_up_rounding() {
        assert_eq!(auto_handled_pct(0, 0), 0.0);
        assert_eq!(auto_handled_pct(5, 0), 0.0);
        assert_eq!(auto_handled_pct(0, 10), 0.0);
        assert_eq!(auto_handled_pct(10, 10), 100.0);
        assert_eq!(auto_handled_pct(15, 10), 100.0);
        assert_eq!(auto_handled_pct(1, 3), 33.3);
        assert_eq!(auto_handled_pct(2, 3), 66.7);
        assert_eq!(auto_handled_pct(1, 2000), 0.1);
        assert_eq!(auto_handled_pct(3, 2000), 0.2);
        assert_eq!(auto_handled_pct(1, 40), 2.5);
    }

    #[test]
    fn round_one_decimal_handles_special_values() {
        assert_eq!(round_one_decimal(0.0), 0.0);
        assert_eq!(round_one_decimal(-0.0), 0.0);
        assert!(!round_one_decimal(-0.0).is_sign_negative());
        assert_eq!(round_one_decimal(f64::NAN), 0.0);
        assert_eq!(round_one_decimal(f64::INFINITY), 0.0);
        assert_eq!(round_one_decimal(66.6666), 66.7);
        assert_eq!(round_one_decimal(33.3333), 33.3);
        assert_eq!(round_one_decimal(50.05), 50.1);
    }

    #[test]
    fn current_inbox_stats_matches_rails_formula() {
        let empty = build_current_inbox_stats(0, 0);
        assert_eq!(empty.pending_count, 0);
        assert_eq!(empty.total_transactions, 0);
        assert_eq!(empty.auto_handled_pct, 0.0);

        let partial = build_current_inbox_stats(1, 3);
        assert_eq!(partial.pending_count, 1);
        assert_eq!(partial.total_transactions, 3);
        assert_eq!(partial.auto_handled_pct, 66.7);

        let inbox_zero = build_current_inbox_stats(0, 7);
        assert_eq!(inbox_zero.auto_handled_pct, 100.0);
    }

    proptest! {
        #[test]
        fn auto_handled_pct_is_bounded_and_monotonic(
            a in 0u64..100_000,
            b in 0u64..100_000,
            total in 1u64..100_000,
        ) {
            let pa = auto_handled_pct(a, total);
            let pb = auto_handled_pct(b, total);
            prop_assert!((0.0..=100.0).contains(&pa));
            prop_assert!((0.0..=100.0).contains(&pb));
            if a <= b {
                prop_assert!(pa <= pb);
            }
            // Exact tenths representation: multiplying by 10 is an integer.
            prop_assert_eq!((pa * 10.0).round(), pa * 10.0);
        }
    }
}

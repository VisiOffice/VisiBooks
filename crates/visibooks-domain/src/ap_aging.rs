//! Pure Accounts Payable (AP) aging calculation (issue #93).
//!
//! No I/O, no clock, no database. Buckets open bills as of a cutoff date for
//! one currency into `current`, `1-30`, `31-60`, `61-90`, and `91+` by days
//! past due, returning per-bill rows, per-bucket totals, and a grand total.

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::Cents;
use crate::bill::{self, BillValidationError};

/// Aging bucket for an open vendor bill by days past due.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ApAgingBucket {
    #[serde(rename = "current")]
    Current,
    #[serde(rename = "1-30")]
    Days1To30,
    #[serde(rename = "31-60")]
    Days31To60,
    #[serde(rename = "61-90")]
    Days61To90,
    #[serde(rename = "91+")]
    Days91Plus,
}

impl ApAgingBucket {
    pub const fn as_str(self) -> &'static str {
        match self {
            ApAgingBucket::Current => "current",
            ApAgingBucket::Days1To30 => "1-30",
            ApAgingBucket::Days31To60 => "31-60",
            ApAgingBucket::Days61To90 => "61-90",
            ApAgingBucket::Days91Plus => "91+",
        }
    }

    /// Classifies non-negative `days_past_due` into its standard AP aging bucket:
    /// `0` -> `current`, `1..=30` -> `1-30`, `31..=60` -> `31-60`,
    /// `61..=90` -> `61-90`, `91+` -> `91+`.
    pub const fn from_days_past_due(days_past_due: i64) -> Self {
        match days_past_due {
            ..=0 => ApAgingBucket::Current,
            1..=30 => ApAgingBucket::Days1To30,
            31..=60 => ApAgingBucket::Days31To60,
            61..=90 => ApAgingBucket::Days61To90,
            91.. => ApAgingBucket::Days91Plus,
        }
    }
}

/// Pure input describing one payable bill and its balance due as of `as_of`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApAgingBillInput {
    pub id: Uuid,
    pub bill_number: Option<String>,
    pub contact_id: Uuid,
    pub contact_name: String,
    pub issue_date: NaiveDate,
    pub due_date: NaiveDate,
    /// Accounting date the bill reached AP (`journal_entry.entry_date` when
    /// posted to the ledger, otherwise `issue_date`). Bills with
    /// `posted_on > as_of` are excluded from the report.
    pub posted_on: NaiveDate,
    pub currency: String,
    /// Remaining balance due as of `as_of` (after applications dated `<= as_of`).
    /// Bills with `balance_due_cents <= 0` are excluded.
    pub balance_due_cents: Cents,
}

/// One bill row inside an AP aging bucket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApAgingRow {
    pub id: Uuid,
    pub bill_number: Option<String>,
    pub contact_id: Uuid,
    pub contact_name: String,
    pub issue_date: NaiveDate,
    pub due_date: NaiveDate,
    pub balance_due_cents: Cents,
    pub days_past_due: i64,
}

/// Per-bucket bill rows matching the VisiBooks AP aging report shape.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApAgingBuckets {
    pub current: Vec<ApAgingRow>,
    #[serde(rename = "1-30")]
    pub days_1_30: Vec<ApAgingRow>,
    #[serde(rename = "31-60")]
    pub days_31_60: Vec<ApAgingRow>,
    #[serde(rename = "61-90")]
    pub days_61_90: Vec<ApAgingRow>,
    #[serde(rename = "91+")]
    pub days_91_plus: Vec<ApAgingRow>,
}

/// Per-bucket balance totals in minor units (`Cents`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApAgingTotals {
    pub current: Cents,
    #[serde(rename = "1-30")]
    pub days_1_30: Cents,
    #[serde(rename = "31-60")]
    pub days_31_60: Cents,
    #[serde(rename = "61-90")]
    pub days_61_90: Cents,
    #[serde(rename = "91+")]
    pub days_91_plus: Cents,
}

/// Complete pure AP aging report for one currency as of `as_of`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApAgingReport {
    pub as_of: NaiveDate,
    pub currency: String,
    pub buckets: ApAgingBuckets,
    pub totals: ApAgingTotals,
    pub grand_total: Cents,
    pub bill_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ApAgingError {
    #[error("currency must be a 3-letter ISO code (e.g. USD)")]
    InvalidCurrency,
    #[error("AP aging total overflowed Cents range")]
    AmountOverflow,
}

impl From<BillValidationError> for ApAgingError {
    fn from(_: BillValidationError) -> Self {
        ApAgingError::InvalidCurrency
    }
}

/// Computes the Accounts Payable aging report for `currency` as of `as_of`.
///
/// Rules:
/// - Normalizes `currency` to 3 uppercase ASCII letters (refuses invalid codes).
/// - Includes only bills whose currency matches (case-insensitively), whose
///   `posted_on <= as_of`, and whose `balance_due_cents > 0`.
/// - `days_past_due = max((as_of - due_date).num_days(), 0)`.
/// - Buckets: `current` (0), `1-30` (1..=30), `31-60` (31..=60),
///   `61-90` (61..=90), `91+` (>= 91).
/// - Within each bucket, rows are ordered deterministically by
///   `(due_date ASC, issue_date ASC, bill_number ASC, id ASC)`.
pub fn ap_aging(bills: &[ApAgingBillInput], as_of: NaiveDate, currency: &str) -> Result<ApAgingReport, ApAgingError> {
    let target_currency = bill::normalize_currency(Some(currency))?;

    let mut buckets = ApAgingBuckets::default();
    let mut totals = ApAgingTotals::default();
    let mut grand_total = Cents::ZERO;
    let mut bill_count = 0usize;

    for b in bills {
        if !b.balance_due_cents.is_positive() {
            continue;
        }
        if b.posted_on > as_of {
            continue;
        }
        if !b.currency.trim().eq_ignore_ascii_case(&target_currency) {
            continue;
        }

        let days_past_due = (as_of - b.due_date).num_days().max(0);
        let bucket = ApAgingBucket::from_days_past_due(days_past_due);

        let row = ApAgingRow {
            id: b.id,
            bill_number: b.bill_number.clone(),
            contact_id: b.contact_id,
            contact_name: b.contact_name.clone(),
            issue_date: b.issue_date,
            due_date: b.due_date,
            balance_due_cents: b.balance_due_cents,
            days_past_due,
        };

        let (bucket_rows, bucket_total) = match bucket {
            ApAgingBucket::Current => (&mut buckets.current, &mut totals.current),
            ApAgingBucket::Days1To30 => (&mut buckets.days_1_30, &mut totals.days_1_30),
            ApAgingBucket::Days31To60 => (&mut buckets.days_31_60, &mut totals.days_31_60),
            ApAgingBucket::Days61To90 => (&mut buckets.days_61_90, &mut totals.days_61_90),
            ApAgingBucket::Days91Plus => (&mut buckets.days_91_plus, &mut totals.days_91_plus),
        };

        *bucket_total = bucket_total
            .checked_add(b.balance_due_cents)
            .ok_or(ApAgingError::AmountOverflow)?;
        grand_total = grand_total
            .checked_add(b.balance_due_cents)
            .ok_or(ApAgingError::AmountOverflow)?;
        bucket_rows.push(row);
        bill_count += 1;
    }

    let sort_rows = |rows: &mut Vec<ApAgingRow>| {
        rows.sort_by(|a, b| {
            (a.due_date, a.issue_date, a.bill_number.as_deref(), a.id).cmp(&(
                b.due_date,
                b.issue_date,
                b.bill_number.as_deref(),
                b.id,
            ))
        });
    };
    sort_rows(&mut buckets.current);
    sort_rows(&mut buckets.days_1_30);
    sort_rows(&mut buckets.days_31_60);
    sort_rows(&mut buckets.days_61_90);
    sort_rows(&mut buckets.days_91_plus);

    Ok(ApAgingReport {
        as_of,
        currency: target_currency,
        buckets,
        totals,
        grand_total,
        bill_count,
    })
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use serde_json::json;

    use super::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    fn id(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn bill_row(
        n: u128,
        number: &str,
        vendor: &str,
        issue_date: NaiveDate,
        due_date: NaiveDate,
        currency: &str,
        balance: i64,
    ) -> ApAgingBillInput {
        ApAgingBillInput {
            id: id(n),
            bill_number: Some(number.to_owned()),
            contact_id: id(1000 + n),
            contact_name: vendor.to_owned(),
            issue_date,
            due_date,
            posted_on: issue_date,
            currency: currency.to_owned(),
            balance_due_cents: Cents(balance),
        }
    }

    #[test]
    fn empty_input_returns_zeroed_buckets_and_totals() {
        let report = ap_aging(&[], d(2026, 6, 15), "usd").unwrap();
        assert_eq!(report.as_of, d(2026, 6, 15));
        assert_eq!(report.currency, "USD");
        assert_eq!(report.grand_total, Cents::ZERO);
        assert_eq!(report.bill_count, 0);
        assert!(report.buckets.current.is_empty());
        assert!(report.buckets.days_1_30.is_empty());
        assert!(report.buckets.days_31_60.is_empty());
        assert!(report.buckets.days_61_90.is_empty());
        assert!(report.buckets.days_91_plus.is_empty());

        let v = serde_json::to_value(&report).unwrap();
        assert_eq!(
            v["totals"],
            json!({
                "current": 0,
                "1-30": 0,
                "31-60": 0,
                "61-90": 0,
                "91+": 0,
            })
        );
    }

    #[test]
    fn classifies_exact_bucket_boundaries_and_excludes_future_zero_and_other_currency() {
        let as_of = d(2026, 6, 15);
        let inputs = vec![
            // Future due date -> current (days_past_due = 0)
            bill_row(1, "BILL-00001", "Alpha", d(2026, 6, 1), d(2026, 7, 1), "USD", 10_000),
            // Due today -> current (0 days)
            bill_row(2, "BILL-00002", "Beta", d(2026, 5, 16), d(2026, 6, 15), "USD", 20_000),
            // 1 day past due -> 1-30
            bill_row(3, "BILL-00003", "Gamma", d(2026, 5, 15), d(2026, 6, 14), "USD", 30_000),
            // 30 days past due -> 1-30
            bill_row(4, "BILL-00004", "Delta", d(2026, 4, 16), d(2026, 5, 16), "USD", 40_000),
            // 31 days past due -> 31-60
            bill_row(
                5,
                "BILL-00005",
                "Epsilon",
                d(2026, 4, 15),
                d(2026, 5, 15),
                "USD",
                50_000,
            ),
            // 60 days past due -> 31-60
            bill_row(6, "BILL-00006", "Zeta", d(2026, 3, 17), d(2026, 4, 16), "USD", 60_000),
            // 61 days past due -> 61-90
            bill_row(7, "BILL-00007", "Eta", d(2026, 3, 16), d(2026, 4, 15), "USD", 70_000),
            // 90 days past due -> 61-90
            bill_row(8, "BILL-00008", "Theta", d(2026, 2, 15), d(2026, 3, 17), "USD", 80_000),
            // 91 days past due -> 91+
            bill_row(9, "BILL-00009", "Iota", d(2026, 2, 14), d(2026, 3, 16), "USD", 90_000),
            // 150 days past due -> 91+
            bill_row(
                10,
                "BILL-00010",
                "Kappa",
                d(2025, 12, 17),
                d(2026, 1, 16),
                "USD",
                100_000,
            ),
            // Excluded: posted after as_of
            bill_row(
                11,
                "BILL-00011",
                "Future",
                d(2026, 6, 16),
                d(2026, 7, 16),
                "USD",
                99_999,
            ),
            // Excluded: zero balance
            bill_row(12, "BILL-00012", "Paid", d(2026, 5, 1), d(2026, 5, 31), "USD", 0),
            // Excluded: negative balance
            bill_row(13, "BILL-00013", "Neg", d(2026, 5, 1), d(2026, 5, 31), "USD", -500),
            // Excluded: different currency
            bill_row(14, "BILL-00014", "Euro", d(2026, 5, 1), d(2026, 5, 31), "EUR", 77_777),
        ];

        let report = ap_aging(&inputs, as_of, "USD").unwrap();
        assert_eq!(report.bill_count, 10);
        assert_eq!(report.totals.current, Cents(30_000));
        assert_eq!(report.totals.days_1_30, Cents(70_000));
        assert_eq!(report.totals.days_31_60, Cents(110_000));
        assert_eq!(report.totals.days_61_90, Cents(150_000));
        assert_eq!(report.totals.days_91_plus, Cents(190_000));
        assert_eq!(report.grand_total, Cents(550_000));

        // Sorted oldest due_date first within each bucket.
        assert_eq!(report.buckets.current[0].id, id(2));
        assert_eq!(report.buckets.current[0].days_past_due, 0);
        assert_eq!(report.buckets.current[1].id, id(1));
        assert_eq!(report.buckets.current[1].days_past_due, 0);

        assert_eq!(report.buckets.days_1_30[0].id, id(4));
        assert_eq!(report.buckets.days_1_30[0].days_past_due, 30);
        assert_eq!(report.buckets.days_1_30[1].id, id(3));
        assert_eq!(report.buckets.days_1_30[1].days_past_due, 1);

        assert_eq!(report.buckets.days_31_60[0].id, id(6));
        assert_eq!(report.buckets.days_31_60[0].days_past_due, 60);
        assert_eq!(report.buckets.days_31_60[1].id, id(5));
        assert_eq!(report.buckets.days_31_60[1].days_past_due, 31);

        assert_eq!(report.buckets.days_61_90[0].id, id(8));
        assert_eq!(report.buckets.days_61_90[0].days_past_due, 90);
        assert_eq!(report.buckets.days_61_90[1].id, id(7));
        assert_eq!(report.buckets.days_61_90[1].days_past_due, 61);

        assert_eq!(report.buckets.days_91_plus[0].id, id(10));
        assert_eq!(report.buckets.days_91_plus[0].days_past_due, 150);
        assert_eq!(report.buckets.days_91_plus[1].id, id(9));
        assert_eq!(report.buckets.days_91_plus[1].days_past_due, 91);
    }

    #[test]
    fn refuses_invalid_currency_and_overflow() {
        assert_eq!(ap_aging(&[], d(2026, 6, 15), "US"), Err(ApAgingError::InvalidCurrency));
        assert_eq!(ap_aging(&[], d(2026, 6, 15), "123"), Err(ApAgingError::InvalidCurrency));

        let huge = vec![
            bill_row(1, "B1", "V", d(2026, 1, 1), d(2026, 1, 31), "USD", i64::MAX),
            bill_row(2, "B2", "V", d(2026, 1, 1), d(2026, 1, 31), "USD", 1),
        ];
        assert_eq!(ap_aging(&huge, d(2026, 2, 1), "USD"), Err(ApAgingError::AmountOverflow));
    }

    proptest! {
        #[test]
        fn bucket_totals_always_equal_row_sums_and_grand_total(
            rows in prop::collection::vec(
                (-60i64..200, -30i64..60, -100i64..1_000_000, prop_oneof![Just("USD"), Just("CAD"), Just("EUR")]),
                0..80,
            ),
        ) {
            let as_of = d(2026, 6, 15);
            let inputs: Vec<ApAgingBillInput> = rows
                .into_iter()
                .enumerate()
                .map(|(idx, (due_offset, post_offset, balance, currency))| {
                    let due_date = as_of - chrono::Duration::days(due_offset);
                    let posted_on = as_of + chrono::Duration::days(post_offset);
                    ApAgingBillInput {
                        id: id((idx as u128) + 1),
                        bill_number: Some(format!("BILL-{idx:05}")),
                        contact_id: id(10_000 + idx as u128),
                        contact_name: format!("Vendor {idx}"),
                        issue_date: posted_on,
                        due_date,
                        posted_on,
                        currency: currency.to_owned(),
                        balance_due_cents: Cents(balance),
                    }
                })
                .collect();

            let report = ap_aging(&inputs, as_of, "USD").unwrap();

            let sum_rows = |xs: &[ApAgingRow]| -> Cents {
                xs.iter().map(|r| r.balance_due_cents).sum()
            };
            prop_assert_eq!(report.totals.current, sum_rows(&report.buckets.current));
            prop_assert_eq!(report.totals.days_1_30, sum_rows(&report.buckets.days_1_30));
            prop_assert_eq!(report.totals.days_31_60, sum_rows(&report.buckets.days_31_60));
            prop_assert_eq!(report.totals.days_61_90, sum_rows(&report.buckets.days_61_90));
            prop_assert_eq!(report.totals.days_91_plus, sum_rows(&report.buckets.days_91_plus));

            let bucket_sum = report.totals.current
                + report.totals.days_1_30
                + report.totals.days_31_60
                + report.totals.days_61_90
                + report.totals.days_91_plus;
            prop_assert_eq!(report.grand_total, bucket_sum);

            let total_rows = report.buckets.current.len()
                + report.buckets.days_1_30.len()
                + report.buckets.days_31_60.len()
                + report.buckets.days_61_90.len()
                + report.buckets.days_91_plus.len();
            prop_assert_eq!(report.bill_count, total_rows);

            for r in &report.buckets.current {
                prop_assert_eq!(r.days_past_due, 0);
            }
            for r in &report.buckets.days_1_30 {
                prop_assert!((1..=30).contains(&r.days_past_due));
            }
            for r in &report.buckets.days_31_60 {
                prop_assert!((31..=60).contains(&r.days_past_due));
            }
            for r in &report.buckets.days_61_90 {
                prop_assert!((61..=90).contains(&r.days_past_due));
            }
            for r in &report.buckets.days_91_plus {
                prop_assert!(r.days_past_due >= 91);
            }
        }
    }
}

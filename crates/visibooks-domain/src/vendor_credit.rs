//! Pure vendor credit on account rules (issue #91).
//!
//! Money a vendor is holding that has not been spent against a bill: an
//! overpayment or duplicate payment. This is NOT a debit note (it overstates
//! no expense and posts nothing new to the ledger); it stays as a confirmed
//! vendor payment with an unapplied remainder (`amount_cents - applied_cents > 0`),
//! drawn down oldest-first (`paid_at`, then `id`) against future bills.
//! Pending and void vendor payments never count as credit on account.
//!
//! No I/O, no clock, no database.

use std::collections::BTreeMap;

use chrono::{DateTime, NaiveDate, Utc};
use serde::Serialize;
use serde_json::json;
use uuid::Uuid;

use crate::Cents;
use crate::invariants::{CHECK_VENDORS_HOLD_CREDIT, CheckFailure, CheckOutcome, Severity, format_dollars};
use crate::vendor_payment::{self, VendorPaymentMethod, VendorPaymentStatus};

/// Age threshold (in days) after which held vendor credit escalates from
/// `warning` to `critical` ("a refund nobody has asked for").
pub const CRITICAL_CREDIT_AGE_DAYS: i64 = 90;

/// Maximum number of vendors included in `vendors_hold_credit` failure evidence.
pub const MAX_EVIDENCE_VENDORS: usize = 25;

/// Raw confirmed (or unfiltered) vendor payment row paired with its active
/// applied total, loaded from storage in at most two queries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VendorCreditPaymentInput {
    pub vendor_payment_id: Uuid,
    pub contact_id: Uuid,
    pub contact_name: String,
    pub paid_at: DateTime<Utc>,
    pub amount_cents: Cents,
    pub applied_cents: Cents,
    pub currency: String,
    pub method: VendorPaymentMethod,
    pub status: VendorPaymentStatus,
    pub payment_reference: Option<String>,
    pub notes: Option<String>,
    pub duplicate_of_vendor_payment_id: Option<Uuid>,
}

/// One vendor payment holding a positive unapplied credit remainder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VendorCreditItem {
    pub vendor_payment_id: Uuid,
    pub contact_id: Uuid,
    pub contact_name: String,
    pub paid_at: DateTime<Utc>,
    pub paid_on: NaiveDate,
    pub amount_cents: Cents,
    pub applied_cents: Cents,
    pub unapplied_cents: Cents,
    pub currency: String,
    pub method: VendorPaymentMethod,
    pub status: VendorPaymentStatus,
    pub payment_reference: Option<String>,
    pub notes: Option<String>,
    pub duplicate_of_vendor_payment_id: Option<Uuid>,
}

/// One vendor's held credit rollup, with its source payments ordered oldest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VendorCreditSummary {
    pub contact_id: Uuid,
    pub vendor: String,
    pub credit_cents: Cents,
    pub oldest_paid_on: NaiveDate,
    pub age_days: i64,
    pub payments: Vec<VendorCreditItem>,
}

/// Company-wide (or single-vendor) credit on account rollup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CompanyVendorCredits {
    pub total_cents: Cents,
    pub vendors: Vec<VendorCreditSummary>,
}

/// One planned application from a vendor payment's unapplied credit to a bill.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct DrawDownAllocation {
    pub vendor_payment_id: Uuid,
    pub amount_cents: Cents,
    pub unapplied_before_cents: Cents,
    pub unapplied_after_cents: Cents,
}

/// Deterministic oldest-first draw-down plan against one bill.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DrawDownPlan {
    pub applied_cents: Cents,
    pub allocations: Vec<DrawDownAllocation>,
}

/// Filters to confirmed vendor payments with positive unapplied remainders,
/// ordered oldest first (`paid_at ASC`, then `vendor_payment_id ASC`).
/// Pending and void vendor payments are excluded.
pub fn available_credits(payments: &[VendorCreditPaymentInput]) -> Vec<VendorCreditItem> {
    let mut items: Vec<VendorCreditItem> = payments
        .iter()
        .filter(|p| p.status == VendorPaymentStatus::Confirmed)
        .filter_map(|p| {
            let unapplied = vendor_payment::unapplied_cents(p.amount_cents, p.applied_cents);
            if unapplied <= Cents::ZERO {
                return None;
            }
            Some(VendorCreditItem {
                vendor_payment_id: p.vendor_payment_id,
                contact_id: p.contact_id,
                contact_name: p.contact_name.clone(),
                paid_at: p.paid_at,
                paid_on: p.paid_at.date_naive(),
                amount_cents: p.amount_cents,
                applied_cents: p.applied_cents,
                unapplied_cents: unapplied,
                currency: p.currency.clone(),
                method: p.method,
                status: p.status,
                payment_reference: p.payment_reference.clone(),
                notes: p.notes.clone(),
                duplicate_of_vendor_payment_id: p.duplicate_of_vendor_payment_id,
            })
        })
        .collect();

    items.sort_by_key(|a| (a.paid_at, a.vendor_payment_id));
    items
}

/// Total unapplied credit across all confirmed payments in `payments`.
pub fn total_available(payments: &[VendorCreditPaymentInput]) -> Cents {
    available_credits(payments).iter().map(|i| i.unapplied_cents).sum()
}

/// Net amount still due to a vendor after applying credit on account:
/// `max(open_bills_balance - credit_on_account, 0)`.
pub fn net_due_cents(open_bills_balance: Cents, credit_on_account: Cents) -> Cents {
    Cents((open_bills_balance.0 - credit_on_account.0).max(0))
}

/// Groups available credits by vendor contact, preserving oldest-first payment
/// ordering within each vendor and sorting vendors largest-credit-first (tie-
/// broken by oldest credit date, then contact id).
pub fn summarize_by_vendor(payments: &[VendorCreditPaymentInput], as_of: NaiveDate) -> CompanyVendorCredits {
    let items = available_credits(payments);
    let mut by_contact: BTreeMap<Uuid, Vec<VendorCreditItem>> = BTreeMap::new();
    for item in items {
        by_contact.entry(item.contact_id).or_default().push(item);
    }

    let mut vendors: Vec<VendorCreditSummary> = by_contact
        .into_iter()
        .map(|(contact_id, mut list)| {
            list.sort_by_key(|a| (a.paid_at, a.vendor_payment_id));
            let vendor = list[0].contact_name.clone();
            let credit_cents: Cents = list.iter().map(|i| i.unapplied_cents).sum();
            let oldest_paid_on = list.iter().map(|i| i.paid_on).min().expect("non-empty group");
            let age_days = (as_of - oldest_paid_on).num_days();
            VendorCreditSummary {
                contact_id,
                vendor,
                credit_cents,
                oldest_paid_on,
                age_days,
                payments: list,
            }
        })
        .collect();

    vendors.sort_by(|a, b| {
        b.credit_cents
            .cmp(&a.credit_cents)
            .then_with(|| a.oldest_paid_on.cmp(&b.oldest_paid_on))
            .then_with(|| a.contact_id.cmp(&b.contact_id))
    });

    let total_cents: Cents = vendors.iter().map(|v| v.credit_cents).sum();
    CompanyVendorCredits { total_cents, vendors }
}

/// Plans how to draw down available credits against a single bill oldest-first
/// (`paid_at ASC`, then `vendor_payment_id ASC`), stopping at
/// `min(bill_balance_due, limit_cents)` so it never over-applies.
pub fn plan_draw_down(
    bill_balance_due: Cents,
    limit_cents: Option<Cents>,
    available: &[VendorCreditItem],
) -> DrawDownPlan {
    let cap = match limit_cents {
        Some(limit) => Cents(bill_balance_due.0.min(limit.0)),
        None => bill_balance_due,
    };
    if cap <= Cents::ZERO {
        return DrawDownPlan {
            applied_cents: Cents::ZERO,
            allocations: Vec::new(),
        };
    }

    let mut ordered: Vec<&VendorCreditItem> = available.iter().filter(|i| i.unapplied_cents > Cents::ZERO).collect();
    ordered.sort_by_key(|a| (a.paid_at, a.vendor_payment_id));

    let mut remaining = cap;
    let mut applied = Cents::ZERO;
    let mut allocations = Vec::new();

    for item in ordered {
        if remaining <= Cents::ZERO {
            break;
        }
        let take = Cents(item.unapplied_cents.0.min(remaining.0));
        if take <= Cents::ZERO {
            continue;
        }
        allocations.push(DrawDownAllocation {
            vendor_payment_id: item.vendor_payment_id,
            amount_cents: take,
            unapplied_before_cents: item.unapplied_cents,
            unapplied_after_cents: Cents(item.unapplied_cents.0 - take.0),
        });
        applied = Cents(applied.0 + take.0);
        remaining = Cents(remaining.0 - take.0);
    }

    DrawDownPlan {
        applied_cents: applied,
        allocations,
    }
}

/// `vendors_hold_credit` invariant check (issue #91):
/// lists every vendor holding unapplied credit on account (total, oldest paid
/// date, age in days, and each source payment with reference, amount, unapplied
/// remainder, and duplicate link).
///
/// Severity is `warning`, escalating to `critical` once the oldest held credit
/// is over 90 days old ("a refund nobody has asked for").
pub fn check_vendors_hold_credit(summary: &CompanyVendorCredits) -> CheckOutcome {
    if summary.vendors.is_empty() {
        return CheckOutcome::Passed;
    }

    let max_age_days = summary.vendors.iter().map(|v| v.age_days).max().unwrap_or(0);
    let severity = if max_age_days > CRITICAL_CREDIT_AGE_DAYS {
        Severity::Critical
    } else {
        Severity::Warning
    };

    let evidence_vendors: Vec<_> = summary
        .vendors
        .iter()
        .take(MAX_EVIDENCE_VENDORS)
        .map(|v| {
            let payments: Vec<_> = v
                .payments
                .iter()
                .map(|p| {
                    json!({
                        "vendor_payment_id": p.vendor_payment_id,
                        "paid_at": p.paid_on.to_string(),
                        "reference": p.payment_reference,
                        "amount_minor": p.amount_cents,
                        "unapplied_minor": p.unapplied_cents,
                        "duplicate_of_vendor_payment_id": p.duplicate_of_vendor_payment_id,
                    })
                })
                .collect();
            json!({
                "contact_id": v.contact_id,
                "vendor": v.vendor,
                "credit_minor": v.credit_cents,
                "oldest_paid_at": v.oldest_paid_on.to_string(),
                "age_days": v.age_days,
                "payments": payments,
            })
        })
        .collect();

    CheckOutcome::failed(CheckFailure {
        check: CHECK_VENDORS_HOLD_CREDIT.to_owned(),
        severity,
        summary: format!(
            "{} vendor(s) are holding {} of this entity's money",
            summary.vendors.len(),
            format_dollars(summary.total_cents)
        ),
        evidence: json!({
            "total_minor": summary.total_cents,
            "vendors": evidence_vendors,
        }),
        fix_hint: "Each is a payment that exceeded what it settled. It is not a reconciling item — the ledger \
                   relieved the payable when the cash left. Draw it down against the vendor's next bill \
                   (vendor_credit.draw_down or apply_vendor_payment with vendor_payment_id), or ask the vendor \
                   for a refund. Credit older than three months is a refund nobody has asked for."
            .to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use proptest::prelude::*;

    fn id(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn dt(y: i32, m: u32, d: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, 0, 0, 0).unwrap()
    }

    fn date(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    fn payment(
        pid: u128,
        cid: u128,
        name: &str,
        paid_at: DateTime<Utc>,
        amount: i64,
        applied: i64,
        status: VendorPaymentStatus,
    ) -> VendorCreditPaymentInput {
        VendorCreditPaymentInput {
            vendor_payment_id: id(pid),
            contact_id: id(cid),
            contact_name: name.to_owned(),
            paid_at,
            amount_cents: Cents(amount),
            applied_cents: Cents(applied),
            currency: "USD".to_owned(),
            method: VendorPaymentMethod::Other,
            status,
            payment_reference: Some(format!("REF-{pid}")),
            notes: None,
            duplicate_of_vendor_payment_id: None,
        }
    }

    #[test]
    fn available_credits_filters_pending_void_and_fully_applied_and_orders_oldest_first() {
        let rows = vec![
            payment(
                3,
                10,
                "Northwind",
                dt(2026, 8, 6),
                310_000,
                255_000,
                VendorPaymentStatus::Confirmed,
            ),
            payment(
                2,
                10,
                "Northwind",
                dt(2026, 5, 1),
                30_000,
                0,
                VendorPaymentStatus::Confirmed,
            ),
            payment(
                1,
                10,
                "Northwind",
                dt(2026, 5, 1),
                20_000,
                0,
                VendorPaymentStatus::Confirmed,
            ),
            payment(
                6,
                10,
                "Northwind",
                dt(2026, 4, 15),
                25_000,
                0,
                VendorPaymentStatus::Pending,
            ),
            payment(4, 10, "Northwind", dt(2026, 4, 1), 50_000, 0, VendorPaymentStatus::Void),
            payment(
                5,
                10,
                "Northwind",
                dt(2026, 4, 2),
                100_000,
                100_000,
                VendorPaymentStatus::Confirmed,
            ),
        ];

        let credits = available_credits(&rows);
        assert_eq!(credits.len(), 3);
        // Pending (id 6) and void (id 4) are excluded; same paid_at breaks ties by vendor_payment_id ascending.
        assert_eq!(credits[0].vendor_payment_id, id(1));
        assert_eq!(credits[0].unapplied_cents, Cents(20_000));
        assert_eq!(credits[1].vendor_payment_id, id(2));
        assert_eq!(credits[1].unapplied_cents, Cents(30_000));
        assert_eq!(credits[2].vendor_payment_id, id(3));
        assert_eq!(credits[2].unapplied_cents, Cents(55_000));
        assert_eq!(total_available(&rows), Cents(105_000));
    }

    #[test]
    fn plan_draw_down_spends_oldest_first_and_respects_balance_and_limit() {
        let rows = vec![
            payment(
                2,
                10,
                "Northwind",
                dt(2026, 6, 1),
                20_000,
                0,
                VendorPaymentStatus::Confirmed,
            ),
            payment(
                1,
                10,
                "Northwind",
                dt(2026, 5, 1),
                20_000,
                0,
                VendorPaymentStatus::Confirmed,
            ),
        ];
        let available = available_credits(&rows);

        // Combines several credits oldest first.
        let plan = plan_draw_down(Cents(35_000), None, &available);
        assert_eq!(plan.applied_cents, Cents(35_000));
        assert_eq!(plan.allocations.len(), 2);
        assert_eq!(plan.allocations[0].vendor_payment_id, id(1));
        assert_eq!(plan.allocations[0].amount_cents, Cents(20_000));
        assert_eq!(plan.allocations[0].unapplied_after_cents, Cents(0));
        assert_eq!(plan.allocations[1].vendor_payment_id, id(2));
        assert_eq!(plan.allocations[1].amount_cents, Cents(15_000));
        assert_eq!(plan.allocations[1].unapplied_after_cents, Cents(5_000));

        // Respects explicit limit_cents lower than bill balance.
        let limited = plan_draw_down(Cents(35_000), Some(Cents(12_000)), &available);
        assert_eq!(limited.applied_cents, Cents(12_000));
        assert_eq!(limited.allocations.len(), 1);
        assert_eq!(limited.allocations[0].vendor_payment_id, id(1));

        // Empty when bill balance is zero or no credits exist.
        assert_eq!(plan_draw_down(Cents::ZERO, None, &available).applied_cents, Cents::ZERO);
        assert_eq!(plan_draw_down(Cents(200_000), None, &[]).applied_cents, Cents::ZERO);
    }

    #[test]
    fn vendors_hold_credit_invariant_passes_warns_and_escalates_over_90_days() {
        let empty = summarize_by_vendor(&[], date(2026, 9, 1));
        assert_eq!(check_vendors_hold_credit(&empty), CheckOutcome::Passed);

        let mut p1 = payment(
            101,
            10,
            "Northwind",
            dt(2026, 6, 3),
            310_000,
            255_000,
            VendorPaymentStatus::Confirmed,
        );
        p1.duplicate_of_vendor_payment_id = Some(id(100));
        let p2 = payment(
            102,
            20,
            "Acme",
            dt(2026, 8, 1),
            100_000,
            0,
            VendorPaymentStatus::Confirmed,
        );

        // Exactly 90 days old (2026-06-03 -> 2026-09-01 = 90 days): WARNING.
        let at_90 = summarize_by_vendor(&[p1.clone(), p2.clone()], date(2026, 9, 1));
        assert_eq!(at_90.vendors[0].vendor, "Acme"); // $1,000 > $550
        assert_eq!(at_90.vendors[1].vendor, "Northwind");
        assert_eq!(at_90.vendors[1].age_days, 90);
        let CheckOutcome::Failed(failures) = check_vendors_hold_credit(&at_90) else {
            panic!("expected warning at 90 days");
        };
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].check, CHECK_VENDORS_HOLD_CREDIT);
        assert_eq!(failures[0].severity, Severity::Warning);
        assert_eq!(
            failures[0].summary,
            "2 vendor(s) are holding $1550.00 of this entity's money"
        );
        assert_eq!(failures[0].evidence["total_minor"], 155_000);
        assert_eq!(
            failures[0].evidence["vendors"][1]["payments"][0]["duplicate_of_vendor_payment_id"],
            id(100).to_string()
        );

        // 91 days old (2026-06-03 -> 2026-09-02 = 91 days): CRITICAL.
        let at_91 = summarize_by_vendor(&[p1, p2], date(2026, 9, 2));
        let CheckOutcome::Failed(failures) = check_vendors_hold_credit(&at_91) else {
            panic!("expected critical at 91 days");
        };
        assert_eq!(failures[0].severity, Severity::Critical);
    }

    #[test]
    fn net_due_never_goes_negative() {
        assert_eq!(net_due_cents(Cents(251_200), Cents(55_000)), Cents(196_200));
        assert_eq!(net_due_cents(Cents(10_000), Cents(50_000)), Cents::ZERO);
    }

    proptest! {
        #[test]
        fn draw_down_invariants_hold(
            bill_balance in 0i64..1_000_000,
            limit in prop::option::of(0i64..1_000_000),
            raw_credits in prop::collection::vec((1u32..=28, 1i64..200_000), 0..10),
        ) {
            let items: Vec<VendorCreditItem> = raw_credits
                .iter()
                .enumerate()
                .map(|(idx, (day, amt))| VendorCreditItem {
                    vendor_payment_id: id((idx as u128) + 1),
                    contact_id: id(10),
                    contact_name: "Vendor".to_owned(),
                    paid_at: dt(2026, 5, *day),
                    paid_on: date(2026, 5, *day),
                    amount_cents: Cents(*amt),
                    applied_cents: Cents::ZERO,
                    unapplied_cents: Cents(*amt),
                    currency: "USD".to_owned(),
                    method: VendorPaymentMethod::Other,
                    status: VendorPaymentStatus::Confirmed,
                    payment_reference: None,
                    notes: None,
                    duplicate_of_vendor_payment_id: None,
                })
                .collect();

            let total_avail: i64 = items.iter().map(|i| i.unapplied_cents.0).sum();
            let cap = match limit {
                Some(l) => bill_balance.min(l).max(0),
                None => bill_balance.max(0),
            };
            let expected = total_avail.min(cap);

            let plan = plan_draw_down(Cents(bill_balance), limit.map(Cents), &items);
            let sum_alloc: i64 = plan.allocations.iter().map(|a| a.amount_cents.0).sum();

            prop_assert_eq!(plan.applied_cents.0, expected);
            prop_assert_eq!(sum_alloc, plan.applied_cents.0);
            prop_assert!(plan.applied_cents.0 <= bill_balance.max(0));
            if let Some(l) = limit {
                prop_assert!(plan.applied_cents.0 <= l.max(0));
            }
            for a in &plan.allocations {
                prop_assert!(a.amount_cents > Cents::ZERO);
                prop_assert_eq!(a.unapplied_before_cents - a.amount_cents, a.unapplied_after_cents);
                prop_assert!(a.unapplied_after_cents >= Cents::ZERO);
            }
            // All allocations before the last must completely exhaust their payment.
            if plan.allocations.len() > 1 {
                for a in &plan.allocations[..plan.allocations.len() - 1] {
                    prop_assert_eq!(a.unapplied_after_cents, Cents::ZERO);
                }
            }
        }
    }
}

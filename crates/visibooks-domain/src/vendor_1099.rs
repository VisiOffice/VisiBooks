//! Pure 1099-NEC vendor payment report rules (issue #94).
//!
//! No I/O, no clock, no database.
//!
//! Implements the conservative 1099 reporting rules:
//! - Only contacts flagged `is_1099_eligible = true` are included.
//! - Only active bill applications belonging to confirmed, non-card vendor
//!   payments whose `paid_at` falls within the target UTC calendar year are
//!   evaluated. Pending and void payments are excluded, and credit card
//!   payments are excluded per IRS 1099-K rules.
//! - Explicit all-lines rule ([`ALL_LINES_REPORTABLE_RULE`]): a bill is counted
//!   if and only if it has at least one line AND every line hits an account
//!   with `is_1099_reportable = true`. A mixed-account bill (with even one
//!   non-reportable or unmapped line) is excluded in full rather than prorated,
//!   and is returned in `excluded_bills` with its machine-readable reason code,
//!   human-readable explanation, and non-reportable accounts so a person can
//!   review what was left out.
//! - Tax IDs are always masked via [`mask_optional_tax_id`]; a full tax ID is
//!   never returned in report output.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::{DateTime, Datelike, NaiveDate, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::Cents;
use crate::contact::mask_optional_tax_id;
use crate::payment::ApplicationStatus;
use crate::vendor_payment::{VendorPaymentMethod, VendorPaymentStatus};

/// IRS Form 1099 box reported for nonemployee compensation.
pub const FORM_1099_BOX_NEC: &str = "NEC";

/// Stable identifier for the conservative all-lines bill eligibility rule.
pub const ALL_LINES_REPORTABLE_RULE: &str = "all_bill_lines_1099_reportable";

/// Minimum supported calendar year for `report.vendor_1099`.
pub const MIN_REPORT_YEAR: i32 = 1900;

/// Maximum supported calendar year for `report.vendor_1099`.
pub const MAX_REPORT_YEAR: i32 = 2100;

/// Domain errors for the 1099 vendor payment report.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum Vendor1099Error {
    #[error("year must be between {MIN_REPORT_YEAR} and {MAX_REPORT_YEAR}, got {0}")]
    InvalidYear(i32),
    #[error("1099 report total overflowed Cents range")]
    AmountOverflow,
}

/// Validates that `year` lies within `[MIN_REPORT_YEAR, MAX_REPORT_YEAR]`.
pub fn validate_year(year: i32) -> Result<i32, Vendor1099Error> {
    if (MIN_REPORT_YEAR..=MAX_REPORT_YEAR).contains(&year) {
        Ok(year)
    } else {
        Err(Vendor1099Error::InvalidYear(year))
    }
}

/// Returns the half-open UTC timestamp bounds `[start, end_exclusive)` covering
/// all instants in calendar `year`.
pub fn year_utc_bounds(year: i32) -> Result<(DateTime<Utc>, DateTime<Utc>), Vendor1099Error> {
    let year = validate_year(year)?;
    let start_date = NaiveDate::from_ymd_opt(year, 1, 1).ok_or(Vendor1099Error::InvalidYear(year))?;
    let end_date = NaiveDate::from_ymd_opt(year + 1, 1, 1).ok_or(Vendor1099Error::InvalidYear(year))?;
    let start = Utc.from_utc_datetime(&start_date.and_hms_opt(0, 0, 0).expect("midnight is valid"));
    let end_exclusive = Utc.from_utc_datetime(&end_date.and_hms_opt(0, 0, 0).expect("midnight is valid"));
    Ok((start, end_exclusive))
}

/// Explicit payment method rule: card payments are excluded from Form 1099-NEC
/// (they are reported by the payment settlement entity on Form 1099-K).
pub const fn is_payment_method_1099_reportable(method: VendorPaymentMethod) -> bool {
    !matches!(method, VendorPaymentMethod::Card)
}

/// Explicit payment eligibility rule: a vendor payment contributes to `year`
/// only when it is confirmed, paid by a non-card method, and its `paid_at`
/// timestamp falls in calendar `year` (UTC). Pending and void payments do not
/// count.
pub fn is_payment_eligible_for_1099(
    status: VendorPaymentStatus,
    method: VendorPaymentMethod,
    paid_at: DateTime<Utc>,
    year: i32,
) -> bool {
    matches!(status, VendorPaymentStatus::Confirmed)
        && is_payment_method_1099_reportable(method)
        && paid_at.year() == year
}

/// One line of a vendor bill evaluated by [`evaluate_bill_all_lines_rule`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BillLine1099Input {
    pub account_id: Option<Uuid>,
    pub account_number: Option<String>,
    pub account_name: Option<String>,
    pub is_1099_reportable: bool,
}

/// Reference to a non-reportable (or missing) account that caused a bill to be
/// excluded by [`evaluate_bill_all_lines_rule`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ExcludedAccountRef {
    pub account_id: Option<Uuid>,
    pub account_number: Option<String>,
    pub account_name: Option<String>,
}

/// Machine-readable reason why a bill paid by an eligible vendor payment was
/// excluded under [`ALL_LINES_REPORTABLE_RULE`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Bill1099ExclusionReason {
    /// Bill has both 1099-reportable and non-reportable (or unmapped) lines;
    /// the conservative all-lines rule excludes the entire bill rather than
    /// prorating.
    MixedAccountLines,
    /// None of the bill's lines hit a 1099-reportable account.
    NoReportableLines,
    /// Bill has zero lines.
    NoLines,
}

impl Bill1099ExclusionReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Bill1099ExclusionReason::MixedAccountLines => "mixed_account_lines",
            Bill1099ExclusionReason::NoReportableLines => "no_reportable_lines",
            Bill1099ExclusionReason::NoLines => "no_lines",
        }
    }
}

/// Outcome of evaluating a single bill against [`ALL_LINES_REPORTABLE_RULE`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Bill1099Eligibility {
    Reportable,
    Excluded {
        reason_code: Bill1099ExclusionReason,
        reason: String,
        reportable_line_count: usize,
        non_reportable_line_count: usize,
        total_line_count: usize,
        non_reportable_accounts: Vec<ExcludedAccountRef>,
    },
}

/// Explicit conservative all-lines rule ([`ALL_LINES_REPORTABLE_RULE`]):
///
/// A bill is 1099-reportable if and only if:
/// 1. It has at least one bill line, AND
/// 2. Every bill line references an account with `is_1099_reportable = true`
///    (lines with `account_id = None` are non-reportable).
///
/// Mixed-account bills are excluded in full rather than prorated, returning
/// [`Bill1099ExclusionReason::MixedAccountLines`] together with the
/// deduplicated non-reportable accounts for human review.
pub fn evaluate_bill_all_lines_rule(lines: &[BillLine1099Input]) -> Bill1099Eligibility {
    let total_line_count = lines.len();
    if total_line_count == 0 {
        return Bill1099Eligibility::Excluded {
            reason_code: Bill1099ExclusionReason::NoLines,
            reason: "Bill has no lines and cannot satisfy the all-lines 1099-reportable rule.".to_owned(),
            reportable_line_count: 0,
            non_reportable_line_count: 0,
            total_line_count: 0,
            non_reportable_accounts: Vec::new(),
        };
    }

    let mut reportable_line_count = 0usize;
    let mut non_reportable_line_count = 0usize;
    let mut non_reportable_accounts: BTreeSet<(Option<String>, Option<String>, Option<Uuid>)> = BTreeSet::new();

    for line in lines {
        if line.account_id.is_some() && line.is_1099_reportable {
            reportable_line_count += 1;
        } else {
            non_reportable_line_count += 1;
            non_reportable_accounts.insert((line.account_number.clone(), line.account_name.clone(), line.account_id));
        }
    }

    if non_reportable_line_count == 0 {
        return Bill1099Eligibility::Reportable;
    }

    let accounts: Vec<ExcludedAccountRef> = non_reportable_accounts
        .into_iter()
        .map(|(account_number, account_name, account_id)| ExcludedAccountRef {
            account_id,
            account_number,
            account_name,
        })
        .collect();

    if reportable_line_count > 0 {
        Bill1099Eligibility::Excluded {
            reason_code: Bill1099ExclusionReason::MixedAccountLines,
            reason: format!(
                "Excluded by conservative all-lines rule (not prorated): \
                 {non_reportable_line_count} of {total_line_count} bill line(s) \
                 do not hit a 1099-reportable account."
            ),
            reportable_line_count,
            non_reportable_line_count,
            total_line_count,
            non_reportable_accounts: accounts,
        }
    } else {
        Bill1099Eligibility::Excluded {
            reason_code: Bill1099ExclusionReason::NoReportableLines,
            reason: format!("None of the bill's {total_line_count} line(s) hit a 1099-reportable account."),
            reportable_line_count,
            non_reportable_line_count,
            total_line_count,
            non_reportable_accounts: accounts,
        }
    }
}

/// Contact input to [`vendor_1099_report`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Vendor1099ContactInput {
    pub contact_id: Uuid,
    pub contact_name: String,
    /// Raw stored tax ID; immediately masked by [`mask_optional_tax_id`] and
    /// never placed in report output.
    pub raw_tax_id: Option<String>,
    pub is_1099_eligible: bool,
}

/// Bill application input to [`vendor_1099_report`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Vendor1099ApplicationInput {
    pub application_id: Uuid,
    pub vendor_payment_id: Uuid,
    pub payment_contact_id: Uuid,
    pub payment_paid_at: DateTime<Utc>,
    pub payment_method: VendorPaymentMethod,
    pub payment_status: VendorPaymentStatus,
    pub application_status: ApplicationStatus,
    pub amount_cents: Cents,
    pub bill_id: Uuid,
    pub bill_number: Option<String>,
    pub bill_lines: Vec<BillLine1099Input>,
}

/// One vendor row in the 1099-NEC report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Vendor1099Row {
    pub contact_id: Uuid,
    pub contact_name: String,
    /// Masked tax ID (e.g. `"****6789"`), or `None` when absent/blank.
    /// Never contains an unmasked tax ID.
    pub tax_id: Option<String>,
    #[serde(rename = "box")]
    pub form_box: String,
    pub total_cents: Cents,
    pub bill_count: usize,
    pub excluded_bill_count: usize,
    pub excluded_cents: Cents,
}

/// One bill paid to a 1099-eligible vendor by a confirmed, non-card payment in
/// the target year that was excluded by [`ALL_LINES_REPORTABLE_RULE`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Excluded1099Bill {
    pub bill_id: Uuid,
    pub bill_number: Option<String>,
    pub contact_id: Uuid,
    pub contact_name: String,
    pub applied_cents: Cents,
    pub reason_code: Bill1099ExclusionReason,
    pub reason: String,
    pub reportable_line_count: usize,
    pub non_reportable_line_count: usize,
    pub total_line_count: usize,
    pub non_reportable_accounts: Vec<ExcludedAccountRef>,
}

/// Complete pure 1099-NEC vendor payment report for one calendar year.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Vendor1099Report {
    pub year: i32,
    pub rule: String,
    pub vendors: Vec<Vendor1099Row>,
    pub grand_total: Cents,
    pub total_bill_count: usize,
    pub excluded_bills: Vec<Excluded1099Bill>,
    pub excluded_total_cents: Cents,
}

struct BillAccumulator<'a> {
    bill_number: Option<&'a str>,
    lines: &'a [BillLine1099Input],
    applied_cents: Cents,
}

/// Computes the 1099-NEC vendor payment report for calendar `year`.
///
/// Every rule is enforced purely here (in addition to store-side SQL filters):
/// - Non-eligible contacts (`is_1099_eligible == false`) are ignored.
/// - Voided bill applications, pending or voided payments, card payments, and
///   payments outside `year` (UTC) are excluded.
/// - Active applications from eligible payments are grouped by `(vendor, bill)`
///   and evaluated with [`evaluate_bill_all_lines_rule`]:
///   - Reportable bills add their summed applied amount to the vendor's
///     `total_cents` and increment `bill_count` by 1 per distinct bill.
///   - Excluded bills are recorded in `excluded_bills` with their summed
///     applied amount, reason code, human-readable reason, line counts, and
///     non-reportable accounts.
/// - Vendor tax IDs are always masked via [`mask_optional_tax_id`].
/// - Vendors are ordered deterministically by
///   `(contact_name.to_lowercase(), contact_name, contact_id)`.
/// - Excluded bills are ordered deterministically by
///   `(contact_name.to_lowercase(), contact_name, bill_number, bill_id)`.
pub fn vendor_1099_report(
    contacts: &[Vendor1099ContactInput],
    applications: &[Vendor1099ApplicationInput],
    year: i32,
) -> Result<Vendor1099Report, Vendor1099Error> {
    let year = validate_year(year)?;

    let mut eligible_contacts: Vec<&Vendor1099ContactInput> = contacts.iter().filter(|c| c.is_1099_eligible).collect();
    eligible_contacts.sort_by(|a, b| {
        (a.contact_name.to_lowercase(), &a.contact_name, a.contact_id).cmp(&(
            b.contact_name.to_lowercase(),
            &b.contact_name,
            b.contact_id,
        ))
    });

    let eligible_ids: HashMap<Uuid, &Vendor1099ContactInput> =
        eligible_contacts.iter().map(|c| (c.contact_id, *c)).collect();

    // Group qualifying active applications by (contact_id, bill_id).
    let mut by_vendor_and_bill: HashMap<Uuid, BTreeMap<Uuid, BillAccumulator<'_>>> = HashMap::new();

    for app in applications {
        if app.application_status != ApplicationStatus::Active {
            continue;
        }
        if !eligible_ids.contains_key(&app.payment_contact_id) {
            continue;
        }
        if !is_payment_eligible_for_1099(app.payment_status, app.payment_method, app.payment_paid_at, year) {
            continue;
        }
        if !app.amount_cents.is_positive() {
            continue;
        }

        let bills_for_vendor = by_vendor_and_bill.entry(app.payment_contact_id).or_default();
        if let Some(acc) = bills_for_vendor.get_mut(&app.bill_id) {
            acc.applied_cents = acc
                .applied_cents
                .checked_add(app.amount_cents)
                .ok_or(Vendor1099Error::AmountOverflow)?;
        } else {
            bills_for_vendor.insert(
                app.bill_id,
                BillAccumulator {
                    bill_number: app.bill_number.as_deref(),
                    lines: &app.bill_lines,
                    applied_cents: app.amount_cents,
                },
            );
        }
    }

    let mut vendors = Vec::with_capacity(eligible_contacts.len());
    let mut excluded_bills = Vec::new();
    let mut grand_total = Cents::ZERO;
    let mut total_bill_count = 0usize;
    let mut excluded_total_cents = Cents::ZERO;

    for vendor in eligible_contacts {
        let mut total_cents = Cents::ZERO;
        let mut bill_count = 0usize;
        let mut excluded_bill_count = 0usize;
        let mut vendor_excluded_cents = Cents::ZERO;

        if let Some(bills) = by_vendor_and_bill.remove(&vendor.contact_id) {
            for (bill_id, acc) in bills {
                match evaluate_bill_all_lines_rule(acc.lines) {
                    Bill1099Eligibility::Reportable => {
                        total_cents = total_cents
                            .checked_add(acc.applied_cents)
                            .ok_or(Vendor1099Error::AmountOverflow)?;
                        bill_count += 1;
                    }
                    Bill1099Eligibility::Excluded {
                        reason_code,
                        reason,
                        reportable_line_count,
                        non_reportable_line_count,
                        total_line_count,
                        non_reportable_accounts,
                    } => {
                        vendor_excluded_cents = vendor_excluded_cents
                            .checked_add(acc.applied_cents)
                            .ok_or(Vendor1099Error::AmountOverflow)?;
                        excluded_bill_count += 1;
                        excluded_total_cents = excluded_total_cents
                            .checked_add(acc.applied_cents)
                            .ok_or(Vendor1099Error::AmountOverflow)?;
                        excluded_bills.push(Excluded1099Bill {
                            bill_id,
                            bill_number: acc.bill_number.map(str::to_owned),
                            contact_id: vendor.contact_id,
                            contact_name: vendor.contact_name.clone(),
                            applied_cents: acc.applied_cents,
                            reason_code,
                            reason,
                            reportable_line_count,
                            non_reportable_line_count,
                            total_line_count,
                            non_reportable_accounts,
                        });
                    }
                }
            }
        }

        grand_total = grand_total
            .checked_add(total_cents)
            .ok_or(Vendor1099Error::AmountOverflow)?;
        total_bill_count += bill_count;

        vendors.push(Vendor1099Row {
            contact_id: vendor.contact_id,
            contact_name: vendor.contact_name.clone(),
            tax_id: mask_optional_tax_id(vendor.raw_tax_id.as_deref()),
            form_box: FORM_1099_BOX_NEC.to_owned(),
            total_cents,
            bill_count,
            excluded_bill_count,
            excluded_cents: vendor_excluded_cents,
        });
    }

    excluded_bills.sort_by(|a, b| {
        (
            a.contact_name.to_lowercase(),
            &a.contact_name,
            a.bill_number.as_deref(),
            a.bill_id,
        )
            .cmp(&(
                b.contact_name.to_lowercase(),
                &b.contact_name,
                b.bill_number.as_deref(),
                b.bill_id,
            ))
    });

    Ok(Vendor1099Report {
        year,
        rule: ALL_LINES_REPORTABLE_RULE.to_owned(),
        vendors,
        grand_total,
        total_bill_count,
        excluded_bills,
        excluded_total_cents,
    })
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn id(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn utc(y: i32, m: u32, d: u32, h: u32, min: u32, s: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, h, min, s).unwrap()
    }

    fn reportable_line(n: u128) -> BillLine1099Input {
        BillLine1099Input {
            account_id: Some(id(n)),
            account_number: Some(format!("51{n:02}")),
            account_name: Some("Contractor Labor".to_owned()),
            is_1099_reportable: true,
        }
    }

    fn non_reportable_line(n: u128, num: &str, name: &str) -> BillLine1099Input {
        BillLine1099Input {
            account_id: Some(id(n)),
            account_number: Some(num.to_owned()),
            account_name: Some(name.to_owned()),
            is_1099_reportable: false,
        }
    }

    fn contact(n: u128, name: &str, tax_id: Option<&str>, eligible: bool) -> Vendor1099ContactInput {
        Vendor1099ContactInput {
            contact_id: id(n),
            contact_name: name.to_owned(),
            raw_tax_id: tax_id.map(str::to_owned),
            is_1099_eligible: eligible,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn application(
        app_n: u128,
        pay_n: u128,
        contact_n: u128,
        paid_at: DateTime<Utc>,
        method: VendorPaymentMethod,
        status: VendorPaymentStatus,
        app_status: ApplicationStatus,
        amount_cents: i64,
        bill_n: u128,
        bill_number: &str,
        bill_lines: Vec<BillLine1099Input>,
    ) -> Vendor1099ApplicationInput {
        Vendor1099ApplicationInput {
            application_id: id(app_n),
            vendor_payment_id: id(pay_n),
            payment_contact_id: id(contact_n),
            payment_paid_at: paid_at,
            payment_method: method,
            payment_status: status,
            application_status: app_status,
            amount_cents: Cents(amount_cents),
            bill_id: id(bill_n),
            bill_number: Some(bill_number.to_owned()),
            bill_lines,
        }
    }

    #[test]
    fn validates_year_and_utc_bounds() {
        assert_eq!(validate_year(2025), Ok(2025));
        assert_eq!(validate_year(1900), Ok(1900));
        assert_eq!(validate_year(2100), Ok(2100));
        assert_eq!(validate_year(1899), Err(Vendor1099Error::InvalidYear(1899)));
        assert_eq!(validate_year(2101), Err(Vendor1099Error::InvalidYear(2101)));

        let (start, end) = year_utc_bounds(2025).unwrap();
        assert_eq!(start, utc(2025, 1, 1, 0, 0, 0));
        assert_eq!(end, utc(2026, 1, 1, 0, 0, 0));
    }

    #[test]
    fn explicit_all_lines_rule_classifies_reportable_mixed_non_reportable_unmapped_and_empty() {
        // All lines reportable -> Reportable
        assert_eq!(
            evaluate_bill_all_lines_rule(&[reportable_line(1), reportable_line(2)]),
            Bill1099Eligibility::Reportable
        );

        // Mixed bill -> Excluded(MixedAccountLines), never prorated
        let mixed = evaluate_bill_all_lines_rule(&[reportable_line(1), non_reportable_line(2, "5020", "Supplies")]);
        match mixed {
            Bill1099Eligibility::Excluded {
                reason_code,
                reason,
                reportable_line_count,
                non_reportable_line_count,
                total_line_count,
                non_reportable_accounts,
            } => {
                assert_eq!(reason_code, Bill1099ExclusionReason::MixedAccountLines);
                assert!(reason.contains("not prorated"));
                assert_eq!(reportable_line_count, 1);
                assert_eq!(non_reportable_line_count, 1);
                assert_eq!(total_line_count, 2);
                assert_eq!(
                    non_reportable_accounts,
                    vec![ExcludedAccountRef {
                        account_id: Some(id(2)),
                        account_number: Some("5020".to_owned()),
                        account_name: Some("Supplies".to_owned()),
                    }]
                );
            }
            other => panic!("expected MixedAccountLines, got {other:?}"),
        }

        // Line with no account_id counts as non-reportable even if is_1099_reportable was erroneously true
        let unmapped = evaluate_bill_all_lines_rule(&[
            reportable_line(1),
            BillLine1099Input {
                account_id: None,
                account_number: None,
                account_name: None,
                is_1099_reportable: true,
            },
        ]);
        assert!(matches!(
            unmapped,
            Bill1099Eligibility::Excluded {
                reason_code: Bill1099ExclusionReason::MixedAccountLines,
                ..
            }
        ));

        // All non-reportable -> NoReportableLines
        let all_non = evaluate_bill_all_lines_rule(&[
            non_reportable_line(2, "5020", "Supplies"),
            non_reportable_line(2, "5020", "Supplies"),
        ]);
        match all_non {
            Bill1099Eligibility::Excluded {
                reason_code,
                reportable_line_count,
                non_reportable_line_count,
                non_reportable_accounts,
                ..
            } => {
                assert_eq!(reason_code, Bill1099ExclusionReason::NoReportableLines);
                assert_eq!(reportable_line_count, 0);
                assert_eq!(non_reportable_line_count, 2);
                // Deduplicated
                assert_eq!(non_reportable_accounts.len(), 1);
            }
            other => panic!("expected NoReportableLines, got {other:?}"),
        }

        // Empty bill lines -> NoLines (never vacuously reportable)
        let empty = evaluate_bill_all_lines_rule(&[]);
        assert!(matches!(
            empty,
            Bill1099Eligibility::Excluded {
                reason_code: Bill1099ExclusionReason::NoLines,
                ..
            }
        ));
    }

    #[test]
    fn card_void_mixed_two_year_and_ineligible_fixture() {
        let contacts = vec![
            contact(1, "Acme Contractors", Some("12-3456789"), true),
            contact(2, "Non Eligible LLC", Some("98-7654321"), false),
            contact(3, "Beta Freelance", Some("1234"), true),
            contact(4, "No Tax ID Vendor", Some("   "), true),
        ];

        let apps = vec![
            // Counted in 2025: ACH payment to Acme on reportable bill 101 ($1,000)
            application(
                1,
                10,
                1,
                utc(2025, 3, 15, 12, 0, 0),
                VendorPaymentMethod::Ach,
                VendorPaymentStatus::Confirmed,
                ApplicationStatus::Active,
                100_000,
                101,
                "BILL-00001",
                vec![reportable_line(500)],
            ),
            // Second partial payment in 2025 to the SAME bill 101 ($250 confirmed): adds amount, keeps bill_count = 1
            application(
                2,
                11,
                1,
                utc(2025, 4, 10, 8, 0, 0),
                VendorPaymentMethod::Check,
                VendorPaymentStatus::Confirmed,
                ApplicationStatus::Active,
                25_000,
                101,
                "BILL-00001",
                vec![reportable_line(500)],
            ),
            // Excluded: pending payment in 2025 to Acme ($350) — only confirmed payments count
            application(
                10,
                19,
                1,
                utc(2025, 4, 20, 8, 0, 0),
                VendorPaymentMethod::Check,
                VendorPaymentStatus::Pending,
                ApplicationStatus::Active,
                35_000,
                108,
                "BILL-00008",
                vec![reportable_line(500)],
            ),
            // Excluded: card payment in 2025 to Acme ($500)
            application(
                3,
                12,
                1,
                utc(2025, 5, 1, 10, 0, 0),
                VendorPaymentMethod::Card,
                VendorPaymentStatus::Confirmed,
                ApplicationStatus::Active,
                50_000,
                102,
                "BILL-00002",
                vec![reportable_line(500)],
            ),
            // Excluded: void payment in 2025 to Acme ($600)
            application(
                4,
                13,
                1,
                utc(2025, 6, 1, 10, 0, 0),
                VendorPaymentMethod::Wire,
                VendorPaymentStatus::Void,
                ApplicationStatus::Active,
                60_000,
                103,
                "BILL-00003",
                vec![reportable_line(500)],
            ),
            // Excluded: voided application on confirmed ACH payment ($700)
            application(
                5,
                14,
                1,
                utc(2025, 7, 1, 10, 0, 0),
                VendorPaymentMethod::Ach,
                VendorPaymentStatus::Confirmed,
                ApplicationStatus::Voided,
                70_000,
                104,
                "BILL-00004",
                vec![reportable_line(500)],
            ),
            // Excluded bill (listed in excluded_bills): mixed-account bill 105 paid by ACH ($400)
            application(
                6,
                15,
                1,
                utc(2025, 8, 1, 10, 0, 0),
                VendorPaymentMethod::Ach,
                VendorPaymentStatus::Confirmed,
                ApplicationStatus::Active,
                40_000,
                105,
                "BILL-00005",
                vec![reportable_line(500), non_reportable_line(501, "5020", "Materials")],
            ),
            // Spanning two years: bill 106 paid Dec 31 2025 ($300) and Jan 1 2026 ($450)
            application(
                7,
                16,
                1,
                utc(2025, 12, 31, 23, 59, 59),
                VendorPaymentMethod::Cash,
                VendorPaymentStatus::Confirmed,
                ApplicationStatus::Active,
                30_000,
                106,
                "BILL-00006",
                vec![reportable_line(500)],
            ),
            application(
                8,
                17,
                1,
                utc(2026, 1, 1, 0, 0, 0),
                VendorPaymentMethod::Cash,
                VendorPaymentStatus::Confirmed,
                ApplicationStatus::Active,
                45_000,
                106,
                "BILL-00006",
                vec![reportable_line(500)],
            ),
            // Non-eligible vendor: completely excluded from report
            application(
                9,
                18,
                2,
                utc(2025, 5, 1, 0, 0, 0),
                VendorPaymentMethod::Ach,
                VendorPaymentStatus::Confirmed,
                ApplicationStatus::Active,
                99_999,
                107,
                "BILL-00007",
                vec![reportable_line(500)],
            ),
        ];

        let r2025 = vendor_1099_report(&contacts, &apps, 2025).unwrap();
        assert_eq!(r2025.year, 2025);
        assert_eq!(r2025.rule, ALL_LINES_REPORTABLE_RULE);
        assert_eq!(r2025.vendors.len(), 3); // Acme, Beta, No Tax ID (Non Eligible excluded)

        // Alphabetical order
        assert_eq!(r2025.vendors[0].contact_name, "Acme Contractors");
        assert_eq!(r2025.vendors[0].tax_id.as_deref(), Some("****6789"));
        assert_eq!(r2025.vendors[0].form_box, "NEC");
        assert_eq!(r2025.vendors[0].total_cents, Cents(155_000)); // 100k + 25k + 30k
        assert_eq!(r2025.vendors[0].bill_count, 2); // bill 101 and bill 106
        assert_eq!(r2025.vendors[0].excluded_bill_count, 1);
        assert_eq!(r2025.vendors[0].excluded_cents, Cents(40_000));

        assert_eq!(r2025.vendors[1].contact_name, "Beta Freelance");
        // Short tax ID completely masked
        assert_eq!(r2025.vendors[1].tax_id.as_deref(), Some("****"));
        assert_eq!(r2025.vendors[1].total_cents, Cents::ZERO);
        assert_eq!(r2025.vendors[1].bill_count, 0);

        assert_eq!(r2025.vendors[2].contact_name, "No Tax ID Vendor");
        assert_eq!(r2025.vendors[2].tax_id, None);
        assert_eq!(r2025.vendors[2].total_cents, Cents::ZERO);

        assert_eq!(r2025.grand_total, Cents(155_000));
        assert_eq!(r2025.total_bill_count, 2);
        assert_eq!(r2025.excluded_total_cents, Cents(40_000));
        assert_eq!(r2025.excluded_bills.len(), 1);
        assert_eq!(r2025.excluded_bills[0].bill_id, id(105));
        assert_eq!(
            r2025.excluded_bills[0].reason_code,
            Bill1099ExclusionReason::MixedAccountLines
        );
        assert_eq!(r2025.excluded_bills[0].applied_cents, Cents(40_000));

        // JSON never exposes full tax ID and serializes "box": "NEC"
        let json = serde_json::to_string(&r2025).unwrap();
        assert!(!json.contains("12-3456789"));
        assert!(!json.contains("98-7654321"));
        assert!(!json.contains("1234"));
        assert!(json.contains("\"box\":\"NEC\""));

        // Year 2026 picks up the Jan 1 2026 portion of bill 106
        let r2026 = vendor_1099_report(&contacts, &apps, 2026).unwrap();
        assert_eq!(r2026.vendors[0].total_cents, Cents(45_000));
        assert_eq!(r2026.vendors[0].bill_count, 1);
        assert_eq!(r2026.grand_total, Cents(45_000));
        assert!(r2026.excluded_bills.is_empty());
    }

    #[test]
    fn refuses_amount_overflow() {
        let contacts = vec![contact(1, "Acme", None, true)];
        let apps = vec![
            application(
                1,
                10,
                1,
                utc(2025, 1, 10, 0, 0, 0),
                VendorPaymentMethod::Ach,
                VendorPaymentStatus::Confirmed,
                ApplicationStatus::Active,
                i64::MAX,
                101,
                "B1",
                vec![reportable_line(500)],
            ),
            application(
                2,
                11,
                1,
                utc(2025, 1, 11, 0, 0, 0),
                VendorPaymentMethod::Ach,
                VendorPaymentStatus::Confirmed,
                ApplicationStatus::Active,
                1,
                102,
                "B2",
                vec![reportable_line(500)],
            ),
        ];
        assert_eq!(
            vendor_1099_report(&contacts, &apps, 2025),
            Err(Vendor1099Error::AmountOverflow)
        );
    }

    fn arb_method() -> impl Strategy<Value = VendorPaymentMethod> {
        prop_oneof![
            Just(VendorPaymentMethod::Cash),
            Just(VendorPaymentMethod::Check),
            Just(VendorPaymentMethod::Ach),
            Just(VendorPaymentMethod::Wire),
            Just(VendorPaymentMethod::Card),
            Just(VendorPaymentMethod::Other),
        ]
    }

    fn arb_status() -> impl Strategy<Value = VendorPaymentStatus> {
        prop_oneof![
            Just(VendorPaymentStatus::Pending),
            Just(VendorPaymentStatus::Confirmed),
            Just(VendorPaymentStatus::Void),
        ]
    }

    proptest! {
        #[test]
        fn grand_total_and_excluded_totals_always_conserve_qualifying_applications(
            vendor_flags in prop::collection::vec(any::<bool>(), 1..6),
            rows in prop::collection::vec(
                (
                    0usize..6,
                    0usize..8,
                    2024i32..=2026i32,
                    arb_method(),
                    arb_status(),
                    any::<bool>(),
                    1i64..100_000i64,
                    prop::collection::vec(any::<bool>(), 0..4),
                ),
                0..40,
            ),
        ) {
            let contacts: Vec<Vendor1099ContactInput> = vendor_flags
                .iter()
                .enumerate()
                .map(|(i, &elig)| contact((i + 1) as u128, &format!("Vendor {i}"), Some("12-3456789"), elig))
                .collect();

            // Fix lines per bill_id so every application to the same bill sees identical bill lines.
            let mut bill_lines_map: HashMap<usize, Vec<BillLine1099Input>> = HashMap::new();
            let mut apps = Vec::new();
            for (idx, (v_idx_raw, bill_idx, yr, method, status, active, amount, line_flags)) in rows.into_iter().enumerate() {
                let v_idx = v_idx_raw % contacts.len();
                let lines = bill_lines_map
                    .entry(bill_idx)
                    .or_insert_with(|| {
                        line_flags
                            .into_iter()
                            .enumerate()
                            .map(|(li, rep)| {
                                if rep {
                                    reportable_line(500 + li as u128)
                                } else {
                                    non_reportable_line(600 + li as u128, "5099", "Other")
                                }
                            })
                            .collect()
                    })
                    .clone();
                apps.push(application(
                    1_000 + idx as u128,
                    2_000 + idx as u128,
                    (v_idx + 1) as u128,
                    utc(yr, 6, 15, 0, 0, 0),
                    method,
                    status,
                    if active { ApplicationStatus::Active } else { ApplicationStatus::Voided },
                    amount,
                    3_000 + bill_idx as u128,
                    &format!("BILL-{bill_idx:05}"),
                    lines,
                ));
            }

            let report = vendor_1099_report(&contacts, &apps, 2025).unwrap();

            // Invariant 1: vendor rows sum to grand_total and total_bill_count
            let vendor_sum: Cents = report.vendors.iter().map(|v| v.total_cents).sum();
            let vendor_bills: usize = report.vendors.iter().map(|v| v.bill_count).sum();
            let vendor_excl_sum: Cents = report.vendors.iter().map(|v| v.excluded_cents).sum();
            let vendor_excl_count: usize = report.vendors.iter().map(|v| v.excluded_bill_count).sum();
            prop_assert_eq!(report.grand_total, vendor_sum);
            prop_assert_eq!(report.total_bill_count, vendor_bills);
            prop_assert_eq!(report.excluded_total_cents, vendor_excl_sum);
            prop_assert_eq!(report.excluded_bills.len(), vendor_excl_count);

            let excluded_sum: Cents = report.excluded_bills.iter().map(|b| b.applied_cents).sum();
            prop_assert_eq!(report.excluded_total_cents, excluded_sum);

            // Invariant 2: reportable + excluded == sum of all qualifying active applications
            let eligible_contact_ids: HashMap<Uuid, bool> = contacts
                .iter()
                .map(|c| (c.contact_id, c.is_1099_eligible))
                .collect();
            let qualifying_sum: Cents = apps
                .iter()
                .filter(|a| {
                    a.application_status == ApplicationStatus::Active
                        && eligible_contact_ids.get(&a.payment_contact_id).copied().unwrap_or(false)
                        && is_payment_eligible_for_1099(a.payment_status, a.payment_method, a.payment_paid_at, 2025)
                })
                .map(|a| a.amount_cents)
                .sum();
            prop_assert_eq!(report.grand_total + report.excluded_total_cents, qualifying_sum);

            // Invariant 3: tax ID is always masked, box is always NEC
            for v in &report.vendors {
                prop_assert_eq!(v.tax_id.as_deref(), Some("****6789"));
                prop_assert_eq!(&v.form_box, FORM_1099_BOX_NEC);
            }
        }
    }
}

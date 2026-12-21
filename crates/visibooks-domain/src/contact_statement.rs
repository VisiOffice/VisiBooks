//! Pure contact statement calculation and email rendering (issue #80).
//!
//! No I/O, no clock, no database. Computes one customer/vendor statement for a
//! contact and currency over `[from, to]`:
//! - Opening balance before `from`
//! - In-range statement lines (`from..=to`) with running balance, built from
//!   payment applications rather than full payment amounts (any unapplied part
//!   of a confirmed payment as of `to` appears as its own `unapplied_payment`
//!   line)
//! - Closing balance, which equals `balance_due_cents` everywhere (one number)
//! - Aging AS OF `to`, reusing [`crate::ar_aging::compute_ar_aging`] and
//!   [`crate::ar_aging::AgingBucket`] / [`crate::ar_aging::AgingBuckets`]
//! - AR section for customers (`customer` / `both`); AP section ONLY when
//!   explicitly requested via `include_ap` (never by default on statements sent
//!   to customers)
//!
//! ## Seams
//! - `SEAM(#75)`: customer payment refunds are built in parallel under #75;
//!   once refunds land, refunded payment amounts will enter the AR statement
//!   lines and adjust unapplied payment remainders here.

use std::collections::{BTreeMap, HashMap};

use chrono::{Datelike, NaiveDate};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::Cents;
use crate::ar_aging::{
    self, AgingBucket, AgingBuckets, AgingDateBasis, ArAgingCreditNote, ArAgingCreditNoteApplication, ArAgingError,
    ArAgingInput, ArAgingInvoice, ArAgingPayment, ArAgingPaymentApplication, UnappliedCreditNoteRow,
    UnappliedPaymentRow,
};
use crate::bill::BillStatus;
use crate::contact::ContactType;
use crate::invoice::{self, InvoiceStatus};
use crate::mail::{
    self, StatementTracking, escape_html, format_books_from, format_money, render_merge_template,
    sanitize_header_display_name, statement_tracking_headers,
};
use crate::payment::{ApplicationStatus, PaymentStatus};
use crate::vendor_payment::VendorPaymentStatus;

/// Errors returned by [`compute_contact_statement`].
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ContactStatementError {
    #[error("from date ({from}) must be on or before to date ({to})")]
    InvalidDateRange { from: NaiveDate, to: NaiveDate },
    #[error("currency must be a 3-letter ISO code (e.g. USD)")]
    InvalidCurrency,
    #[error("arithmetic overflow while computing contact statement: {0}")]
    Overflow(&'static str),
}

impl From<ArAgingError> for ContactStatementError {
    fn from(err: ArAgingError) -> Self {
        match err {
            ArAgingError::Overflow(ctx) => ContactStatementError::Overflow(ctx),
        }
    }
}

/// Summary contact metadata carried on a statement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatementContact {
    pub id: Uuid,
    pub name: String,
    pub email: Option<String>,
    pub contact_type: ContactType,
}

/// Whether a statement line increases or decreases the running balance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatementLineEffect {
    Increase,
    Decrease,
}

/// Kind of statement activity line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatementLineType {
    Invoice,
    Payment,
    UnappliedPayment,
    CreditNote,
    Bill,
    VendorPayment,
    UnappliedVendorPayment,
    DebitNote,
    // SEAM(#75): PaymentRefund will enter AR lines when customer payment refunds land.
}

impl StatementLineType {
    pub const fn as_str(self) -> &'static str {
        match self {
            StatementLineType::Invoice => "invoice",
            StatementLineType::Payment => "payment",
            StatementLineType::UnappliedPayment => "unapplied_payment",
            StatementLineType::CreditNote => "credit_note",
            StatementLineType::Bill => "bill",
            StatementLineType::VendorPayment => "vendor_payment",
            StatementLineType::UnappliedVendorPayment => "unapplied_vendor_payment",
            StatementLineType::DebitNote => "debit_note",
        }
    }

    pub const fn display_label(self) -> &'static str {
        match self {
            StatementLineType::Invoice => "Invoice",
            StatementLineType::Payment => "Payment",
            StatementLineType::UnappliedPayment => "Unapplied Payment",
            StatementLineType::CreditNote => "Credit Note",
            StatementLineType::Bill => "Bill",
            StatementLineType::VendorPayment => "Vendor Payment",
            StatementLineType::UnappliedVendorPayment => "Unapplied Vendor Payment",
            StatementLineType::DebitNote => "Debit Note",
        }
    }

    const fn sort_rank(self) -> u8 {
        match self {
            StatementLineType::Invoice | StatementLineType::Bill => 0,
            StatementLineType::Payment | StatementLineType::VendorPayment => 1,
            StatementLineType::UnappliedPayment | StatementLineType::UnappliedVendorPayment => 2,
            StatementLineType::CreditNote | StatementLineType::DebitNote => 3,
        }
    }
}

/// One activity line inside `[from, to]` with its running balance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatementLine {
    pub date: NaiveDate,
    #[serde(rename = "type")]
    pub line_type: StatementLineType,
    pub number: Option<String>,
    pub description: String,
    pub amount_cents: Cents,
    pub effect: StatementLineEffect,
    pub id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payment_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invoice_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bill_id: Option<Uuid>,
    pub running_balance_cents: Cents,
}

/// Per-bucket item counts alongside [`AgingBuckets`] amounts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgingBucketCounts {
    #[serde(rename = "current")]
    pub current: usize,
    #[serde(rename = "1-30")]
    pub days_1_30: usize,
    #[serde(rename = "31-60")]
    pub days_31_60: usize,
    #[serde(rename = "61-90")]
    pub days_61_90: usize,
    #[serde(rename = "91+")]
    pub days_91_plus: usize,
}

impl AgingBucketCounts {
    fn inc(&mut self, bucket: AgingBucket) {
        match bucket {
            AgingBucket::Current => self.current += 1,
            AgingBucket::Days1To30 => self.days_1_30 += 1,
            AgingBucket::Days31To60 => self.days_31_60 += 1,
            AgingBucket::Days61To90 => self.days_61_90 += 1,
            AgingBucket::Days91Plus => self.days_91_plus += 1,
        }
    }
}

/// One open invoice or bill item as of `to`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatementOpenItem {
    pub id: Uuid,
    pub number: Option<String>,
    pub issue_date: NaiveDate,
    pub due_date: NaiveDate,
    pub total_cents: Cents,
    pub balance_due_cents: Cents,
    pub days_past_due: i64,
    pub bucket: AgingBucket,
}

/// One unapplied confirmed vendor payment as of `to` (shown separately, never
/// netted into aging buckets).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnappliedVendorPaymentRow {
    pub vendor_payment_id: Uuid,
    pub contact_id: Uuid,
    pub contact_name: String,
    pub currency: String,
    pub paid_on: NaiveDate,
    pub payment_reference: Option<String>,
    pub amount_cents: Cents,
    pub applied_cents: Cents,
    pub unapplied_cents: Cents,
}

/// Aging summary AS OF `to` for one statement section (AR or AP).
///
/// Reuses [`AgingBuckets`] and [`AgingBucket`] from [`crate::ar_aging`].
/// Unapplied payments and unapplied credit notes are NEVER netted into buckets;
/// `net_balance_cents = gross_balance_due_cents - unapplied_payments_cents
/// - unapplied_credit_notes_cents` and always equals the section's
/// `closing_balance_cents` / `balance_due_cents`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatementAging {
    pub as_of: NaiveDate,
    pub basis: AgingDateBasis,
    pub buckets: AgingBuckets,
    pub bucket_counts: AgingBucketCounts,
    pub gross_balance_due_cents: Cents,
    pub unapplied_payments_cents: Cents,
    pub unapplied_credit_notes_cents: Cents,
    pub net_balance_cents: Cents,
    /// Sum of non-current buckets (`1-30` + `31-60` + `61-90` + `91+`).
    pub overdue_cents: Cents,
    pub items: Vec<StatementOpenItem>,
    pub unapplied_payments: Vec<UnappliedPaymentRow>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub unapplied_credit_notes: Vec<UnappliedCreditNoteRow>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub unapplied_vendor_payments: Vec<UnappliedVendorPaymentRow>,
}

/// One complete section (AR or AP) of a contact statement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatementSection {
    pub opening_balance_cents: Cents,
    pub closing_balance_cents: Cents,
    /// Always identical to `closing_balance_cents` and `aging.net_balance_cents`.
    pub balance_due_cents: Cents,
    pub lines: Vec<StatementLine>,
    pub aging: StatementAging,
}

/// One posted bill input for the AP section (`include_ap = true`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatementBill {
    pub id: Uuid,
    pub contact_id: Uuid,
    pub contact_name: String,
    pub bill_number: Option<String>,
    pub status: BillStatus,
    pub issue_date: NaiveDate,
    pub due_date: NaiveDate,
    pub currency: String,
    pub total_cents: Cents,
}

/// One confirmed vendor payment input for the AP section (`include_ap = true`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatementVendorPayment {
    pub id: Uuid,
    pub contact_id: Uuid,
    pub contact_name: String,
    pub currency: String,
    pub paid_on: NaiveDate,
    pub amount_cents: Cents,
    pub status: VendorPaymentStatus,
    pub payment_reference: Option<String>,
}

/// One active bill application input for the AP section (`include_ap = true`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatementBillApplication {
    pub id: Uuid,
    pub vendor_payment_id: Uuid,
    pub bill_id: Uuid,
    pub amount_cents: Cents,
    pub applied_on: NaiveDate,
    pub status: ApplicationStatus,
}

/// One posted vendor debit note input for the AP section (`include_ap = true`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatementDebitNote {
    pub id: Uuid,
    pub debit_note_number: Option<String>,
    pub contact_id: Uuid,
    pub contact_name: String,
    pub currency: String,
    pub issue_date: NaiveDate,
    pub total_cents: Cents,
    pub posted: bool,
    pub journal_entry_id: Option<Uuid>,
}

/// One active debit note application input for the AP section (`include_ap = true`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatementDebitNoteApplication {
    pub id: Uuid,
    pub debit_note_id: Uuid,
    pub bill_id: Uuid,
    pub amount_cents: Cents,
    pub applied_on: NaiveDate,
    pub status: ApplicationStatus,
}

/// Complete pure input for [`compute_contact_statement`].
#[derive(Debug, Clone)]
pub struct ContactStatementInput<'a> {
    pub contact: StatementContact,
    /// Optional explicit start date. When `None`, defaults to
    /// `min(oldest_open_item_issue_date_as_of_to, first_of_month(to))`.
    pub from: Option<NaiveDate>,
    pub to: NaiveDate,
    pub currency: &'a str,
    /// When `true` and the contact is a `vendor` or `both`, includes the AP
    /// section. Always `false` by default so statements sent to customers
    /// never leak vendor payables.
    pub include_ap: bool,
    // AR inputs (same types as `ar_aging::ArAgingInput`):
    pub invoices: &'a [ArAgingInvoice],
    pub payment_applications: &'a [ArAgingPaymentApplication],
    pub payments: &'a [ArAgingPayment],
    pub credit_notes: &'a [ArAgingCreditNote],
    pub credit_note_applications: &'a [ArAgingCreditNoteApplication],
    // SEAM(#75): customer payment refunds will be passed here once #75 lands.
    // AP inputs (used only when `include_ap` is true):
    pub bills: &'a [StatementBill],
    pub vendor_payments: &'a [StatementVendorPayment],
    pub bill_applications: &'a [StatementBillApplication],
    pub debit_notes: &'a [StatementDebitNote],
    pub debit_note_applications: &'a [StatementDebitNoteApplication],
}

/// Complete computed statement for one contact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContactStatement {
    pub contact: StatementContact,
    pub from: NaiveDate,
    pub to: NaiveDate,
    pub currency: String,
    /// Single canonical balance due (= primary section's `closing_balance_cents`).
    pub balance_due_cents: Cents,
    /// Primary section's overdue total (non-current aging buckets as of `to`).
    pub overdue_cents: Cents,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ar: Option<StatementSection>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ap: Option<StatementSection>,
}

fn first_of_month(date: NaiveDate) -> NaiveDate {
    NaiveDate::from_ymd_opt(date.year(), date.month(), 1).expect("day 1 is valid for every month")
}

fn overdue_from_buckets(buckets: AgingBuckets) -> Result<Cents, ContactStatementError> {
    buckets
        .days_1_30
        .checked_add(buckets.days_31_60)
        .and_then(|s| s.checked_add(buckets.days_61_90))
        .and_then(|s| s.checked_add(buckets.days_91_plus))
        .ok_or(ContactStatementError::Overflow("overdue bucket total"))
}

struct PendingLine {
    date: NaiveDate,
    line_type: StatementLineType,
    number: Option<String>,
    description: String,
    amount_cents: Cents,
    effect: StatementLineEffect,
    id: Uuid,
    payment_id: Option<Uuid>,
    invoice_id: Option<Uuid>,
    bill_id: Option<Uuid>,
}

fn finalize_lines(
    opening_balance_cents: Cents,
    mut pending: Vec<PendingLine>,
) -> Result<(Vec<StatementLine>, Cents), ContactStatementError> {
    pending.sort_by(|a, b| {
        a.date
            .cmp(&b.date)
            .then_with(|| a.line_type.sort_rank().cmp(&b.line_type.sort_rank()))
            .then_with(|| a.number.cmp(&b.number))
            .then_with(|| a.id.cmp(&b.id))
    });

    let mut running = opening_balance_cents;
    let mut lines = Vec::with_capacity(pending.len());
    for p in pending {
        running = match p.effect {
            StatementLineEffect::Increase => running
                .checked_add(p.amount_cents)
                .ok_or(ContactStatementError::Overflow("running balance increase"))?,
            StatementLineEffect::Decrease => running
                .checked_sub(p.amount_cents)
                .ok_or(ContactStatementError::Overflow("running balance decrease"))?,
        };
        lines.push(StatementLine {
            date: p.date,
            line_type: p.line_type,
            number: p.number,
            description: p.description,
            amount_cents: p.amount_cents,
            effect: p.effect,
            id: p.id,
            payment_id: p.payment_id,
            invoice_id: p.invoice_id,
            bill_id: p.bill_id,
            running_balance_cents: running,
        });
    }

    Ok((lines, running))
}

/// Resolves `from` for a statement: explicit `from` when given, otherwise the
/// earliest of `first_of_month(to)` and the oldest open item's `issue_date` as
/// of `to`.
pub fn resolve_default_from(
    explicit_from: Option<NaiveDate>,
    to: NaiveDate,
    oldest_open_issue_date: Option<NaiveDate>,
) -> Result<NaiveDate, ContactStatementError> {
    if let Some(from) = explicit_from {
        if from > to {
            return Err(ContactStatementError::InvalidDateRange { from, to });
        }
        return Ok(from);
    }
    let month_start = first_of_month(to);
    Ok(match oldest_open_issue_date {
        Some(oldest) if oldest < month_start => oldest,
        _ => month_start,
    })
}

/// The ONE pure domain function computing a contact statement (opening balance,
/// application-based in-range lines with running balance, closing balance /
/// balance due, and as-of aging).
pub fn compute_contact_statement(input: &ContactStatementInput<'_>) -> Result<ContactStatement, ContactStatementError> {
    let currency =
        invoice::normalize_currency(Some(input.currency)).map_err(|_| ContactStatementError::InvalidCurrency)?;
    let to = input.to;
    let contact_id = input.contact.id;

    let want_ar = matches!(input.contact.contact_type, ContactType::Customer | ContactType::Both);
    let want_ap = input.include_ap && matches!(input.contact.contact_type, ContactType::Vendor | ContactType::Both);

    // Filter AR records to this contact and currency first so `compute_ar_aging`
    // and statement line construction share the exact same universe.
    let ar_invoices: Vec<ArAgingInvoice> = if want_ar {
        input
            .invoices
            .iter()
            .filter(|i| i.contact_id == contact_id && i.currency.trim().eq_ignore_ascii_case(&currency))
            .cloned()
            .collect()
    } else {
        Vec::new()
    };
    let ar_payments: Vec<ArAgingPayment> = if want_ar {
        input
            .payments
            .iter()
            .filter(|p| p.contact_id == contact_id && p.currency.trim().eq_ignore_ascii_case(&currency))
            .cloned()
            .collect()
    } else {
        Vec::new()
    };
    let ar_credit_notes: Vec<ArAgingCreditNote> = if want_ar {
        input
            .credit_notes
            .iter()
            .filter(|c| c.contact_id == contact_id && c.currency.trim().eq_ignore_ascii_case(&currency))
            .cloned()
            .collect()
    } else {
        Vec::new()
    };

    // Compute AR aging AS OF `to` via the single `ar_aging::compute_ar_aging`
    // function. Also gives us the oldest open invoice as of `to` for default `from`.
    let ar_aging_report = if want_ar {
        Some(ar_aging::compute_ar_aging(ArAgingInput {
            as_of: to,
            date_basis: AgingDateBasis::DueDate,
            invoices: &ar_invoices,
            payment_applications: input.payment_applications,
            payments: &ar_payments,
            credit_notes: &ar_credit_notes,
            credit_note_applications: input.credit_note_applications,
            control_account: None,
        })?)
    } else {
        None
    };

    // Precompute AP aging AS OF `to` when requested (so vendor-only statements
    // with omitted `from` can also default to the oldest open bill's issue date).
    let ap_precomputed = if want_ap {
        Some(compute_ap_aging_as_of(
            contact_id,
            &currency,
            to,
            input.bills,
            input.vendor_payments,
            input.bill_applications,
            input.debit_notes,
            input.debit_note_applications,
        )?)
    } else {
        None
    };

    // Determine effective `from` date.
    let oldest_open_invoice_date = ar_aging_report
        .as_ref()
        .and_then(|rep| rep.currencies.first())
        .and_then(|g| g.invoices.iter().map(|i| i.issue_date).min());
    let oldest_open_bill_date = ap_precomputed
        .as_ref()
        .and_then(|ap| ap.aging.items.iter().map(|i| i.issue_date).min());

    let oldest_open_date = if want_ar {
        oldest_open_invoice_date
    } else {
        oldest_open_bill_date
    };
    let from = resolve_default_from(input.from, to, oldest_open_date)?;

    // Build AR section.
    let ar = if let Some(aging_report) = ar_aging_report {
        Some(build_ar_section(
            from,
            to,
            &ar_invoices,
            input.payment_applications,
            &ar_payments,
            &ar_credit_notes,
            aging_report,
        )?)
    } else {
        None
    };

    // Build AP section only when explicitly requested via `include_ap`.
    let ap = if let Some(pre) = ap_precomputed {
        Some(build_ap_section(
            contact_id,
            &currency,
            from,
            to,
            &pre.eligible_bills,
            input.vendor_payments,
            input.bill_applications,
            input.debit_notes,
            &pre.applied_by_vp,
            pre.aging,
        )?)
    } else {
        None
    };

    // Single canonical balance_due & overdue_cents (AR is primary; AP fallback
    // only when AR is absent and AP was explicitly requested).
    let primary = ar.as_ref().or(ap.as_ref());
    let balance_due_cents = primary.map(|s| s.closing_balance_cents).unwrap_or(Cents::ZERO);
    let overdue_cents = primary.map(|s| s.aging.overdue_cents).unwrap_or(Cents::ZERO);

    Ok(ContactStatement {
        contact: input.contact.clone(),
        from,
        to,
        currency,
        balance_due_cents,
        overdue_cents,
        ar,
        ap,
    })
}

fn build_ar_section(
    from: NaiveDate,
    to: NaiveDate,
    invoices: &[ArAgingInvoice],
    payment_applications: &[ArAgingPaymentApplication],
    payments: &[ArAgingPayment],
    credit_notes: &[ArAgingCreditNote],
    aging_report: ar_aging::ArAgingReport,
) -> Result<StatementSection, ContactStatementError> {
    let mut eligible_invoices: HashMap<Uuid, &ArAgingInvoice> = HashMap::new();
    for inv in invoices {
        if inv.status == InvoiceStatus::Posted && inv.issue_date <= to && inv.total_cents.is_positive() {
            eligible_invoices.insert(inv.id, inv);
        }
    }

    let payments_by_id: HashMap<Uuid, &ArAgingPayment> = payments.iter().map(|p| (p.id, p)).collect();

    let mut opening = Cents::ZERO;
    let mut pending: Vec<PendingLine> = Vec::new();

    // 1. Posted invoices (issue_date <= to).
    for inv in invoices {
        if !eligible_invoices.contains_key(&inv.id) {
            continue;
        }
        if inv.issue_date < from {
            opening = opening
                .checked_add(inv.total_cents)
                .ok_or(ContactStatementError::Overflow("AR opening invoices"))?;
        } else {
            let desc = match inv.invoice_number.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(num) => format!("Invoice {num}"),
                None => "Invoice".to_owned(),
            };
            pending.push(PendingLine {
                date: inv.issue_date,
                line_type: StatementLineType::Invoice,
                number: inv.invoice_number.clone(),
                description: desc,
                amount_cents: inv.total_cents,
                effect: StatementLineEffect::Increase,
                id: inv.id,
                payment_id: None,
                invoice_id: Some(inv.id),
                bill_id: None,
            });
        }
    }

    // 2. Active payment applications dated `applied_on <= to` against eligible
    //    invoices (statement lines are built from applications, NOT full
    //    payment amounts).
    let mut applied_by_payment: HashMap<Uuid, Cents> = HashMap::new();
    for app in payment_applications {
        if app.status != ApplicationStatus::Active || app.applied_on > to || !app.amount_cents.is_positive() {
            continue;
        }
        let Some(inv) = eligible_invoices.get(&app.invoice_id) else {
            continue;
        };
        let slot = applied_by_payment.entry(app.payment_id).or_insert(Cents::ZERO);
        *slot = slot
            .checked_add(app.amount_cents)
            .ok_or(ContactStatementError::Overflow("AR payment applied sum"))?;

        if app.applied_on < from {
            opening = opening
                .checked_sub(app.amount_cents)
                .ok_or(ContactStatementError::Overflow("AR opening payment applications"))?;
        } else {
            let pmt_ref = payments_by_id
                .get(&app.payment_id)
                .and_then(|p| p.payment_reference.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let inv_num = inv.invoice_number.as_deref().map(str::trim).filter(|s| !s.is_empty());
            let description = match (pmt_ref, inv_num) {
                (Some(r), Some(n)) => format!("Payment {r} applied to Invoice {n}"),
                (None, Some(n)) => format!("Payment applied to Invoice {n}"),
                (Some(r), None) => format!("Payment {r}"),
                (None, None) => "Payment".to_owned(),
            };
            let number = pmt_ref.or(inv_num).map(str::to_owned);
            pending.push(PendingLine {
                date: app.applied_on,
                line_type: StatementLineType::Payment,
                number,
                description,
                amount_cents: app.amount_cents,
                effect: StatementLineEffect::Decrease,
                id: app.id,
                payment_id: Some(app.payment_id),
                invoice_id: Some(app.invoice_id),
                bill_id: None,
            });
        }
    }

    // 3. Unapplied remainder of confirmed payments received on or before `to`:
    //    each payment with unapplied remainder > 0 shows as its own
    //    `unapplied_payment` line (or rolls into opening balance when received
    //    before `from`).
    //
    // Refunds (#75): the store passes each payment's amount net of refunds
    // dated on or before `to`, and a refund unapplies the money it returns, so
    // a partly refunded payment still shows its remaining unapplied money and
    // a concession refund's credit note is counted once, below. This is the
    // same status rule `ar_aging::compute_ar_aging` uses.
    for pmt in payments {
        let received = matches!(
            pmt.status,
            PaymentStatus::Confirmed | PaymentStatus::PartiallyRefunded | PaymentStatus::Refunded
        );
        if !received || pmt.received_on > to || !pmt.amount_cents.is_positive() {
            continue;
        }
        let applied = applied_by_payment.get(&pmt.id).copied().unwrap_or(Cents::ZERO);
        let unapplied = pmt
            .amount_cents
            .checked_sub(applied)
            .ok_or(ContactStatementError::Overflow("AR unapplied payment remainder"))?;
        if !unapplied.is_positive() {
            continue;
        }
        if pmt.received_on < from {
            opening = opening
                .checked_sub(unapplied)
                .ok_or(ContactStatementError::Overflow("AR opening unapplied payments"))?;
        } else {
            let pmt_ref = pmt
                .payment_reference
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let description = match pmt_ref {
                Some(r) => format!("Unapplied payment {r}"),
                None => "Unapplied payment".to_owned(),
            };
            pending.push(PendingLine {
                date: pmt.received_on,
                line_type: StatementLineType::UnappliedPayment,
                number: pmt_ref.map(str::to_owned),
                description,
                amount_cents: unapplied,
                effect: StatementLineEffect::Decrease,
                id: pmt.id,
                payment_id: Some(pmt.id),
                invoice_id: None,
                bill_id: None,
            });
        }
    }

    // 4. Posted credit notes (issue_date <= to).
    for cn in credit_notes {
        if !cn.posted || cn.issue_date > to || !cn.total_cents.is_positive() {
            continue;
        }
        if cn.issue_date < from {
            opening = opening
                .checked_sub(cn.total_cents)
                .ok_or(ContactStatementError::Overflow("AR opening credit notes"))?;
        } else {
            let num = cn
                .credit_note_number
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let description = match num {
                Some(n) => format!("Credit Note {n}"),
                None => "Credit Note".to_owned(),
            };
            pending.push(PendingLine {
                date: cn.issue_date,
                line_type: StatementLineType::CreditNote,
                number: num.map(str::to_owned),
                description,
                amount_cents: cn.total_cents,
                effect: StatementLineEffect::Decrease,
                id: cn.id,
                payment_id: None,
                invoice_id: None,
                bill_id: None,
            });
        }
    }

    let (lines, closing_balance_cents) = finalize_lines(opening, pending)?;

    // Convert the single-currency group from `compute_ar_aging` into `StatementAging`.
    let aging = if let Some(group) = aging_report.currencies.into_iter().next() {
        let mut bucket_counts = AgingBucketCounts::default();
        let mut items = Vec::with_capacity(group.invoices.len());
        for row in group.invoices {
            bucket_counts.inc(row.bucket);
            items.push(StatementOpenItem {
                id: row.invoice_id,
                number: row.invoice_number,
                issue_date: row.issue_date,
                due_date: row.due_date,
                total_cents: row.total_cents,
                balance_due_cents: row.balance_due_cents,
                days_past_due: row.days_past_due,
                bucket: row.bucket,
            });
        }
        let overdue_cents = overdue_from_buckets(group.totals.buckets)?;
        StatementAging {
            as_of: to,
            basis: AgingDateBasis::DueDate,
            buckets: group.totals.buckets,
            bucket_counts,
            gross_balance_due_cents: group.totals.gross_balance_due_cents,
            unapplied_payments_cents: group.totals.unapplied_payments_cents,
            unapplied_credit_notes_cents: group.totals.unapplied_credit_notes_cents,
            net_balance_cents: group.totals.net_balance_cents,
            overdue_cents,
            items,
            unapplied_payments: group.unapplied_payments,
            unapplied_credit_notes: group.unapplied_credit_notes,
            unapplied_vendor_payments: Vec::new(),
        }
    } else {
        StatementAging {
            as_of: to,
            basis: AgingDateBasis::DueDate,
            buckets: AgingBuckets::default(),
            bucket_counts: AgingBucketCounts::default(),
            gross_balance_due_cents: Cents::ZERO,
            unapplied_payments_cents: Cents::ZERO,
            unapplied_credit_notes_cents: Cents::ZERO,
            net_balance_cents: Cents::ZERO,
            overdue_cents: Cents::ZERO,
            items: Vec::new(),
            unapplied_payments: Vec::new(),
            unapplied_credit_notes: Vec::new(),
            unapplied_vendor_payments: Vec::new(),
        }
    };

    Ok(StatementSection {
        opening_balance_cents: opening,
        closing_balance_cents,
        balance_due_cents: closing_balance_cents,
        lines,
        aging,
    })
}

struct PrecomputedApAging<'a> {
    aging: StatementAging,
    eligible_bills: HashMap<Uuid, &'a StatementBill>,
    applied_by_vp: HashMap<Uuid, Cents>,
}

#[allow(clippy::too_many_arguments)]
fn compute_ap_aging_as_of<'a>(
    contact_id: Uuid,
    currency: &str,
    as_of: NaiveDate,
    bills: &'a [StatementBill],
    vendor_payments: &'a [StatementVendorPayment],
    bill_applications: &'a [StatementBillApplication],
    debit_notes: &'a [StatementDebitNote],
    debit_note_applications: &'a [StatementDebitNoteApplication],
) -> Result<PrecomputedApAging<'a>, ContactStatementError> {
    let mut eligible_bills: HashMap<Uuid, &'a StatementBill> = HashMap::new();
    for b in bills {
        if b.contact_id == contact_id
            && b.currency.trim().eq_ignore_ascii_case(currency)
            && b.status == BillStatus::Posted
            && b.issue_date <= as_of
            && b.total_cents.is_positive()
        {
            eligible_bills.insert(b.id, b);
        }
    }

    let mut applied_by_bill: HashMap<Uuid, Cents> = HashMap::new();
    let mut applied_by_vp: HashMap<Uuid, Cents> = HashMap::new();
    for app in bill_applications {
        if app.status != ApplicationStatus::Active
            || app.applied_on > as_of
            || !app.amount_cents.is_positive()
            || !eligible_bills.contains_key(&app.bill_id)
        {
            continue;
        }
        let b_slot = applied_by_bill.entry(app.bill_id).or_insert(Cents::ZERO);
        *b_slot = b_slot
            .checked_add(app.amount_cents)
            .ok_or(ContactStatementError::Overflow("AP bill applications"))?;

        let vp_slot = applied_by_vp.entry(app.vendor_payment_id).or_insert(Cents::ZERO);
        *vp_slot = vp_slot
            .checked_add(app.amount_cents)
            .ok_or(ContactStatementError::Overflow("AP vendor payment applied total"))?;
    }

    let mut applied_by_dn: HashMap<Uuid, Cents> = HashMap::new();
    for app in debit_note_applications {
        if app.status != ApplicationStatus::Active
            || app.applied_on > as_of
            || !app.amount_cents.is_positive()
            || !eligible_bills.contains_key(&app.bill_id)
        {
            continue;
        }
        let b_slot = applied_by_bill.entry(app.bill_id).or_insert(Cents::ZERO);
        *b_slot = b_slot
            .checked_add(app.amount_cents)
            .ok_or(ContactStatementError::Overflow("AP debit note bill applications"))?;

        let dn_slot = applied_by_dn.entry(app.debit_note_id).or_insert(Cents::ZERO);
        *dn_slot = dn_slot
            .checked_add(app.amount_cents)
            .ok_or(ContactStatementError::Overflow("AP debit note applied total"))?;
    }

    let mut buckets = AgingBuckets::default();
    let mut bucket_counts = AgingBucketCounts::default();
    let mut gross_balance_due_cents = Cents::ZERO;
    let mut items: Vec<StatementOpenItem> = Vec::new();

    for b in bills {
        if !eligible_bills.contains_key(&b.id) {
            continue;
        }
        let applied = applied_by_bill.get(&b.id).copied().unwrap_or(Cents::ZERO);
        let balance_due = b
            .total_cents
            .checked_sub(applied)
            .ok_or(ContactStatementError::Overflow("AP bill balance due"))?;
        if !balance_due.is_positive() {
            continue;
        }
        let days_past_due = (as_of - b.due_date).num_days().max(0);
        // Reuse `ar_aging::AgingBucket::from_days` — one bucketing rule.
        let bucket = AgingBucket::from_days(days_past_due);
        buckets.add(bucket, balance_due)?;
        bucket_counts.inc(bucket);
        gross_balance_due_cents = gross_balance_due_cents
            .checked_add(balance_due)
            .ok_or(ContactStatementError::Overflow("AP gross balance"))?;
        items.push(StatementOpenItem {
            id: b.id,
            number: b.bill_number.clone(),
            issue_date: b.issue_date,
            due_date: b.due_date,
            total_cents: b.total_cents,
            balance_due_cents: balance_due,
            days_past_due,
            bucket,
        });
    }

    items.sort_by(|a, b| {
        a.due_date
            .cmp(&b.due_date)
            .then_with(|| a.issue_date.cmp(&b.issue_date))
            .then_with(|| a.number.cmp(&b.number))
            .then_with(|| a.id.cmp(&b.id))
    });

    let mut unapplied_payments_cents = Cents::ZERO;
    let mut unapplied_vendor_payments = Vec::new();
    for vp in vendor_payments {
        if vp.contact_id != contact_id
            || !vp.currency.trim().eq_ignore_ascii_case(currency)
            || vp.status != VendorPaymentStatus::Confirmed
            || vp.paid_on > as_of
            || !vp.amount_cents.is_positive()
        {
            continue;
        }
        let applied_cents = applied_by_vp.get(&vp.id).copied().unwrap_or(Cents::ZERO);
        let unapplied_cents = vp
            .amount_cents
            .checked_sub(applied_cents)
            .ok_or(ContactStatementError::Overflow("AP vendor payment unapplied"))?;
        if !unapplied_cents.is_positive() {
            continue;
        }
        unapplied_payments_cents = unapplied_payments_cents
            .checked_add(unapplied_cents)
            .ok_or(ContactStatementError::Overflow("AP unapplied vendor payments total"))?;
        unapplied_vendor_payments.push(UnappliedVendorPaymentRow {
            vendor_payment_id: vp.id,
            contact_id: vp.contact_id,
            contact_name: vp.contact_name.clone(),
            currency: currency.to_owned(),
            paid_on: vp.paid_on,
            payment_reference: vp.payment_reference.clone(),
            amount_cents: vp.amount_cents,
            applied_cents,
            unapplied_cents,
        });
    }
    unapplied_vendor_payments.sort_by(|a, b| {
        a.paid_on
            .cmp(&b.paid_on)
            .then_with(|| a.vendor_payment_id.cmp(&b.vendor_payment_id))
    });

    let mut unapplied_debit_notes_cents = Cents::ZERO;
    let mut unapplied_debit_notes = Vec::new();
    for dn in debit_notes {
        if dn.contact_id != contact_id
            || !dn.currency.trim().eq_ignore_ascii_case(currency)
            || !dn.posted
            || dn.issue_date > as_of
            || !dn.total_cents.is_positive()
        {
            continue;
        }
        let applied_cents = applied_by_dn.get(&dn.id).copied().unwrap_or(Cents::ZERO);
        let unapplied_cents = dn
            .total_cents
            .checked_sub(applied_cents)
            .ok_or(ContactStatementError::Overflow("AP debit note unapplied"))?;
        if !unapplied_cents.is_positive() {
            continue;
        }
        unapplied_debit_notes_cents = unapplied_debit_notes_cents
            .checked_add(unapplied_cents)
            .ok_or(ContactStatementError::Overflow("AP unapplied debit notes total"))?;
        unapplied_debit_notes.push(UnappliedCreditNoteRow {
            credit_note_id: dn.id,
            credit_note_number: dn.debit_note_number.clone(),
            contact_id: dn.contact_id,
            contact_name: dn.contact_name.clone(),
            currency: currency.to_owned(),
            issue_date: dn.issue_date,
            total_cents: dn.total_cents,
            applied_cents,
            unapplied_cents,
            journal_entry_id: dn.journal_entry_id,
            gl_recorded: dn.journal_entry_id.is_some(),
        });
    }
    unapplied_debit_notes.sort_by(|a, b| {
        a.issue_date
            .cmp(&b.issue_date)
            .then_with(|| a.credit_note_number.cmp(&b.credit_note_number))
            .then_with(|| a.credit_note_id.cmp(&b.credit_note_id))
    });

    let net_balance_cents = gross_balance_due_cents
        .checked_sub(unapplied_payments_cents)
        .and_then(|v| v.checked_sub(unapplied_debit_notes_cents))
        .ok_or(ContactStatementError::Overflow("AP net balance"))?;
    let overdue_cents = overdue_from_buckets(buckets)?;

    let aging = StatementAging {
        as_of,
        basis: AgingDateBasis::DueDate,
        buckets,
        bucket_counts,
        gross_balance_due_cents,
        unapplied_payments_cents,
        unapplied_credit_notes_cents: unapplied_debit_notes_cents,
        net_balance_cents,
        overdue_cents,
        items,
        unapplied_payments: Vec::new(),
        unapplied_credit_notes: unapplied_debit_notes,
        unapplied_vendor_payments,
    };

    Ok(PrecomputedApAging {
        aging,
        eligible_bills,
        applied_by_vp,
    })
}

#[allow(clippy::too_many_arguments)]
fn build_ap_section(
    contact_id: Uuid,
    currency: &str,
    from: NaiveDate,
    to: NaiveDate,
    eligible_bills: &HashMap<Uuid, &StatementBill>,
    vendor_payments: &[StatementVendorPayment],
    bill_applications: &[StatementBillApplication],
    debit_notes: &[StatementDebitNote],
    applied_by_vp: &HashMap<Uuid, Cents>,
    aging: StatementAging,
) -> Result<StatementSection, ContactStatementError> {
    let vp_by_id: HashMap<Uuid, &StatementVendorPayment> = vendor_payments
        .iter()
        .filter(|vp| vp.contact_id == contact_id && vp.currency.trim().eq_ignore_ascii_case(currency))
        .map(|vp| (vp.id, vp))
        .collect();

    let mut opening = Cents::ZERO;
    let mut pending: Vec<PendingLine> = Vec::new();

    // 1. Posted bills (issue_date <= to).
    for b in eligible_bills.values() {
        if b.issue_date < from {
            opening = opening
                .checked_add(b.total_cents)
                .ok_or(ContactStatementError::Overflow("AP opening bills"))?;
        } else {
            let num = b.bill_number.as_deref().map(str::trim).filter(|s| !s.is_empty());
            let description = match num {
                Some(n) => format!("Bill {n}"),
                None => "Bill".to_owned(),
            };
            pending.push(PendingLine {
                date: b.issue_date,
                line_type: StatementLineType::Bill,
                number: num.map(str::to_owned),
                description,
                amount_cents: b.total_cents,
                effect: StatementLineEffect::Increase,
                id: b.id,
                payment_id: None,
                invoice_id: None,
                bill_id: Some(b.id),
            });
        }
    }

    // 2. Active bill applications dated `applied_on <= to` against eligible bills.
    for app in bill_applications {
        if app.status != ApplicationStatus::Active || app.applied_on > to || !app.amount_cents.is_positive() {
            continue;
        }
        let Some(bill) = eligible_bills.get(&app.bill_id) else {
            continue;
        };
        if app.applied_on < from {
            opening = opening
                .checked_sub(app.amount_cents)
                .ok_or(ContactStatementError::Overflow("AP opening bill applications"))?;
        } else {
            let vp_ref = vp_by_id
                .get(&app.vendor_payment_id)
                .and_then(|vp| vp.payment_reference.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let bill_num = bill.bill_number.as_deref().map(str::trim).filter(|s| !s.is_empty());
            let description = match (vp_ref, bill_num) {
                (Some(r), Some(n)) => format!("Payment {r} applied to Bill {n}"),
                (None, Some(n)) => format!("Payment applied to Bill {n}"),
                (Some(r), None) => format!("Payment {r}"),
                (None, None) => "Payment".to_owned(),
            };
            let number = vp_ref.or(bill_num).map(str::to_owned);
            pending.push(PendingLine {
                date: app.applied_on,
                line_type: StatementLineType::VendorPayment,
                number,
                description,
                amount_cents: app.amount_cents,
                effect: StatementLineEffect::Decrease,
                id: app.id,
                payment_id: Some(app.vendor_payment_id),
                invoice_id: None,
                bill_id: Some(app.bill_id),
            });
        }
    }

    // 3. Unapplied remainder of confirmed vendor payments (paid_on <= to).
    for vp in vendor_payments {
        if vp.contact_id != contact_id
            || !vp.currency.trim().eq_ignore_ascii_case(currency)
            || vp.status != VendorPaymentStatus::Confirmed
            || vp.paid_on > to
            || !vp.amount_cents.is_positive()
        {
            continue;
        }
        let applied = applied_by_vp.get(&vp.id).copied().unwrap_or(Cents::ZERO);
        let unapplied = vp
            .amount_cents
            .checked_sub(applied)
            .ok_or(ContactStatementError::Overflow("AP unapplied vendor payment"))?;
        if !unapplied.is_positive() {
            continue;
        }
        if vp.paid_on < from {
            opening = opening
                .checked_sub(unapplied)
                .ok_or(ContactStatementError::Overflow("AP opening unapplied vendor payments"))?;
        } else {
            let vp_ref = vp.payment_reference.as_deref().map(str::trim).filter(|s| !s.is_empty());
            let description = match vp_ref {
                Some(r) => format!("Unapplied vendor payment {r}"),
                None => "Unapplied vendor payment".to_owned(),
            };
            pending.push(PendingLine {
                date: vp.paid_on,
                line_type: StatementLineType::UnappliedVendorPayment,
                number: vp_ref.map(str::to_owned),
                description,
                amount_cents: unapplied,
                effect: StatementLineEffect::Decrease,
                id: vp.id,
                payment_id: Some(vp.id),
                invoice_id: None,
                bill_id: None,
            });
        }
    }

    // 4. Posted debit notes (issue_date <= to).
    for dn in debit_notes {
        if dn.contact_id != contact_id
            || !dn.currency.trim().eq_ignore_ascii_case(currency)
            || !dn.posted
            || dn.issue_date > to
            || !dn.total_cents.is_positive()
        {
            continue;
        }
        if dn.issue_date < from {
            opening = opening
                .checked_sub(dn.total_cents)
                .ok_or(ContactStatementError::Overflow("AP opening debit notes"))?;
        } else {
            let num = dn
                .debit_note_number
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let description = match num {
                Some(n) => format!("Debit Note {n}"),
                None => "Debit Note".to_owned(),
            };
            pending.push(PendingLine {
                date: dn.issue_date,
                line_type: StatementLineType::DebitNote,
                number: num.map(str::to_owned),
                description,
                amount_cents: dn.total_cents,
                effect: StatementLineEffect::Decrease,
                id: dn.id,
                payment_id: None,
                invoice_id: None,
                bill_id: None,
            });
        }
    }

    let (lines, closing_balance_cents) = finalize_lines(opening, pending)?;

    Ok(StatementSection {
        opening_balance_cents: opening,
        closing_balance_cents,
        balance_due_cents: closing_balance_cents,
        lines,
        aging,
    })
}

// ── Statement filename, merge tags, and email rendering ───────────────────────

/// Default statement email subject template.
pub const DEFAULT_STATEMENT_SUBJECT_TEMPLATE: &str = "Statement from {{ company_name }}";

/// Default statement email message template matching `BooksMailer`.
pub const DEFAULT_STATEMENT_MESSAGE_TEMPLATE: &str = "Hi {{ customer_name }},\n\n\
Attached is your statement from {{ company_name }} for {{ from_date }} to {{ to_date }}.\n\
Total due: {{ total_due }}\n\
Overdue amount: {{ overdue_amount }}\n\n\
Please let us know if you have any questions.";

/// Builds a URL/filesystem-safe slug from a contact name (`"Rose Day LA"` ->
/// `"rose-day-la"`, fallback `"contact"`).
pub fn slugify_contact_name(name: &str) -> String {
    let mut slug = String::with_capacity(name.len());
    let mut last_dash = true;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash {
            slug.push('-');
            last_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() { "contact".to_owned() } else { slug }
}

/// Safe PDF attachment/download filename matching Rails
/// `statement-<slug>-<from>-<to>.pdf`.
pub fn statement_pdf_filename(contact_name: &str, from: NaiveDate, to: NaiveDate) -> String {
    let slug = slugify_contact_name(contact_name);
    format!("statement-{slug}-{from}-{to}.pdf")
}

/// Builds the 9 statement email merge-tag values from a [`ContactStatement`].
///
/// Uses the single canonical `statement.balance_due_cents` (= closing balance)
/// for `total_due` so email and statement report never disagree.
pub fn statement_merge_values(statement: &ContactStatement, company_name: &str) -> HashMap<&'static str, String> {
    let mut values = HashMap::with_capacity(9);
    values.insert("company_name", company_name.trim().to_owned());
    values.insert("customer_name", statement.contact.name.trim().to_owned());
    values.insert("contact_name", statement.contact.name.trim().to_owned());
    values.insert("statement_date", statement.to.to_string());
    values.insert("from_date", statement.from.to_string());
    values.insert("to_date", statement.to.to_string());
    values.insert("currency", statement.currency.clone());
    values.insert(
        "total_due",
        format_money(statement.balance_due_cents, &statement.currency),
    );
    values.insert(
        "overdue_amount",
        format_money(statement.overdue_cents, &statement.currency),
    );
    values
}

/// Rendered contact statement email ready for transport or recording.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedStatementEmail {
    pub from: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub subject: String,
    pub rendered_message: String,
    pub text_body: String,
    pub html_body: String,
    pub headers: BTreeMap<String, String>,
    pub attachment_filename: String,
}

/// Parameters for [`build_contact_statement_email`].
pub struct StatementEmailInput<'a> {
    pub statement: &'a ContactStatement,
    pub company_name: &'a str,
    pub from_email: &'a str,
    pub ses_configuration_set: Option<&'a str>,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub subject_template: Option<&'a str>,
    pub message_template: Option<&'a str>,
    pub tracking: StatementTracking,
}

/// Renders a customer statement email with merge-tag substitution (unknown tags
/// left as typed), plain-text and HTML bodies, statement tracking headers, and
/// PDF attachment filename.
pub fn build_contact_statement_email(input: StatementEmailInput<'_>) -> RenderedStatementEmail {
    let company = input.company_name.trim();
    let merge_values = statement_merge_values(input.statement, company);

    let raw_subject = input
        .subject_template
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_STATEMENT_SUBJECT_TEMPLATE);
    let subject = sanitize_header_display_name(&render_merge_template(raw_subject, &merge_values));

    let raw_message = input
        .message_template
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_STATEMENT_MESSAGE_TEMPLATE);
    let rendered_message = render_merge_template(raw_message, &merge_values);

    let from = format_books_from(company, input.from_email);
    let headers = statement_tracking_headers(&input.tracking, input.ses_configuration_set);
    let attachment_filename =
        statement_pdf_filename(&input.statement.contact.name, input.statement.from, input.statement.to);

    let total_due_str = format_money(input.statement.balance_due_cents, &input.statement.currency);
    let overdue_str = format_money(input.statement.overdue_cents, &input.statement.currency);

    let text_body = format!(
        "{rendered_message}\n\n\
         Statement Summary ({} to {})\n\
         Balance Due: {total_due_str}\n\
         Overdue:     {overdue_str}\n\n\
         --\n\
         Sent via VisiBooks on behalf of {company}.\n",
        input.statement.from, input.statement.to
    );

    let message_html = escape_html(&rendered_message).replace('\n', "<br>");
    let esc_company = escape_html(company);
    let html_body = format!(
        "<p>{message_html}</p>\
         <p><strong>Statement Summary ({} to {})</strong><br>\
         Balance Due: {}<br>\
         Overdue: {}</p>\
         <p>Sent via VisiBooks on behalf of {esc_company}.</p>",
        input.statement.from,
        input.statement.to,
        escape_html(&total_due_str),
        escape_html(&overdue_str),
    );

    RenderedStatementEmail {
        from,
        to: input.to,
        cc: input.cc,
        subject,
        rendered_message,
        text_body,
        html_body,
        headers,
        attachment_filename,
    }
}

/// Re-export for callers rendering custom templates with [`statement_merge_values`].
pub fn render_statement_template(template: &str, values: &HashMap<&'static str, String>) -> String {
    let borrowed: HashMap<&str, String> = values.iter().map(|(&k, v)| (k, v.clone())).collect();
    mail::render_merge_template(template, &borrowed)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    fn id(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn customer(cid: u128, name: &str) -> StatementContact {
        StatementContact {
            id: id(cid),
            name: name.to_owned(),
            email: Some("billing@example.test".to_owned()),
            contact_type: ContactType::Customer,
        }
    }

    fn inv(
        n: u128,
        contact_id: u128,
        num: &str,
        issue_date: NaiveDate,
        due_date: NaiveDate,
        total: i64,
    ) -> ArAgingInvoice {
        ArAgingInvoice {
            id: id(n),
            contact_id: id(contact_id),
            contact_name: "Customer".to_owned(),
            invoice_number: Some(num.to_owned()),
            status: InvoiceStatus::Posted,
            issue_date,
            due_date,
            currency: "USD".to_owned(),
            total_cents: Cents(total),
            journal_entry_id: Some(id(9000 + n)),
        }
    }

    fn pmt(n: u128, contact_id: u128, received_on: NaiveDate, amount: i64, reference: Option<&str>) -> ArAgingPayment {
        ArAgingPayment {
            id: id(n),
            contact_id: id(contact_id),
            contact_name: "Customer".to_owned(),
            currency: "USD".to_owned(),
            received_on,
            amount_cents: Cents(amount),
            status: PaymentStatus::Confirmed,
            payment_reference: reference.map(str::to_owned),
            journal_entry_id: None,
        }
    }

    fn pmt_app(
        n: u128,
        payment_id: u128,
        invoice_id: u128,
        amount: i64,
        applied_on: NaiveDate,
    ) -> ArAgingPaymentApplication {
        ArAgingPaymentApplication {
            id: id(n),
            payment_id: id(payment_id),
            invoice_id: id(invoice_id),
            amount_cents: Cents(amount),
            applied_on,
            status: ApplicationStatus::Active,
        }
    }

    fn cn(n: u128, contact_id: u128, num: &str, issue_date: NaiveDate, total: i64) -> ArAgingCreditNote {
        ArAgingCreditNote {
            id: id(n),
            contact_id: id(contact_id),
            contact_name: "Customer".to_owned(),
            credit_note_number: Some(num.to_owned()),
            issue_date,
            currency: "USD".to_owned(),
            total_cents: Cents(total),
            posted: true,
            journal_entry_id: Some(id(8000 + n)),
        }
    }

    fn cn_app(
        n: u128,
        cn_id: u128,
        invoice_id: u128,
        amount: i64,
        applied_on: NaiveDate,
    ) -> ArAgingCreditNoteApplication {
        ArAgingCreditNoteApplication {
            id: id(n),
            credit_note_id: id(cn_id),
            invoice_id: id(invoice_id),
            amount_cents: Cents(amount),
            applied_on,
            active: true,
        }
    }

    #[test]
    fn partly_refunded_payment_keeps_its_unapplied_line_and_matches_aging() {
        let cid = 1;
        let invoices = vec![inv(10, cid, "INV-001", d(2026, 2, 1), d(2026, 3, 1), 100_000)];
        // $1,000 received, $500 applied, $200 refunded from the unapplied part:
        // the store passes the amount net of the refund ($800), leaving $300 unapplied.
        let mut refunded = pmt(20, cid, d(2026, 2, 10), 80_000, Some("CHK-7"));
        refunded.status = PaymentStatus::PartiallyRefunded;
        let payments = vec![refunded];
        let apps = vec![pmt_app(30, 20, 10, 50_000, d(2026, 2, 10))];

        let stmt = compute_contact_statement(&ContactStatementInput {
            contact: customer(cid, "Harbor Works"),
            from: Some(d(2026, 2, 1)),
            to: d(2026, 2, 28),
            currency: "USD",
            include_ap: false,
            invoices: &invoices,
            payment_applications: &apps,
            payments: &payments,
            credit_notes: &[],
            credit_note_applications: &[],
            bills: &[],
            vendor_payments: &[],
            bill_applications: &[],
            debit_notes: &[],
            debit_note_applications: &[],
        })
        .unwrap();

        let ar = stmt.ar.as_ref().unwrap();
        assert!(
            ar.lines
                .iter()
                .any(|l| l.line_type == StatementLineType::UnappliedPayment && l.amount_cents == Cents(30_000))
        );
        assert_eq!(stmt.balance_due_cents, Cents(20_000));
        assert_eq!(ar.aging.net_balance_cents, stmt.balance_due_cents);
    }

    #[test]
    fn payment_lines_split_into_applications_and_unapplied_remainder() {
        let cid = 1;
        let invoices = vec![
            inv(10, cid, "INV-001", d(2026, 2, 1), d(2026, 3, 1), 100_000),
            inv(11, cid, "INV-002", d(2026, 2, 5), d(2026, 3, 5), 50_000),
        ];
        // $800 payment received Feb 10: $500 applied to INV-001, $300 unapplied.
        let payments = vec![pmt(20, cid, d(2026, 2, 10), 80_000, Some("CHK-101"))];
        let apps = vec![pmt_app(30, 20, 10, 50_000, d(2026, 2, 10))];

        let stmt = compute_contact_statement(&ContactStatementInput {
            contact: customer(cid, "Harbor Works"),
            from: Some(d(2026, 2, 1)),
            to: d(2026, 2, 28),
            currency: "USD",
            include_ap: false,
            invoices: &invoices,
            payment_applications: &apps,
            payments: &payments,
            credit_notes: &[],
            credit_note_applications: &[],
            bills: &[],
            vendor_payments: &[],
            bill_applications: &[],
            debit_notes: &[],
            debit_note_applications: &[],
        })
        .unwrap();

        let ar = stmt.ar.as_ref().unwrap();
        assert_eq!(ar.opening_balance_cents, Cents::ZERO);
        assert_eq!(ar.lines.len(), 4);

        assert_eq!(ar.lines[0].line_type, StatementLineType::Invoice);
        assert_eq!(ar.lines[0].amount_cents, Cents(100_000));
        assert_eq!(ar.lines[0].running_balance_cents, Cents(100_000));

        assert_eq!(ar.lines[1].line_type, StatementLineType::Invoice);
        assert_eq!(ar.lines[1].amount_cents, Cents(50_000));
        assert_eq!(ar.lines[1].running_balance_cents, Cents(150_000));

        assert_eq!(ar.lines[2].line_type, StatementLineType::Payment);
        assert_eq!(ar.lines[2].amount_cents, Cents(50_000));
        assert_eq!(ar.lines[2].running_balance_cents, Cents(100_000));
        assert!(ar.lines[2].description.contains("INV-001"));

        assert_eq!(ar.lines[3].line_type, StatementLineType::UnappliedPayment);
        assert_eq!(ar.lines[3].amount_cents, Cents(30_000));
        assert_eq!(ar.lines[3].running_balance_cents, Cents(70_000));

        // One number everywhere: closing_balance == balance_due == aging.net_balance
        assert_eq!(ar.closing_balance_cents, Cents(70_000));
        assert_eq!(ar.balance_due_cents, Cents(70_000));
        assert_eq!(stmt.balance_due_cents, Cents(70_000));
        assert_eq!(ar.aging.gross_balance_due_cents, Cents(100_000)); // 50k on INV-001 + 50k on INV-002
        assert_eq!(ar.aging.unapplied_payments_cents, Cents(30_000));
        assert_eq!(ar.aging.net_balance_cents, Cents(70_000));
    }

    #[test]
    fn backdated_statement_ages_as_of_to_ignoring_later_payments() {
        let cid = 1;
        // Invoice issued Jan 1, due Jan 15 ($1,000), paid in full on March 10.
        let invoices = vec![inv(10, cid, "INV-001", d(2026, 1, 1), d(2026, 1, 15), 100_000)];
        let payments = vec![pmt(20, cid, d(2026, 3, 10), 100_000, Some("ACH-9"))];
        let apps = vec![pmt_app(30, 20, 10, 100_000, d(2026, 3, 10))];

        // Back-dated statement as of Feb 28: March 10 payment does NOT exist yet!
        let feb = compute_contact_statement(&ContactStatementInput {
            contact: customer(cid, "Rose Day"),
            from: None,
            to: d(2026, 2, 28),
            currency: "USD",
            include_ap: false,
            invoices: &invoices,
            payment_applications: &apps,
            payments: &payments,
            credit_notes: &[],
            credit_note_applications: &[],
            bills: &[],
            vendor_payments: &[],
            bill_applications: &[],
            debit_notes: &[],
            debit_note_applications: &[],
        })
        .unwrap();

        // Default `from` picks oldest open invoice as of Feb 28 -> 2026-01-01.
        assert_eq!(feb.from, d(2026, 1, 1));
        assert_eq!(feb.balance_due_cents, Cents(100_000));
        assert_eq!(feb.overdue_cents, Cents(100_000));
        let feb_ar = feb.ar.as_ref().unwrap();
        // 44 days past due (Jan 15 -> Feb 28) -> 31-60 bucket.
        assert_eq!(feb_ar.aging.buckets.days_31_60, Cents(100_000));
        assert_eq!(feb_ar.aging.items.len(), 1);
        assert_eq!(feb_ar.aging.items[0].days_past_due, 44);

        // Today's statement as of Mar 15: invoice is fully paid, aging is 0.
        let mar = compute_contact_statement(&ContactStatementInput {
            contact: customer(cid, "Rose Day"),
            from: Some(d(2026, 1, 1)),
            to: d(2026, 3, 15),
            currency: "USD",
            include_ap: false,
            invoices: &invoices,
            payment_applications: &apps,
            payments: &payments,
            credit_notes: &[],
            credit_note_applications: &[],
            bills: &[],
            vendor_payments: &[],
            bill_applications: &[],
            debit_notes: &[],
            debit_note_applications: &[],
        })
        .unwrap();

        assert_eq!(mar.balance_due_cents, Cents::ZERO);
        assert_eq!(mar.overdue_cents, Cents::ZERO);
        assert!(mar.ar.as_ref().unwrap().aging.items.is_empty());
    }

    #[test]
    fn applied_credit_note_is_never_double_counted_in_aging() {
        let cid = 1;
        let invoices = vec![inv(10, cid, "INV-001", d(2026, 2, 1), d(2026, 3, 1), 100_000)];
        let credit_notes = vec![cn(40, cid, "CN-001", d(2026, 2, 10), 20_000)];
        let cn_apps = vec![cn_app(50, 40, 10, 15_000, d(2026, 2, 10))];

        let stmt = compute_contact_statement(&ContactStatementInput {
            contact: customer(cid, "Coastal"),
            from: Some(d(2026, 2, 1)),
            to: d(2026, 2, 28),
            currency: "USD",
            include_ap: false,
            invoices: &invoices,
            payment_applications: &[],
            payments: &[],
            credit_notes: &credit_notes,
            credit_note_applications: &cn_apps,
            bills: &[],
            vendor_payments: &[],
            bill_applications: &[],
            debit_notes: &[],
            debit_note_applications: &[],
        })
        .unwrap();

        let ar = stmt.ar.as_ref().unwrap();
        assert_eq!(ar.closing_balance_cents, Cents(80_000));
        assert_eq!(ar.aging.gross_balance_due_cents, Cents(85_000));
        assert_eq!(ar.aging.unapplied_credit_notes_cents, Cents(5_000));
        assert_eq!(ar.aging.net_balance_cents, Cents(80_000));
        assert_eq!(stmt.balance_due_cents, Cents(80_000));
    }

    #[test]
    fn both_contact_omits_ap_unless_explicitly_requested() {
        let cid = 1;
        let both_contact = StatementContact {
            id: id(cid),
            name: "Dual Partner LLC".to_owned(),
            email: Some("ap@dual.test".to_owned()),
            contact_type: ContactType::Both,
        };
        let invoices = vec![inv(10, cid, "INV-001", d(2026, 2, 1), d(2026, 3, 1), 20_000)];
        let bills = vec![StatementBill {
            id: id(100),
            contact_id: id(cid),
            contact_name: "Dual Partner LLC".to_owned(),
            bill_number: Some("BILL-001".to_owned()),
            status: BillStatus::Posted,
            issue_date: d(2026, 2, 5),
            due_date: d(2026, 3, 5),
            currency: "USD".to_owned(),
            total_cents: Cents(30_000),
        }];

        // Default include_ap = false -> AP is omitted!
        let default_stmt = compute_contact_statement(&ContactStatementInput {
            contact: both_contact.clone(),
            from: Some(d(2026, 2, 1)),
            to: d(2026, 2, 28),
            currency: "USD",
            include_ap: false,
            invoices: &invoices,
            payment_applications: &[],
            payments: &[],
            credit_notes: &[],
            credit_note_applications: &[],
            bills: &bills,
            vendor_payments: &[],
            bill_applications: &[],
            debit_notes: &[],
            debit_note_applications: &[],
        })
        .unwrap();
        assert!(default_stmt.ar.is_some());
        assert!(default_stmt.ap.is_none());
        assert_eq!(default_stmt.balance_due_cents, Cents(20_000));

        // Explicit include_ap = true -> AP is included!
        let with_ap = compute_contact_statement(&ContactStatementInput {
            contact: both_contact,
            from: Some(d(2026, 2, 1)),
            to: d(2026, 2, 28),
            currency: "USD",
            include_ap: true,
            invoices: &invoices,
            payment_applications: &[],
            payments: &[],
            credit_notes: &[],
            credit_note_applications: &[],
            bills: &bills,
            vendor_payments: &[],
            bill_applications: &[],
            debit_notes: &[],
            debit_note_applications: &[],
        })
        .unwrap();
        assert_eq!(with_ap.ar.as_ref().unwrap().closing_balance_cents, Cents(20_000));
        assert_eq!(with_ap.ap.as_ref().unwrap().closing_balance_cents, Cents(30_000));
    }

    #[test]
    fn email_merge_tags_render_all_nine_and_leave_unknown_tags_intact() {
        let cid = 1;
        let invoices = vec![
            inv(10, cid, "INV-001", d(2026, 1, 1), d(2026, 1, 31), 20_000),
            inv(11, cid, "INV-002", d(2026, 2, 15), d(2026, 3, 15), 50_000),
        ];
        let stmt = compute_contact_statement(&ContactStatementInput {
            contact: customer(cid, "Coastal Builders"),
            from: Some(d(2026, 1, 1)),
            to: d(2026, 2, 28),
            currency: "USD",
            include_ap: false,
            invoices: &invoices,
            payment_applications: &[],
            payments: &[],
            credit_notes: &[],
            credit_note_applications: &[],
            bills: &[],
            vendor_payments: &[],
            bill_applications: &[],
            debit_notes: &[],
            debit_note_applications: &[],
        })
        .unwrap();

        let rendered = build_contact_statement_email(StatementEmailInput {
            statement: &stmt,
            company_name: "Acme Books",
            from_email: "hello@visibooks.app",
            ses_configuration_set: Some("visibooks-invoice-tracking"),
            to: vec!["ap@coastal.test".into()],
            cc: vec!["owner@acme.test".into()],
            subject_template: Some("Statement from {{ company_name }} for {{ contact_name }} ({{ unknown_tag }})"),
            message_template: Some(
                "Hi {{ customer_name }}, as of {{ statement_date }} ({{ from_date }}..{{ to_date }}, {{ currency }}): \
                 due {{ total_due }}, overdue {{ overdue_amount }}, keep {{ UNKNOWN_TAG }}.",
            ),
            tracking: StatementTracking {
                statement_send_event_id: Some("42".into()),
                schedule_id: None,
                schedule_run_key: None,
            },
        });

        assert_eq!(
            rendered.subject,
            "Statement from Acme Books for Coastal Builders ({{ unknown_tag }})"
        );
        assert_eq!(
            rendered.rendered_message,
            "Hi Coastal Builders, as of 2026-02-28 (2026-01-01..2026-02-28, USD): due $700.00, overdue $200.00, keep {{ UNKNOWN_TAG }}."
        );
        assert_eq!(
            rendered.attachment_filename,
            "statement-coastal-builders-2026-01-01-2026-02-28.pdf"
        );
        assert_eq!(
            rendered
                .headers
                .get(mail::HEADER_STATEMENT_SEND_EVENT_ID)
                .map(String::as_str),
            Some("42")
        );
    }

    proptest! {
        #[test]
        fn closing_balance_always_equals_aging_net_balance_and_running_balance(
            inv_specs in prop::collection::vec((0i64..120, 1i64..50_000), 0..12),
            pmt_specs in prop::collection::vec((0i64..120, 1i64..30_000, 0u8..101), 0..10),
            cn_specs in prop::collection::vec((0i64..120, 1i64..20_000, 0u8..101), 0..6),
            from_offset in 0i64..90,
        ) {
            let cid = 1u128;
            let base = d(2026, 1, 1);
            let to = base + chrono::Duration::days(100);
            let from = base + chrono::Duration::days(from_offset);

            let mut invoices = Vec::new();
            let mut remaining_by_inv = Vec::new();
            for (idx, (issue_off, total)) in inv_specs.into_iter().enumerate() {
                let issue_date = base + chrono::Duration::days(issue_off);
                let due_date = issue_date + chrono::Duration::days(30);
                let inv_id = (idx as u128) + 100;
                invoices.push(inv(inv_id, cid, &format!("INV-{idx:03}"), issue_date, due_date, total));
                remaining_by_inv.push((inv_id, issue_date, total));
            }

            let mut payments = Vec::new();
            let mut payment_applications = Vec::new();
            let mut app_id = 10_000u128;
            for (idx, (recv_off, amt, pct)) in pmt_specs.into_iter().enumerate() {
                let received_on = base + chrono::Duration::days(recv_off);
                let pmt_id = (idx as u128) + 1_000;
                payments.push(pmt(pmt_id, cid, received_on, amt, Some(&format!("P-{idx}"))));
                let target_apply = amt * i64::from(pct) / 100;
                let mut left = target_apply;
                for (inv_id, inv_issue, inv_rem) in &mut remaining_by_inv {
                    if left <= 0 {
                        break;
                    }
                    if *inv_rem <= 0 || *inv_issue > to {
                        continue;
                    }
                    let take = left.min(*inv_rem);
                    let applied_on = received_on.max(*inv_issue).min(to);
                    payment_applications.push(pmt_app(app_id, pmt_id, *inv_id, take, applied_on));
                    app_id += 1;
                    *inv_rem -= take;
                    left -= take;
                }
            }

            let mut credit_notes = Vec::new();
            let mut credit_note_applications = Vec::new();
            for (idx, (issue_off, total, pct)) in cn_specs.into_iter().enumerate() {
                let issue_date = base + chrono::Duration::days(issue_off);
                let cn_id = (idx as u128) + 5_000;
                credit_notes.push(cn(cn_id, cid, &format!("CN-{idx:03}"), issue_date, total));
                let target_apply = total * i64::from(pct) / 100;
                let mut left = target_apply;
                for (inv_id, inv_issue, inv_rem) in &mut remaining_by_inv {
                    if left <= 0 {
                        break;
                    }
                    if *inv_rem <= 0 || *inv_issue > to || issue_date > to {
                        continue;
                    }
                    let take = left.min(*inv_rem);
                    let applied_on = issue_date.max(*inv_issue).min(to);
                    credit_note_applications.push(cn_app(app_id, cn_id, *inv_id, take, applied_on));
                    app_id += 1;
                    *inv_rem -= take;
                    left -= take;
                }
            }

            let stmt = compute_contact_statement(&ContactStatementInput {
                contact: customer(cid, "Prop Customer"),
                from: Some(from),
                to,
                currency: "USD",
                include_ap: false,
                invoices: &invoices,
                payment_applications: &payment_applications,
                payments: &payments,
                credit_notes: &credit_notes,
                credit_note_applications: &credit_note_applications,
                bills: &[],
                vendor_payments: &[],
                bill_applications: &[],
            debit_notes: &[],
            debit_note_applications: &[],
            })
            .unwrap();

            let ar = stmt.ar.as_ref().unwrap();
            // 1. Running balance matches opening + increases - decreases.
            let mut expected_running = ar.opening_balance_cents;
            for line in &ar.lines {
                prop_assert!(line.date >= from && line.date <= to);
                expected_running = match line.effect {
                    StatementLineEffect::Increase => expected_running + line.amount_cents,
                    StatementLineEffect::Decrease => expected_running - line.amount_cents,
                };
                prop_assert_eq!(line.running_balance_cents, expected_running);
            }
            prop_assert_eq!(ar.closing_balance_cents, expected_running);
            // 2. One number everywhere: closing_balance == balance_due == aging.net_balance.
            prop_assert_eq!(ar.balance_due_cents, ar.closing_balance_cents);
            prop_assert_eq!(stmt.balance_due_cents, ar.closing_balance_cents);
            prop_assert_eq!(ar.aging.net_balance_cents, ar.closing_balance_cents);
            // 3. Aging buckets sum to gross balance due.
            prop_assert_eq!(ar.aging.buckets.total().unwrap(), ar.aging.gross_balance_due_cents);
        }
    }
}

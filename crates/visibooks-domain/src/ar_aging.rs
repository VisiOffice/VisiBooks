//! Single accounts receivable (A/R) aging calculation (issue #83).
//!
//! Pure domain rules with no I/O, no clock, and no database. Used everywhere
//! A/R aging is computed:
//! - `report.ar_aging` command and `get_ar_aging` MCP verb
//! - `visibooks-import-rails verify-import` cutover verification
//! - `SEAM(#80)`: customer statements will call [`compute_ar_aging`] filtered
//!   to one contact and currency so statements share the exact same as-of
//!   balances, buckets, and separate unapplied payment/credit lines.
//!
//! ## Core rules
//!
//! - **As-of correctness:** only `Posted` invoices with `issue_date <= as_of`
//!   are included; each invoice's balance as of `as_of` is
//!   `total_cents - sum(active payment applications with applied_on <= as_of)
//!   - sum(active credit note applications with applied_on <= as_of)`.
//!   Invoices with balance `<= 0` as of `as_of` are excluded.
//! - **Buckets:** `current` (0 days), `1-30` (1..=30), `31-60` (31..=60),
//!   `61-90` (61..=90), `91+` (>= 91), measured as `max(as_of - ref_date, 0)`
//!   where `ref_date` is `due_date` by default or `issue_date` when requested.
//! - **Unapplied payments & credits:** confirmed payments received on or before
//!   `as_of` (and posted credit notes issued on or before `as_of`, `SEAM(#73)`)
//!   with positive unapplied remainder as of `as_of` are shown on separate
//!   unapplied lines and NEVER netted into aging buckets.
//! - **Multi-currency:** all currencies are retained and grouped by ISO currency
//!   code; amounts from different currencies are never summed together.
//! - **`issue_date_collapsed` warning:** flagged when at least two open invoices
//!   and at least half of all open invoices share a single `issue_date`, which
//!   usually indicates imported invoices had their issue dates collapsed.
//! - **A/R control tie-out:** when the company's A/R control account balance as
//!   of `as_of` is supplied, the functional-currency net A/R subledger balance
//!   (`gross - unapplied_payments - unapplied_credit_notes`) is compared against
//!   it and any difference is reported explicitly.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::Cents;
use crate::invoice::InvoiceStatus;
use crate::payment::{ApplicationStatus, PaymentStatus};

/// Errors returned by [`compute_ar_aging`].
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ArAgingError {
    #[error("arithmetic overflow while computing AR aging: {0}")]
    Overflow(&'static str),
}

/// Date column used to calculate invoice age and bucket placement.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgingDateBasis {
    #[default]
    DueDate,
    IssueDate,
}

impl AgingDateBasis {
    pub const fn as_str(self) -> &'static str {
        match self {
            AgingDateBasis::DueDate => "due_date",
            AgingDateBasis::IssueDate => "issue_date",
        }
    }
}

/// Standard five-tier A/R aging bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AgingBucket {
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

impl AgingBucket {
    /// Classifies `days_past_due` (floored at 0) into its aging bucket.
    pub const fn from_days(days_past_due: i64) -> Self {
        if days_past_due <= 0 {
            AgingBucket::Current
        } else if days_past_due <= 30 {
            AgingBucket::Days1To30
        } else if days_past_due <= 60 {
            AgingBucket::Days31To60
        } else if days_past_due <= 90 {
            AgingBucket::Days61To90
        } else {
            AgingBucket::Days91Plus
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            AgingBucket::Current => "current",
            AgingBucket::Days1To30 => "1-30",
            AgingBucket::Days31To60 => "31-60",
            AgingBucket::Days61To90 => "61-90",
            AgingBucket::Days91Plus => "91+",
        }
    }
}

/// Open invoice amounts grouped by aging bucket.
///
/// Unapplied payments and unapplied credit notes are NEVER netted into these
/// buckets; they appear in their own separate lines and totals.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgingBuckets {
    #[serde(rename = "current")]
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

impl AgingBuckets {
    pub fn add(&mut self, bucket: AgingBucket, amount: Cents) -> Result<(), ArAgingError> {
        let slot = match bucket {
            AgingBucket::Current => &mut self.current,
            AgingBucket::Days1To30 => &mut self.days_1_30,
            AgingBucket::Days31To60 => &mut self.days_31_60,
            AgingBucket::Days61To90 => &mut self.days_61_90,
            AgingBucket::Days91Plus => &mut self.days_91_plus,
        };
        *slot = slot.checked_add(amount).ok_or(ArAgingError::Overflow("bucket total"))?;
        Ok(())
    }

    pub fn total(self) -> Result<Cents, ArAgingError> {
        self.current
            .checked_add(self.days_1_30)
            .and_then(|s| s.checked_add(self.days_31_60))
            .and_then(|s| s.checked_add(self.days_61_90))
            .and_then(|s| s.checked_add(self.days_91_plus))
            .ok_or(ArAgingError::Overflow("buckets grand total"))
    }
}

/// One customer invoice supplied to [`compute_ar_aging`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArAgingInvoice {
    pub id: Uuid,
    pub contact_id: Uuid,
    pub contact_name: String,
    pub invoice_number: Option<String>,
    pub status: InvoiceStatus,
    pub issue_date: NaiveDate,
    pub due_date: NaiveDate,
    pub currency: String,
    pub total_cents: Cents,
    pub journal_entry_id: Option<Uuid>,
}

/// One customer payment application supplied to [`compute_ar_aging`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArAgingPaymentApplication {
    pub id: Uuid,
    pub payment_id: Uuid,
    pub invoice_id: Uuid,
    pub amount_cents: Cents,
    pub applied_on: NaiveDate,
    pub status: ApplicationStatus,
}

/// One customer payment supplied to [`compute_ar_aging`] for computing
/// separate unapplied payment lines as of `as_of`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArAgingPayment {
    pub id: Uuid,
    pub contact_id: Uuid,
    pub contact_name: String,
    pub currency: String,
    pub received_on: NaiveDate,
    pub amount_cents: Cents,
    pub status: PaymentStatus,
    pub payment_reference: Option<String>,
    pub journal_entry_id: Option<Uuid>,
}

/// One customer credit note supplied to [`compute_ar_aging`].
///
/// SEAM(#73): Credit notes are built in parallel under #73. Callers pass an
/// empty slice until #73 lands; once #73 merges, load posted credit notes here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArAgingCreditNote {
    pub id: Uuid,
    pub contact_id: Uuid,
    pub contact_name: String,
    pub credit_note_number: Option<String>,
    pub issue_date: NaiveDate,
    pub currency: String,
    pub total_cents: Cents,
    pub posted: bool,
    pub journal_entry_id: Option<Uuid>,
}

/// One credit note application to an invoice supplied to [`compute_ar_aging`].
///
/// SEAM(#73): Credit note applications are built in parallel under #73. Callers
/// pass an empty slice until #73 lands; once #73 merges, load active credit
/// note applications dated on or before `as_of` here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArAgingCreditNoteApplication {
    pub id: Uuid,
    pub credit_note_id: Uuid,
    pub invoice_id: Uuid,
    pub amount_cents: Cents,
    pub applied_on: NaiveDate,
    pub active: bool,
}

/// One A/R GL control account's balance as of `as_of`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArControlAccountRef {
    pub account_id: Uuid,
    pub number: String,
    pub name: String,
    pub balance_cents: Cents,
}

/// Functional-currency A/R GL control account balance as of `as_of`, supplied
/// to [`compute_ar_aging`] for the control account tie-out check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArControlTieOutInput {
    pub currency: String,
    pub accounts: Vec<ArControlAccountRef>,
    pub total_balance_cents: Cents,
}

/// All pure inputs for [`compute_ar_aging`].
#[derive(Debug, Clone, Copy)]
pub struct ArAgingInput<'a> {
    pub as_of: NaiveDate,
    pub date_basis: AgingDateBasis,
    pub invoices: &'a [ArAgingInvoice],
    pub payment_applications: &'a [ArAgingPaymentApplication],
    pub payments: &'a [ArAgingPayment],
    /// SEAM(#73): empty until credit notes land in #73.
    pub credit_notes: &'a [ArAgingCreditNote],
    /// SEAM(#73): empty until credit note applications land in #73.
    pub credit_note_applications: &'a [ArAgingCreditNoteApplication],
    pub control_account: Option<&'a ArControlTieOutInput>,
}

/// One open invoice row in the A/R aging report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArAgingInvoiceRow {
    pub invoice_id: Uuid,
    pub invoice_number: Option<String>,
    pub contact_id: Uuid,
    pub contact_name: String,
    pub currency: String,
    pub issue_date: NaiveDate,
    pub due_date: NaiveDate,
    pub total_cents: Cents,
    pub applied_payment_cents: Cents,
    pub applied_credit_cents: Cents,
    pub balance_due_cents: Cents,
    pub days_past_due: i64,
    pub bucket: AgingBucket,
    pub gl_recorded: bool,
    pub journal_entry_id: Option<Uuid>,
}

/// Per-customer rollup within one currency group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArAgingCustomerRow {
    pub contact_id: Uuid,
    pub contact_name: String,
    pub currency: String,
    pub invoice_count: usize,
    pub without_ledger_entry: usize,
    pub buckets: AgingBuckets,
    pub gross_balance_due_cents: Cents,
    pub unapplied_payments_cents: Cents,
    pub unapplied_credit_notes_cents: Cents,
    pub net_balance_cents: Cents,
}

/// One unapplied confirmed customer payment as of `as_of` (shown separately,
/// never netted into aging buckets).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnappliedPaymentRow {
    pub payment_id: Uuid,
    pub contact_id: Uuid,
    pub contact_name: String,
    pub currency: String,
    pub received_on: NaiveDate,
    pub payment_reference: Option<String>,
    pub amount_cents: Cents,
    pub applied_cents: Cents,
    pub unapplied_cents: Cents,
    pub gl_recorded: bool,
    pub journal_entry_id: Option<Uuid>,
}

/// One unapplied posted customer credit note as of `as_of` (shown separately,
/// never netted into aging buckets; `SEAM(#73)`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnappliedCreditNoteRow {
    pub credit_note_id: Uuid,
    pub contact_id: Uuid,
    pub contact_name: String,
    pub currency: String,
    pub credit_note_number: Option<String>,
    pub issue_date: NaiveDate,
    pub total_cents: Cents,
    pub applied_cents: Cents,
    pub unapplied_cents: Cents,
    pub gl_recorded: bool,
    pub journal_entry_id: Option<Uuid>,
}

/// Aggregate totals for one currency group.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArAgingCurrencyTotals {
    pub invoice_count: usize,
    pub without_ledger_entry: usize,
    pub buckets: AgingBuckets,
    pub gross_balance_due_cents: Cents,
    pub unapplied_payment_count: usize,
    pub unapplied_payments_cents: Cents,
    pub unapplied_credit_note_count: usize,
    pub unapplied_credit_notes_cents: Cents,
    pub net_balance_cents: Cents,
}

/// Complete A/R aging section for one currency.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArAgingCurrencyGroup {
    pub currency: String,
    pub totals: ArAgingCurrencyTotals,
    pub invoices: Vec<ArAgingInvoiceRow>,
    pub customers: Vec<ArAgingCustomerRow>,
    pub unapplied_payments: Vec<UnappliedPaymentRow>,
    pub unapplied_credit_notes: Vec<UnappliedCreditNoteRow>,
}

/// Tie-out comparing the functional-currency A/R subledger net balance against
/// the A/R GL control account balance as of `as_of`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArControlTieOut {
    pub currency: String,
    pub accounts: Vec<ArControlAccountRef>,
    pub control_balance_cents: Cents,
    pub subledger_gross_cents: Cents,
    pub unapplied_payments_cents: Cents,
    pub unapplied_credit_notes_cents: Cents,
    pub subledger_net_cents: Cents,
    /// `subledger_net_cents - control_balance_cents`. Zero when tied.
    pub difference_cents: Cents,
    /// True when open A/R items also exist in non-functional currencies.
    pub has_foreign_currency_items: bool,
    /// True iff `difference_cents == 0` and `!has_foreign_currency_items`.
    pub ties: bool,
}

/// Complete A/R aging report produced by [`compute_ar_aging`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArAgingReport {
    pub as_of: NaiveDate,
    pub date_basis: AgingDateBasis,
    pub invoice_count: usize,
    pub without_ledger_entry: usize,
    pub issue_date_collapsed: bool,
    pub issue_date_top_share: f64,
    pub currencies: Vec<ArAgingCurrencyGroup>,
    pub control_tie_out: Option<ArControlTieOut>,
    pub warnings: Vec<String>,
}

fn norm_currency(raw: &str) -> String {
    raw.trim().to_ascii_uppercase()
}

struct CurrencyAccumulator {
    totals: ArAgingCurrencyTotals,
    invoices: Vec<ArAgingInvoiceRow>,
    customers: HashMap<Uuid, ArAgingCustomerRow>,
    unapplied_payments: Vec<UnappliedPaymentRow>,
    unapplied_credit_notes: Vec<UnappliedCreditNoteRow>,
}

impl CurrencyAccumulator {
    fn new() -> Self {
        Self {
            totals: ArAgingCurrencyTotals::default(),
            invoices: Vec::new(),
            customers: HashMap::new(),
            unapplied_payments: Vec::new(),
            unapplied_credit_notes: Vec::new(),
        }
    }

    fn customer_mut(&mut self, contact_id: Uuid, contact_name: &str, currency: &str) -> &mut ArAgingCustomerRow {
        self.customers.entry(contact_id).or_insert_with(|| ArAgingCustomerRow {
            contact_id,
            contact_name: contact_name.to_owned(),
            currency: currency.to_owned(),
            invoice_count: 0,
            without_ledger_entry: 0,
            buckets: AgingBuckets::default(),
            gross_balance_due_cents: Cents::ZERO,
            unapplied_payments_cents: Cents::ZERO,
            unapplied_credit_notes_cents: Cents::ZERO,
            net_balance_cents: Cents::ZERO,
        })
    }
}

/// The ONE pure domain function for accounts receivable aging across VisiBooks.
///
/// Computes as-of open invoice balances from posted invoices (`issue_date <= as_of`)
/// and active payment/credit applications (`applied_on <= as_of`), buckets open
/// invoices into `current` / `1-30` / `31-60` / `61-90` / `91+`, rolls up per
/// customer (including counts of open invoices without a journal entry), separates
/// unapplied confirmed payments and unapplied posted credit notes (`SEAM(#73)`)
/// without ever netting them into buckets, groups all currencies cleanly, checks
/// for collapsed issue dates, and ties the functional-currency net balance to the
/// A/R control account when provided.
///
/// SEAM(#80): Customer statements will call this function filtered to a single
/// customer and currency so statements and reports never disagree.
pub fn compute_ar_aging(input: ArAgingInput<'_>) -> Result<ArAgingReport, ArAgingError> {
    let as_of = input.as_of;

    // 1. Collect posted invoices on or before `as_of`.
    let mut eligible_invoices: HashMap<Uuid, &ArAgingInvoice> = HashMap::new();
    for inv in input.invoices {
        if inv.status == InvoiceStatus::Posted && inv.issue_date <= as_of && inv.total_cents.is_positive() {
            eligible_invoices.insert(inv.id, inv);
        }
    }

    // 2. Sum active payment applications dated on or before `as_of` against eligible invoices.
    let mut applied_payments_by_invoice: HashMap<Uuid, Cents> = HashMap::new();
    let mut applied_by_payment: HashMap<Uuid, Cents> = HashMap::new();
    for app in input.payment_applications {
        if app.status != ApplicationStatus::Active
            || app.applied_on > as_of
            || !app.amount_cents.is_positive()
            || !eligible_invoices.contains_key(&app.invoice_id)
        {
            continue;
        }
        let inv_slot = applied_payments_by_invoice.entry(app.invoice_id).or_insert(Cents::ZERO);
        *inv_slot = inv_slot
            .checked_add(app.amount_cents)
            .ok_or(ArAgingError::Overflow("invoice payment applications"))?;

        let pmt_slot = applied_by_payment.entry(app.payment_id).or_insert(Cents::ZERO);
        *pmt_slot = pmt_slot
            .checked_add(app.amount_cents)
            .ok_or(ArAgingError::Overflow("payment applied total"))?;
    }

    // 3. SEAM(#73): Sum active credit note applications dated on or before `as_of` against eligible invoices.
    let mut applied_credits_by_invoice: HashMap<Uuid, Cents> = HashMap::new();
    let mut applied_by_credit_note: HashMap<Uuid, Cents> = HashMap::new();
    for app in input.credit_note_applications {
        if !app.active
            || app.applied_on > as_of
            || !app.amount_cents.is_positive()
            || !eligible_invoices.contains_key(&app.invoice_id)
        {
            continue;
        }
        let inv_slot = applied_credits_by_invoice.entry(app.invoice_id).or_insert(Cents::ZERO);
        *inv_slot = inv_slot
            .checked_add(app.amount_cents)
            .ok_or(ArAgingError::Overflow("invoice credit applications"))?;

        let cn_slot = applied_by_credit_note.entry(app.credit_note_id).or_insert(Cents::ZERO);
        *cn_slot = cn_slot
            .checked_add(app.amount_cents)
            .ok_or(ArAgingError::Overflow("credit note applied total"))?;
    }

    // 4. Bucket open invoices per currency and per customer, tracking issue-date tally.
    let mut by_currency: BTreeMap<String, CurrencyAccumulator> = BTreeMap::new();
    let mut issue_date_tally: BTreeMap<NaiveDate, usize> = BTreeMap::new();
    let mut total_invoice_count: usize = 0;
    let mut total_without_ledger_entry: usize = 0;

    for inv in input.invoices {
        if !eligible_invoices.contains_key(&inv.id) {
            continue;
        }
        let applied_payment_cents = applied_payments_by_invoice.get(&inv.id).copied().unwrap_or(Cents::ZERO);
        let applied_credit_cents = applied_credits_by_invoice.get(&inv.id).copied().unwrap_or(Cents::ZERO);
        let total_applied = applied_payment_cents
            .checked_add(applied_credit_cents)
            .ok_or(ArAgingError::Overflow("invoice total applied"))?;
        let balance_due_cents = inv
            .total_cents
            .checked_sub(total_applied)
            .ok_or(ArAgingError::Overflow("invoice balance due"))?;

        if !balance_due_cents.is_positive() {
            continue;
        }

        let ref_date = match input.date_basis {
            AgingDateBasis::DueDate => inv.due_date,
            AgingDateBasis::IssueDate => inv.issue_date,
        };
        let days_past_due = (as_of - ref_date).num_days().max(0);
        let bucket = AgingBucket::from_days(days_past_due);
        let gl_recorded = inv.journal_entry_id.is_some();
        let currency = norm_currency(&inv.currency);

        *issue_date_tally.entry(inv.issue_date).or_insert(0) += 1;
        total_invoice_count += 1;
        if !gl_recorded {
            total_without_ledger_entry += 1;
        }

        let acc = by_currency
            .entry(currency.clone())
            .or_insert_with(CurrencyAccumulator::new);

        acc.totals.invoice_count += 1;
        if !gl_recorded {
            acc.totals.without_ledger_entry += 1;
        }
        acc.totals.buckets.add(bucket, balance_due_cents)?;
        acc.totals.gross_balance_due_cents = acc
            .totals
            .gross_balance_due_cents
            .checked_add(balance_due_cents)
            .ok_or(ArAgingError::Overflow("currency gross balance"))?;

        let cust = acc.customer_mut(inv.contact_id, &inv.contact_name, &currency);
        cust.invoice_count += 1;
        if !gl_recorded {
            cust.without_ledger_entry += 1;
        }
        cust.buckets.add(bucket, balance_due_cents)?;
        cust.gross_balance_due_cents = cust
            .gross_balance_due_cents
            .checked_add(balance_due_cents)
            .ok_or(ArAgingError::Overflow("customer gross balance"))?;

        acc.invoices.push(ArAgingInvoiceRow {
            invoice_id: inv.id,
            invoice_number: inv.invoice_number.clone(),
            contact_id: inv.contact_id,
            contact_name: inv.contact_name.clone(),
            currency,
            issue_date: inv.issue_date,
            due_date: inv.due_date,
            total_cents: inv.total_cents,
            applied_payment_cents,
            applied_credit_cents,
            balance_due_cents,
            days_past_due,
            bucket,
            gl_recorded,
            journal_entry_id: inv.journal_entry_id,
        });
    }

    // 5. Collect unapplied confirmed payments received on or before `as_of`
    //    as separate lines (never netted into any aging bucket).
    for pmt in input.payments {
        // Partly refunded payments still hold money; callers pass their amount
        // net of refunds as of `as_of` (#75).
        let received = matches!(
            pmt.status,
            PaymentStatus::Confirmed | PaymentStatus::PartiallyRefunded | PaymentStatus::Refunded
        );
        if !received || pmt.received_on > as_of || !pmt.amount_cents.is_positive() {
            continue;
        }
        let applied_cents = applied_by_payment.get(&pmt.id).copied().unwrap_or(Cents::ZERO);
        let unapplied_cents = pmt
            .amount_cents
            .checked_sub(applied_cents)
            .ok_or(ArAgingError::Overflow("payment unapplied remainder"))?;
        if !unapplied_cents.is_positive() {
            continue;
        }

        let currency = norm_currency(&pmt.currency);
        let acc = by_currency
            .entry(currency.clone())
            .or_insert_with(CurrencyAccumulator::new);

        acc.totals.unapplied_payment_count += 1;
        acc.totals.unapplied_payments_cents = acc
            .totals
            .unapplied_payments_cents
            .checked_add(unapplied_cents)
            .ok_or(ArAgingError::Overflow("currency unapplied payments"))?;

        let cust = acc.customer_mut(pmt.contact_id, &pmt.contact_name, &currency);
        cust.unapplied_payments_cents = cust
            .unapplied_payments_cents
            .checked_add(unapplied_cents)
            .ok_or(ArAgingError::Overflow("customer unapplied payments"))?;

        acc.unapplied_payments.push(UnappliedPaymentRow {
            payment_id: pmt.id,
            contact_id: pmt.contact_id,
            contact_name: pmt.contact_name.clone(),
            currency,
            received_on: pmt.received_on,
            payment_reference: pmt.payment_reference.clone(),
            amount_cents: pmt.amount_cents,
            applied_cents,
            unapplied_cents,
            gl_recorded: pmt.journal_entry_id.is_some(),
            journal_entry_id: pmt.journal_entry_id,
        });
    }

    // 6. SEAM(#73): Collect unapplied posted credit notes issued on or before
    //    `as_of` as separate lines (never netted into any aging bucket).
    for cn in input.credit_notes {
        if !cn.posted || cn.issue_date > as_of || !cn.total_cents.is_positive() {
            continue;
        }
        let applied_cents = applied_by_credit_note.get(&cn.id).copied().unwrap_or(Cents::ZERO);
        let unapplied_cents = cn
            .total_cents
            .checked_sub(applied_cents)
            .ok_or(ArAgingError::Overflow("credit note unapplied remainder"))?;
        if !unapplied_cents.is_positive() {
            continue;
        }

        let currency = norm_currency(&cn.currency);
        let acc = by_currency
            .entry(currency.clone())
            .or_insert_with(CurrencyAccumulator::new);

        acc.totals.unapplied_credit_note_count += 1;
        acc.totals.unapplied_credit_notes_cents = acc
            .totals
            .unapplied_credit_notes_cents
            .checked_add(unapplied_cents)
            .ok_or(ArAgingError::Overflow("currency unapplied credit notes"))?;

        let cust = acc.customer_mut(cn.contact_id, &cn.contact_name, &currency);
        cust.unapplied_credit_notes_cents = cust
            .unapplied_credit_notes_cents
            .checked_add(unapplied_cents)
            .ok_or(ArAgingError::Overflow("customer unapplied credit notes"))?;

        acc.unapplied_credit_notes.push(UnappliedCreditNoteRow {
            credit_note_id: cn.id,
            contact_id: cn.contact_id,
            contact_name: cn.contact_name.clone(),
            currency,
            credit_note_number: cn.credit_note_number.clone(),
            issue_date: cn.issue_date,
            total_cents: cn.total_cents,
            applied_cents,
            unapplied_cents,
            gl_recorded: cn.journal_entry_id.is_some(),
            journal_entry_id: cn.journal_entry_id,
        });
    }

    // 7. Finalize per-currency groups with deterministic ordering and net totals.
    let mut currencies: Vec<ArAgingCurrencyGroup> = Vec::with_capacity(by_currency.len());
    for (currency, mut acc) in by_currency {
        acc.totals.net_balance_cents = acc
            .totals
            .gross_balance_due_cents
            .checked_sub(acc.totals.unapplied_payments_cents)
            .and_then(|v| v.checked_sub(acc.totals.unapplied_credit_notes_cents))
            .ok_or(ArAgingError::Overflow("currency net balance"))?;

        acc.invoices.sort_by(|a, b| {
            a.due_date
                .cmp(&b.due_date)
                .then_with(|| a.issue_date.cmp(&b.issue_date))
                .then_with(|| a.invoice_number.cmp(&b.invoice_number))
                .then_with(|| a.invoice_id.cmp(&b.invoice_id))
        });

        let mut customers: Vec<ArAgingCustomerRow> = Vec::with_capacity(acc.customers.len());
        for mut cust in acc.customers.into_values() {
            cust.net_balance_cents = cust
                .gross_balance_due_cents
                .checked_sub(cust.unapplied_payments_cents)
                .and_then(|v| v.checked_sub(cust.unapplied_credit_notes_cents))
                .ok_or(ArAgingError::Overflow("customer net balance"))?;
            customers.push(cust);
        }
        customers.sort_by(|a, b| {
            Reverse(a.gross_balance_due_cents)
                .cmp(&Reverse(b.gross_balance_due_cents))
                .then_with(|| Reverse(a.net_balance_cents).cmp(&Reverse(b.net_balance_cents)))
                .then_with(|| a.contact_name.cmp(&b.contact_name))
                .then_with(|| a.contact_id.cmp(&b.contact_id))
        });

        acc.unapplied_payments.sort_by(|a, b| {
            a.received_on
                .cmp(&b.received_on)
                .then_with(|| a.payment_id.cmp(&b.payment_id))
        });
        acc.unapplied_credit_notes.sort_by(|a, b| {
            a.issue_date
                .cmp(&b.issue_date)
                .then_with(|| a.credit_note_id.cmp(&b.credit_note_id))
        });

        currencies.push(ArAgingCurrencyGroup {
            currency,
            totals: acc.totals,
            invoices: acc.invoices,
            customers,
            unapplied_payments: acc.unapplied_payments,
            unapplied_credit_notes: acc.unapplied_credit_notes,
        });
    }

    // 8. Check for collapsed issue dates (at least half of open invoices share
    //    one issue date, requiring at least two open invoices to actually share
    //    a date so a lone open invoice or two distinct dates never false-alarms).
    let (top_issue_date, max_issue_count) = issue_date_tally
        .iter()
        .max_by(|(d1, c1), (d2, c2)| c1.cmp(c2).then_with(|| d2.cmp(d1)))
        .map(|(&d, &c)| (Some(d), c))
        .unwrap_or((None, 0));

    let issue_date_collapsed = max_issue_count >= 2 && max_issue_count.saturating_mul(2) >= total_invoice_count;
    let issue_date_top_share = if total_invoice_count == 0 {
        0.0
    } else {
        // Exact half-up rounding to 3 decimal places using integer arithmetic.
        let thousandths =
            ((max_issue_count as u128) * 1_000 + (total_invoice_count as u128) / 2) / (total_invoice_count as u128);
        (thousandths as f64) / 1_000.0
    };

    let mut warnings: Vec<String> = Vec::new();
    if issue_date_collapsed && let Some(top_date) = top_issue_date {
        warnings.push(format!(
            "issue_date_collapsed: {max_issue_count} of {total_invoice_count} open invoices ({:.1}%) share issue date {top_date}; check imported issue dates before relying on date_basis=issue_date",
            issue_date_top_share * 100.0
        ));
    }

    // 9. Tie functional-currency net A/R balance to the A/R control account.
    let control_tie_out = if let Some(ctrl) = input.control_account {
        let ctrl_currency = norm_currency(&ctrl.currency);
        let group_totals = currencies
            .iter()
            .find(|g| g.currency == ctrl_currency)
            .map(|g| g.totals)
            .unwrap_or_default();
        let difference_cents = group_totals
            .net_balance_cents
            .checked_sub(ctrl.total_balance_cents)
            .ok_or(ArAgingError::Overflow("control tie-out difference"))?;
        let has_foreign_currency_items = currencies.iter().any(|g| g.currency != ctrl_currency);
        let ties = difference_cents == Cents::ZERO && !has_foreign_currency_items;

        if difference_cents != Cents::ZERO {
            warnings.push(format!(
                "ar_control_mismatch: A/R aging net balance ({}) differs from A/R control account ({}) by {} in {ctrl_currency}",
                group_totals.net_balance_cents, ctrl.total_balance_cents, difference_cents
            ));
        }
        if has_foreign_currency_items {
            warnings.push(format!(
                "ar_control_foreign_currency: open A/R items exist outside {ctrl_currency}; control tie-out compares only {ctrl_currency} subledger items against the functional-currency A/R control account"
            ));
        }

        Some(ArControlTieOut {
            currency: ctrl_currency,
            accounts: ctrl.accounts.clone(),
            control_balance_cents: ctrl.total_balance_cents,
            subledger_gross_cents: group_totals.gross_balance_due_cents,
            unapplied_payments_cents: group_totals.unapplied_payments_cents,
            unapplied_credit_notes_cents: group_totals.unapplied_credit_notes_cents,
            subledger_net_cents: group_totals.net_balance_cents,
            difference_cents,
            has_foreign_currency_items,
            ties,
        })
    } else {
        None
    };

    Ok(ArAgingReport {
        as_of,
        date_basis: input.date_basis,
        invoice_count: total_invoice_count,
        without_ledger_entry: total_without_ledger_entry,
        issue_date_collapsed,
        issue_date_top_share,
        currencies,
        control_tie_out,
        warnings,
    })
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

    fn posted_inv(
        id: u128,
        contact_id: u128,
        contact_name: &str,
        total: i64,
        issue_date: NaiveDate,
        due_date: NaiveDate,
    ) -> ArAgingInvoice {
        ArAgingInvoice {
            id: uid(id),
            contact_id: uid(contact_id),
            contact_name: contact_name.into(),
            invoice_number: Some(format!("INV-{id:05}")),
            status: InvoiceStatus::Posted,
            issue_date,
            due_date,
            currency: "USD".into(),
            total_cents: Cents(total),
            journal_entry_id: Some(uid(10_000 + id)),
        }
    }

    // ── Ported from Rails spec/requests/api/v1/books/agent_ar_spec.rb ────────

    #[test]
    fn buckets_open_invoices_by_due_date() {
        let invoices = vec![
            posted_inv(1, 100, "Customer Alpha", 100_000, d(2026, 1, 15), d(2026, 3, 1)), // 10 days -> 1-30
            posted_inv(2, 100, "Customer Alpha", 200_000, d(2026, 1, 15), d(2026, 1, 1)), // 69 days -> 61-90
            posted_inv(3, 200, "Customer Beta", 50_000, d(2026, 1, 15), d(2026, 4, 1)),   // not due -> current
        ];

        let report = compute_ar_aging(ArAgingInput {
            as_of: d(2026, 3, 11),
            date_basis: AgingDateBasis::DueDate,
            invoices: &invoices,
            payment_applications: &[],
            payments: &[],
            credit_notes: &[],
            credit_note_applications: &[],
            control_account: None,
        })
        .unwrap();

        assert_eq!(report.date_basis, AgingDateBasis::DueDate);
        assert_eq!(report.invoice_count, 3);
        assert_eq!(report.currencies.len(), 1);
        let usd = &report.currencies[0];
        assert_eq!(usd.currency, "USD");
        assert_eq!(usd.totals.gross_balance_due_cents, Cents(350_000));
        assert_eq!(usd.totals.net_balance_cents, Cents(350_000));
        assert_eq!(usd.totals.buckets.current, Cents(50_000));
        assert_eq!(usd.totals.buckets.days_1_30, Cents(100_000));
        assert_eq!(usd.totals.buckets.days_31_60, Cents::ZERO);
        assert_eq!(usd.totals.buckets.days_61_90, Cents(200_000));
        assert_eq!(usd.totals.buckets.days_91_plus, Cents::ZERO);
    }

    #[test]
    fn breaks_balance_out_by_customer_largest_first_and_counts_without_ledger_entry() {
        let mut inv_a = posted_inv(1, 100, "Customer Alpha", 300_000, d(2026, 1, 15), d(2026, 2, 15));
        inv_a.journal_entry_id = None; // migrated invoice with no journal entry
        let inv_b = posted_inv(2, 200, "Customer Beta", 50_000, d(2026, 1, 15), d(2026, 2, 15));
        let invoices = vec![inv_b, inv_a];

        let report = compute_ar_aging(ArAgingInput {
            as_of: d(2026, 3, 11),
            date_basis: AgingDateBasis::DueDate,
            invoices: &invoices,
            payment_applications: &[],
            payments: &[],
            credit_notes: &[],
            credit_note_applications: &[],
            control_account: None,
        })
        .unwrap();

        let customers = &report.currencies[0].customers;
        assert_eq!(customers.len(), 2);
        assert_eq!(customers[0].contact_name, "Customer Alpha");
        assert_eq!(customers[0].gross_balance_due_cents, Cents(300_000));
        assert_eq!(customers[0].without_ledger_entry, 1);
        assert_eq!(customers[1].contact_name, "Customer Beta");
        assert_eq!(customers[1].gross_balance_due_cents, Cents(50_000));
        assert_eq!(customers[1].without_ledger_entry, 0);
        assert_eq!(report.without_ledger_entry, 1);
    }

    #[test]
    fn flags_collapsed_issue_dates_and_avoids_false_alarm_for_distinct_or_single() {
        let collapsed = vec![
            posted_inv(1, 100, "Alpha", 100_000, d(2026, 1, 15), d(2026, 2, 15)),
            posted_inv(2, 100, "Alpha", 100_000, d(2026, 1, 15), d(2026, 2, 20)),
            posted_inv(3, 100, "Alpha", 100_000, d(2026, 1, 15), d(2026, 2, 25)),
        ];
        let rep = compute_ar_aging(ArAgingInput {
            as_of: d(2026, 3, 11),
            date_basis: AgingDateBasis::DueDate,
            invoices: &collapsed,
            payment_applications: &[],
            payments: &[],
            credit_notes: &[],
            credit_note_applications: &[],
            control_account: None,
        })
        .unwrap();
        assert!(rep.issue_date_collapsed);
        assert_eq!(rep.issue_date_top_share, 1.0);
        assert!(rep.warnings.iter().any(|w| w.contains("issue_date_collapsed")));

        // Two distinct dates (50% share each, max count = 1) must NOT flag collapsed.
        let two_distinct = vec![
            posted_inv(1, 100, "Alpha", 100_000, d(2026, 1, 10), d(2026, 2, 10)),
            posted_inv(2, 100, "Alpha", 100_000, d(2026, 1, 20), d(2026, 2, 20)),
        ];
        let rep2 = compute_ar_aging(ArAgingInput {
            as_of: d(2026, 3, 11),
            date_basis: AgingDateBasis::DueDate,
            invoices: &two_distinct,
            payment_applications: &[],
            payments: &[],
            credit_notes: &[],
            credit_note_applications: &[],
            control_account: None,
        })
        .unwrap();
        assert!(!rep2.issue_date_collapsed);
        assert_eq!(rep2.issue_date_top_share, 0.5);

        // Exactly half sharing one date (2 of 4) MUST flag collapsed.
        let half_shared = vec![
            posted_inv(1, 100, "Alpha", 100_000, d(2026, 1, 10), d(2026, 2, 10)),
            posted_inv(2, 100, "Alpha", 100_000, d(2026, 1, 10), d(2026, 2, 11)),
            posted_inv(3, 100, "Alpha", 100_000, d(2026, 1, 20), d(2026, 2, 20)),
            posted_inv(4, 100, "Alpha", 100_000, d(2026, 1, 25), d(2026, 2, 25)),
        ];
        let rep3 = compute_ar_aging(ArAgingInput {
            as_of: d(2026, 3, 11),
            date_basis: AgingDateBasis::DueDate,
            invoices: &half_shared,
            payment_applications: &[],
            payments: &[],
            credit_notes: &[],
            credit_note_applications: &[],
            control_account: None,
        })
        .unwrap();
        assert!(rep3.issue_date_collapsed);
        assert_eq!(rep3.issue_date_top_share, 0.5);
    }

    #[test]
    fn excludes_invoices_with_no_balance_left_as_of_date() {
        let invoices = vec![posted_inv(1, 100, "Alpha", 100_000, d(2026, 1, 15), d(2026, 2, 15))];
        let payments = vec![ArAgingPayment {
            id: uid(50),
            contact_id: uid(100),
            contact_name: "Alpha".into(),
            currency: "USD".into(),
            received_on: d(2026, 3, 1),
            amount_cents: Cents(100_000),
            status: PaymentStatus::Confirmed,
            payment_reference: Some("CHK-1".into()),
            journal_entry_id: None,
        }];
        let apps = vec![ArAgingPaymentApplication {
            id: uid(500),
            payment_id: uid(50),
            invoice_id: uid(1),
            amount_cents: Cents(100_000),
            applied_on: d(2026, 3, 1),
            status: ApplicationStatus::Active,
        }];

        // As of 2026-03-11: fully paid -> excluded.
        let report = compute_ar_aging(ArAgingInput {
            as_of: d(2026, 3, 11),
            date_basis: AgingDateBasis::DueDate,
            invoices: &invoices,
            payment_applications: &apps,
            payments: &payments,
            credit_notes: &[],
            credit_note_applications: &[],
            control_account: None,
        })
        .unwrap();
        assert_eq!(report.invoice_count, 0);
        assert!(report.currencies.is_empty());

        // As of 2026-02-28 (before applied_on = 2026-03-01): payment NOT yet applied -> still open!
        let earlier = compute_ar_aging(ArAgingInput {
            as_of: d(2026, 2, 28),
            date_basis: AgingDateBasis::DueDate,
            invoices: &invoices,
            payment_applications: &apps,
            payments: &payments,
            credit_notes: &[],
            credit_note_applications: &[],
            control_account: None,
        })
        .unwrap();
        assert_eq!(earlier.invoice_count, 1);
        assert_eq!(earlier.currencies[0].totals.gross_balance_due_cents, Cents(100_000));
        assert_eq!(earlier.currencies[0].totals.unapplied_payments_cents, Cents::ZERO);
        assert_eq!(earlier.currencies[0].totals.net_balance_cents, Cents(100_000));
    }

    // ── Ported from Rails spec/services/books/reports/contact_statement_spec.rb ──

    #[test]
    fn unapplied_credit_note_is_separate_line_never_netted_into_buckets() {
        let invoices = vec![posted_inv(1, 100, "Alpha", 100_000, d(2026, 2, 1), d(2026, 3, 1))];
        let credit_notes = vec![ArAgingCreditNote {
            id: uid(70),
            contact_id: uid(100),
            contact_name: "Alpha".into(),
            credit_note_number: Some("CN-00001".into()),
            issue_date: d(2026, 2, 10),
            currency: "USD".into(),
            total_cents: Cents(15_000),
            posted: true,
            journal_entry_id: Some(uid(10_070)),
        }];

        let report = compute_ar_aging(ArAgingInput {
            as_of: d(2026, 2, 28),
            date_basis: AgingDateBasis::DueDate,
            invoices: &invoices,
            payment_applications: &[],
            payments: &[],
            credit_notes: &credit_notes,
            credit_note_applications: &[],
            control_account: None,
        })
        .unwrap();

        let usd = &report.currencies[0];
        // Bucket stays at full gross open invoice amount (never netted into a bucket).
        assert_eq!(usd.totals.buckets.current, Cents(100_000));
        assert_eq!(usd.totals.gross_balance_due_cents, Cents(100_000));
        assert_eq!(usd.totals.unapplied_credit_notes_cents, Cents(15_000));
        assert_eq!(usd.totals.net_balance_cents, Cents(85_000));
        assert_eq!(usd.unapplied_credit_notes.len(), 1);
        assert_eq!(usd.unapplied_credit_notes[0].unapplied_cents, Cents(15_000));
    }

    #[test]
    fn applied_credit_note_is_not_double_counted() {
        let invoices = vec![posted_inv(1, 100, "Alpha", 100_000, d(2026, 2, 1), d(2026, 3, 1))];
        let credit_notes = vec![ArAgingCreditNote {
            id: uid(70),
            contact_id: uid(100),
            contact_name: "Alpha".into(),
            credit_note_number: Some("CN-00001".into()),
            issue_date: d(2026, 2, 10),
            currency: "USD".into(),
            total_cents: Cents(20_000),
            posted: true,
            journal_entry_id: Some(uid(10_070)),
        }];
        let credit_apps = vec![ArAgingCreditNoteApplication {
            id: uid(700),
            credit_note_id: uid(70),
            invoice_id: uid(1),
            amount_cents: Cents(15_000),
            applied_on: d(2026, 2, 10),
            active: true,
        }];

        let report = compute_ar_aging(ArAgingInput {
            as_of: d(2026, 2, 28),
            date_basis: AgingDateBasis::DueDate,
            invoices: &invoices,
            payment_applications: &[],
            payments: &[],
            credit_notes: &credit_notes,
            credit_note_applications: &credit_apps,
            control_account: None,
        })
        .unwrap();

        let usd = &report.currencies[0];
        assert_eq!(usd.totals.gross_balance_due_cents, Cents(85_000));
        assert_eq!(usd.totals.buckets.current, Cents(85_000));
        assert_eq!(usd.totals.unapplied_credit_notes_cents, Cents(5_000));
        assert_eq!(usd.totals.net_balance_cents, Cents(80_000));
        assert_eq!(usd.invoices[0].applied_credit_cents, Cents(15_000));
        assert_eq!(usd.invoices[0].balance_due_cents, Cents(85_000));
    }

    #[test]
    fn unapplied_payment_is_separate_line_and_supports_customer_with_no_open_invoices() {
        let invoices = vec![posted_inv(1, 100, "Alpha", 100_000, d(2026, 1, 1), d(2026, 1, 15))];
        let payments = vec![
            // Partially applied payment for Alpha ($60k total, $25k applied -> $35k unapplied)
            ArAgingPayment {
                id: uid(51),
                contact_id: uid(100),
                contact_name: "Alpha".into(),
                currency: "USD".into(),
                received_on: d(2026, 2, 1),
                amount_cents: Cents(60_000),
                status: PaymentStatus::Confirmed,
                payment_reference: Some("WIRE-1".into()),
                journal_entry_id: Some(uid(10_051)),
            },
            // Fully unapplied prepayment from Beta (no open invoices)
            ArAgingPayment {
                id: uid(52),
                contact_id: uid(200),
                contact_name: "Beta".into(),
                currency: "USD".into(),
                received_on: d(2026, 2, 10),
                amount_cents: Cents(20_000),
                status: PaymentStatus::Confirmed,
                payment_reference: Some("PREPAY-1".into()),
                journal_entry_id: None,
            },
            // Void and pending payments are ignored
            ArAgingPayment {
                id: uid(53),
                contact_id: uid(200),
                contact_name: "Beta".into(),
                currency: "USD".into(),
                received_on: d(2026, 2, 10),
                amount_cents: Cents(99_000),
                status: PaymentStatus::Void,
                payment_reference: None,
                journal_entry_id: None,
            },
            ArAgingPayment {
                id: uid(54),
                contact_id: uid(200),
                contact_name: "Beta".into(),
                currency: "USD".into(),
                received_on: d(2026, 2, 10),
                amount_cents: Cents(88_000),
                status: PaymentStatus::Pending,
                payment_reference: None,
                journal_entry_id: None,
            },
        ];
        let apps = vec![ArAgingPaymentApplication {
            id: uid(501),
            payment_id: uid(51),
            invoice_id: uid(1),
            amount_cents: Cents(25_000),
            applied_on: d(2026, 2, 1),
            status: ApplicationStatus::Active,
        }];

        let report = compute_ar_aging(ArAgingInput {
            as_of: d(2026, 3, 1),
            date_basis: AgingDateBasis::DueDate,
            invoices: &invoices,
            payment_applications: &apps,
            payments: &payments,
            credit_notes: &[],
            credit_note_applications: &[],
            control_account: None,
        })
        .unwrap();

        let usd = &report.currencies[0];
        // Invoice 1 due Jan 15 -> 45 days past due on Mar 1 -> 31-60 bucket = $75k
        assert_eq!(usd.totals.buckets.days_31_60, Cents(75_000));
        assert_eq!(usd.totals.gross_balance_due_cents, Cents(75_000));
        // Unapplied payments = $35k + $20k = $55k (separate line, never netted into 31-60)
        assert_eq!(usd.totals.unapplied_payments_cents, Cents(55_000));
        assert_eq!(usd.totals.unapplied_payment_count, 2);
        assert_eq!(usd.totals.net_balance_cents, Cents(20_000));
        assert_eq!(usd.customers.len(), 2);
        assert_eq!(usd.customers[0].contact_name, "Alpha");
        assert_eq!(usd.customers[0].gross_balance_due_cents, Cents(75_000));
        assert_eq!(usd.customers[0].unapplied_payments_cents, Cents(35_000));
        assert_eq!(usd.customers[0].net_balance_cents, Cents(40_000));
        assert_eq!(usd.customers[1].contact_name, "Beta");
        assert_eq!(usd.customers[1].gross_balance_due_cents, Cents::ZERO);
        assert_eq!(usd.customers[1].unapplied_payments_cents, Cents(20_000));
        assert_eq!(usd.customers[1].net_balance_cents, Cents(-20_000));
    }

    #[test]
    fn groups_all_currencies_and_supports_issue_date_basis() {
        let mut eur_inv = posted_inv(2, 200, "Euro Client", 80_000, d(2025, 11, 1), d(2026, 3, 15));
        eur_inv.currency = "eur".into();
        let usd_inv = posted_inv(1, 100, "US Client", 50_000, d(2026, 2, 1), d(2026, 4, 1));
        let invoices = vec![usd_inv, eur_inv];

        let report = compute_ar_aging(ArAgingInput {
            as_of: d(2026, 3, 1),
            date_basis: AgingDateBasis::IssueDate,
            invoices: &invoices,
            payment_applications: &[],
            payments: &[],
            credit_notes: &[],
            credit_note_applications: &[],
            control_account: None,
        })
        .unwrap();

        assert_eq!(report.date_basis, AgingDateBasis::IssueDate);
        assert_eq!(report.currencies.len(), 2);
        // Sorted alphabetically: EUR, then USD.
        assert_eq!(report.currencies[0].currency, "EUR");
        // Nov 1 -> Mar 1 = 120 days -> 91+
        assert_eq!(report.currencies[0].totals.buckets.days_91_plus, Cents(80_000));
        assert_eq!(report.currencies[1].currency, "USD");
        // Feb 1 -> Mar 1 = 28 days -> 1-30
        assert_eq!(report.currencies[1].totals.buckets.days_1_30, Cents(50_000));
    }

    #[test]
    fn control_account_tie_out_reports_match_and_difference() {
        let invoices = vec![posted_inv(1, 100, "Alpha", 100_000, d(2026, 1, 15), d(2026, 2, 15))];
        let ctrl_match = ArControlTieOutInput {
            currency: "USD".into(),
            accounts: vec![ArControlAccountRef {
                account_id: uid(1100),
                number: "1100".into(),
                name: "Accounts Receivable".into(),
                balance_cents: Cents(100_000),
            }],
            total_balance_cents: Cents(100_000),
        };
        let matched = compute_ar_aging(ArAgingInput {
            as_of: d(2026, 3, 1),
            date_basis: AgingDateBasis::DueDate,
            invoices: &invoices,
            payment_applications: &[],
            payments: &[],
            credit_notes: &[],
            credit_note_applications: &[],
            control_account: Some(&ctrl_match),
        })
        .unwrap();
        let tie = matched.control_tie_out.unwrap();
        assert!(tie.ties);
        assert_eq!(tie.difference_cents, Cents::ZERO);
        assert!(matched.warnings.is_empty());

        let ctrl_drift = ArControlTieOutInput {
            currency: "USD".into(),
            accounts: vec![ArControlAccountRef {
                account_id: uid(1100),
                number: "1100".into(),
                name: "Accounts Receivable".into(),
                balance_cents: Cents(125_000),
            }],
            total_balance_cents: Cents(125_000),
        };
        let drifted = compute_ar_aging(ArAgingInput {
            as_of: d(2026, 3, 1),
            date_basis: AgingDateBasis::DueDate,
            invoices: &invoices,
            payment_applications: &[],
            payments: &[],
            credit_notes: &[],
            credit_note_applications: &[],
            control_account: Some(&ctrl_drift),
        })
        .unwrap();
        let tie = drifted.control_tie_out.unwrap();
        assert!(!tie.ties);
        assert_eq!(tie.difference_cents, Cents(-25_000));
        assert!(drifted.warnings.iter().any(|w| w.contains("ar_control_mismatch")));
    }

    proptest! {
        #[test]
        fn aging_invariants_hold_for_random_invoices_and_payments(
            inv_specs in prop::collection::vec((1u8..=4, 1i64..=100_000, -120i64..=30, 0i64..=60), 0..20),
            pmt_specs in prop::collection::vec((1u8..=4, 1i64..=50_000, -120i64..=30), 0..10),
        ) {
            let as_of = d(2026, 6, 15);
            let mut invoices = Vec::new();
            for (idx, (cust, amt, issue_off, term)) in inv_specs.iter().enumerate() {
                let issue = as_of + chrono::Duration::days(*issue_off);
                let due = issue + chrono::Duration::days(*term);
                invoices.push(posted_inv(
                    (idx + 1) as u128,
                    *cust as u128,
                    &format!("Customer {cust}"),
                    *amt,
                    issue,
                    due,
                ));
            }
            let mut payments = Vec::new();
            for (idx, (cust, amt, recv_off)) in pmt_specs.iter().enumerate() {
                payments.push(ArAgingPayment {
                    id: uid(10_000 + idx as u128),
                    contact_id: uid(*cust as u128),
                    contact_name: format!("Customer {cust}"),
                    currency: "USD".into(),
                    received_on: as_of + chrono::Duration::days(*recv_off),
                    amount_cents: Cents(*amt),
                    status: PaymentStatus::Confirmed,
                    payment_reference: None,
                    journal_entry_id: None,
                });
            }

            let with_pmts = compute_ar_aging(ArAgingInput {
                as_of,
                date_basis: AgingDateBasis::DueDate,
                invoices: &invoices,
                payment_applications: &[],
                payments: &payments,
                credit_notes: &[],
                credit_note_applications: &[],
                control_account: None,
            }).unwrap();

            let without_pmts = compute_ar_aging(ArAgingInput {
                as_of,
                date_basis: AgingDateBasis::DueDate,
                invoices: &invoices,
                payment_applications: &[],
                payments: &[],
                credit_notes: &[],
                credit_note_applications: &[],
                control_account: None,
            }).unwrap();

            // Unapplied payments NEVER alter aging buckets.
            let b_with = with_pmts.currencies.first().map(|g| g.totals.buckets).unwrap_or_default();
            let b_without = without_pmts.currencies.first().map(|g| g.totals.buckets).unwrap_or_default();
            prop_assert_eq!(b_with, b_without);

            for group in &with_pmts.currencies {
                prop_assert_eq!(group.totals.buckets.total().unwrap(), group.totals.gross_balance_due_cents);

                let inv_sum: i64 = group.invoices.iter().map(|i| i.balance_due_cents.0).sum();
                prop_assert_eq!(Cents(inv_sum), group.totals.gross_balance_due_cents);

                let pmt_sum: i64 = group.unapplied_payments.iter().map(|p| p.unapplied_cents.0).sum();
                prop_assert_eq!(Cents(pmt_sum), group.totals.unapplied_payments_cents);

                let cust_gross: i64 = group.customers.iter().map(|c| c.gross_balance_due_cents.0).sum();
                let cust_unapp: i64 = group.customers.iter().map(|c| c.unapplied_payments_cents.0).sum();
                let cust_net: i64 = group.customers.iter().map(|c| c.net_balance_cents.0).sum();
                prop_assert_eq!(Cents(cust_gross), group.totals.gross_balance_due_cents);
                prop_assert_eq!(Cents(cust_unapp), group.totals.unapplied_payments_cents);
                prop_assert_eq!(Cents(cust_net), group.totals.net_balance_cents);
                prop_assert_eq!(
                    group.totals.gross_balance_due_cents.0 - group.totals.unapplied_payments_cents.0,
                    group.totals.net_balance_cents.0
                );
            }
        }
    }
}

//! Accounts receivable (A/R) aging storage loader (issue #83).
//!
//! Every query runs inside a company-scoped [`Tx`] protected by forced
//! row-level security. Loads raw subledger rows and the A/R control account
//! balance (via VisiBooks' single [`crate::reports::posted_lines_as_of`]
//! inclusion rule and [`visibooks_domain::ledger::trial_balance`]) for the
//! single pure domain function [`visibooks_domain::ar_aging::compute_ar_aging`].
//!
//! SEAM(#80): Customer statements will reuse [`load_ar_aging_inputs`] with
//! `contact_id` (and `currency`) set so statement aging and `report.ar_aging`
//! always read the exact same inputs and run the exact same calculation.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::account::{AccountSubType, AccountType};
use visibooks_domain::ar_aging::{
    ArAgingCreditNote, ArAgingCreditNoteApplication, ArAgingInput, ArAgingInvoice, ArAgingPayment,
    ArAgingPaymentApplication, ArControlAccountRef, ArControlTieOutInput,
};
use visibooks_domain::invoice::InvoiceStatus;
use visibooks_domain::ledger::{self, TrialBalanceAccount};
use visibooks_domain::payment::{ApplicationStatus, PaymentStatus};

use crate::{Tx, access, accounts, payments, reports, settings};

/// Optional contact and currency filters for [`load_ar_aging_inputs`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ArAgingQueryFilter {
    pub contact_id: Option<Uuid>,
    pub currency: Option<String>,
}

/// Owned inputs loaded from Postgres and ready to borrow as [`ArAgingInput`].
#[derive(Debug, Clone)]
pub struct LoadedArAgingInputs {
    pub invoices: Vec<ArAgingInvoice>,
    pub payment_applications: Vec<ArAgingPaymentApplication>,
    pub payments: Vec<ArAgingPayment>,
    /// SEAM(#73): populated once credit notes land in #73.
    pub credit_notes: Vec<ArAgingCreditNote>,
    /// SEAM(#73): populated once credit note applications land in #73.
    pub credit_note_applications: Vec<ArAgingCreditNoteApplication>,
    pub control_account: Option<ArControlTieOutInput>,
}

impl LoadedArAgingInputs {
    pub fn as_domain_input(
        &self,
        as_of: NaiveDate,
        date_basis: visibooks_domain::ar_aging::AgingDateBasis,
    ) -> ArAgingInput<'_> {
        ArAgingInput {
            as_of,
            date_basis,
            invoices: &self.invoices,
            payment_applications: &self.payment_applications,
            payments: &self.payments,
            credit_notes: &self.credit_notes,
            credit_note_applications: &self.credit_note_applications,
            control_account: self.control_account.as_ref(),
        }
    }
}

/// Loads all inputs required to compute A/R aging as of `as_of` for one
/// company inside `tx`.
///
/// Reuses [`payments::list_active_applications_through`] for active payment
/// applications dated `applied_on <= as_of`, and [`reports::posted_lines_as_of`]
/// + [`ledger::trial_balance`] for the A/R control account tie-out.
pub async fn load_ar_aging_inputs(
    tx: &mut Tx,
    company_id: Uuid,
    as_of: NaiveDate,
    filter: &ArAgingQueryFilter,
) -> anyhow::Result<LoadedArAgingInputs> {
    let currency_filter = filter.currency.as_deref();

    // 1. All posted invoices issued on or before `as_of` (no row limit).
    let inv_rows = sqlx::query(
        "SELECT
             i.id,
             i.contact_id,
             c.name AS contact_name,
             i.invoice_number,
             i.status,
             i.issue_date,
             i.due_date,
             i.currency,
             i.total_cents,
             i.journal_entry_id
         FROM invoices i
         JOIN contacts c ON c.id = i.contact_id
         WHERE i.status = 'posted'
           AND i.issue_date <= $1
           AND ($2::uuid IS NULL OR i.contact_id = $2)
           AND ($3::text IS NULL OR i.currency = $3)
         ORDER BY i.due_date ASC, i.issue_date ASC, i.id ASC",
    )
    .bind(as_of)
    .bind(filter.contact_id)
    .bind(currency_filter)
    .fetch_all(&mut **tx)
    .await?;

    let mut invoices = Vec::with_capacity(inv_rows.len());
    for r in &inv_rows {
        let raw_status: &str = r.get("status");
        let status = InvoiceStatus::parse(raw_status)
            .ok_or_else(|| anyhow::anyhow!("invalid invoice status in db: {raw_status}"))?;
        invoices.push(ArAgingInvoice {
            id: r.get("id"),
            contact_id: r.get("contact_id"),
            contact_name: r.get("contact_name"),
            invoice_number: r.get("invoice_number"),
            status,
            issue_date: r.get("issue_date"),
            due_date: r.get("due_date"),
            currency: r.get("currency"),
            total_cents: Cents(r.get("total_cents")),
            journal_entry_id: r.get("journal_entry_id"),
        });
    }

    // 2. All active payment applications dated `applied_on <= as_of`, reusing
    //    the shared store query on main.
    let raw_apps = payments::list_active_applications_through(tx, as_of).await?;
    let payment_applications: Vec<ArAgingPaymentApplication> = raw_apps
        .into_iter()
        .map(|a| ArAgingPaymentApplication {
            id: a.application_id,
            payment_id: a.payment_id,
            invoice_id: a.invoice_id,
            amount_cents: a.amount_cents,
            applied_on: a.applied_on,
            status: ApplicationStatus::Active,
        })
        .collect();

    // 3. All confirmed customer payments received on or before `as_of`
    //    (received_at < (as_of + 1 day) 00:00:00Z) for separate unapplied lines.
    let to_exclusive_ts: Option<DateTime<Utc>> = as_of
        .succ_opt()
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|ndt| Utc.from_utc_datetime(&ndt));

    let pmt_rows = sqlx::query(
        "SELECT
             p.id,
             p.contact_id,
             c.name AS contact_name,
             p.currency,
             p.received_at,
             -- Net of refunds dated on or before as_of (#75), so a partly
             -- refunded payment's unapplied remainder still shows.
             (p.amount_cents - COALESCE((
                 SELECT SUM(r.amount_cents)
                 FROM payment_refunds r
                 WHERE r.payment_id = p.id
                   AND r.status = 'posted'
                   AND r.refund_date <= $4
             ), 0))::bigint AS amount_cents,
             p.status,
             p.payment_reference,
             p.journal_entry_id
         FROM payments p
         JOIN contacts c ON c.id = p.contact_id
         WHERE p.status IN ('confirmed', 'partially_refunded', 'refunded')
           AND ($1::timestamptz IS NULL OR p.received_at < $1)
           AND ($2::uuid IS NULL OR p.contact_id = $2)
           AND ($3::text IS NULL OR p.currency = $3)
         ORDER BY p.received_at ASC, p.id ASC",
    )
    .bind(to_exclusive_ts)
    .bind(filter.contact_id)
    .bind(currency_filter)
    .bind(as_of)
    .fetch_all(&mut **tx)
    .await?;

    let mut confirmed_payments = Vec::with_capacity(pmt_rows.len());
    for r in &pmt_rows {
        let raw_status: &str = r.get("status");
        let status = PaymentStatus::parse(raw_status)
            .ok_or_else(|| anyhow::anyhow!("invalid payment status in db: {raw_status}"))?;
        let received_at: DateTime<Utc> = r.get("received_at");
        confirmed_payments.push(ArAgingPayment {
            id: r.get("id"),
            contact_id: r.get("contact_id"),
            contact_name: r.get("contact_name"),
            currency: r.get("currency"),
            received_on: received_at.date_naive(),
            amount_cents: Cents(r.get("amount_cents")),
            status,
            payment_reference: r.get("payment_reference"),
            journal_entry_id: r.get("journal_entry_id"),
        });
    }

    // 4. Posted credit notes (issue_date <= as_of) and active credit note
    //    applications (applied_on <= as_of).
    //
    //    SEAM(#75): Once customer payment refunds (#75) land, coordinate
    //    refund-linked credit notes (`refunded_payment_id IS NOT NULL`) with
    //    refunded payments so neither AR aging nor statements double-decrease.
    let cn_rows = sqlx::query(
        "SELECT
             cn.id,
             cn.contact_id,
             c.name AS contact_name,
             cn.credit_note_number,
             cn.issue_date,
             cn.currency,
             cn.total_cents,
             cn.journal_entry_id
         FROM credit_notes cn
         JOIN contacts c ON c.id = cn.contact_id
         WHERE cn.status = 'posted'
           AND cn.issue_date <= $1
           AND ($2::uuid IS NULL OR cn.contact_id = $2)
           AND ($3::text IS NULL OR cn.currency = $3)
         ORDER BY cn.issue_date ASC, cn.id ASC",
    )
    .bind(as_of)
    .bind(filter.contact_id)
    .bind(currency_filter)
    .fetch_all(&mut **tx)
    .await?;

    let mut credit_notes = Vec::with_capacity(cn_rows.len());
    for r in &cn_rows {
        credit_notes.push(ArAgingCreditNote {
            id: r.get("id"),
            contact_id: r.get("contact_id"),
            contact_name: r.get("contact_name"),
            credit_note_number: r.get("credit_note_number"),
            issue_date: r.get("issue_date"),
            currency: r.get("currency"),
            total_cents: Cents(r.get("total_cents")),
            posted: true,
            journal_entry_id: r.get("journal_entry_id"),
        });
    }

    let cna_rows = sqlx::query(
        "SELECT
             cna.id,
             cna.credit_note_id,
             cna.invoice_id,
             cna.amount_cents,
             cna.applied_on
         FROM credit_note_applications cna
         JOIN credit_notes cn ON cn.id = cna.credit_note_id
         WHERE cna.status = 'active'
           AND cna.applied_on <= $1
           AND cn.status = 'posted'
           AND ($2::uuid IS NULL OR cn.contact_id = $2)
           AND ($3::text IS NULL OR cn.currency = $3)
         ORDER BY cna.applied_on ASC, cna.id ASC",
    )
    .bind(as_of)
    .bind(filter.contact_id)
    .bind(currency_filter)
    .fetch_all(&mut **tx)
    .await?;

    let mut credit_note_applications = Vec::with_capacity(cna_rows.len());
    for r in &cna_rows {
        credit_note_applications.push(ArAgingCreditNoteApplication {
            id: r.get("id"),
            credit_note_id: r.get("credit_note_id"),
            invoice_id: r.get("invoice_id"),
            amount_cents: Cents(r.get("amount_cents")),
            applied_on: r.get("applied_on"),
            active: true,
        });
    }

    // 5. A/R GL control account tie-out (company-wide reports covering the
    //    company's functional currency). Uses VisiBooks' single report
    //    inclusion rule (`reports::posted_lines_as_of` + `ledger::trial_balance`).
    let control_account = if filter.contact_id.is_none() {
        load_ar_control_account(tx, company_id, as_of, currency_filter).await?
    } else {
        None
    };

    Ok(LoadedArAgingInputs {
        invoices,
        payment_applications,
        payments: confirmed_payments,
        credit_notes,
        credit_note_applications,
        control_account,
    })
}

async fn load_ar_control_account(
    tx: &mut Tx,
    company_id: Uuid,
    as_of: NaiveDate,
    currency_filter: Option<&str>,
) -> anyhow::Result<Option<ArControlTieOutInput>> {
    let Some(company) = access::get_company(tx, company_id).await? else {
        return Ok(None);
    };
    if let Some(cur) = currency_filter
        && !cur.eq_ignore_ascii_case(&company.base_currency)
    {
        return Ok(None);
    }

    let company_settings = settings::get_or_default(tx, company_id).await?;
    let all_accounts = accounts::list(tx, None, None).await?;

    let mut ar_accounts: Vec<&accounts::Account> = all_accounts
        .iter()
        .filter(|a| {
            Some(a.id) == company_settings.ar_account_id
                || (a.account_type == AccountType::Asset && a.sub_type == Some(AccountSubType::AccountsReceivable))
        })
        .collect();
    ar_accounts.sort_by(|a, b| a.number.cmp(&b.number).then_with(|| a.id.cmp(&b.id)));

    let ar_ids: HashSet<Uuid> = ar_accounts.iter().map(|a| a.id).collect();
    let tb_accounts: Vec<TrialBalanceAccount> = all_accounts
        .iter()
        .filter(|a| ar_ids.contains(&a.id))
        .map(|a| TrialBalanceAccount {
            id: a.id,
            number: a.number.clone(),
            name: a.name.clone(),
            account_type: a.account_type,
            normal_balance: a.normal_balance,
            active: a.active,
        })
        .collect();

    let mut balances_by_id: HashMap<Uuid, Cents> = HashMap::new();
    if !tb_accounts.is_empty() {
        let posted_lines = reports::posted_lines_as_of(tx, as_of, None).await?;
        let ar_lines: Vec<_> = posted_lines
            .into_iter()
            .filter(|l| ar_ids.contains(&l.account_id))
            .collect();
        let tb = ledger::trial_balance(&ar_lines, &tb_accounts, as_of)?;
        for row in tb.accounts {
            balances_by_id.insert(row.account_id, row.balance);
        }
    }

    let mut total_balance_cents = Cents::ZERO;
    let mut refs = Vec::with_capacity(ar_accounts.len());
    for acct in ar_accounts {
        let balance_cents = balances_by_id.get(&acct.id).copied().unwrap_or(Cents::ZERO);
        total_balance_cents = total_balance_cents
            .checked_add(balance_cents)
            .ok_or_else(|| anyhow::anyhow!("A/R control account balance overflow"))?;
        refs.push(ArControlAccountRef {
            account_id: acct.id,
            number: acct.number.clone(),
            name: acct.name.clone(),
            balance_cents,
        });
    }

    Ok(Some(ArControlTieOutInput {
        currency: company.base_currency,
        accounts: refs,
        total_balance_cents,
    }))
}

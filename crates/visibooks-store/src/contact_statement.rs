//! Contact statement storage loader (issue #80).
//!
//! Every query runs inside a company-scoped [`Tx`] protected by forced
//! row-level security. Reuses [`crate::ar_aging::load_ar_aging_inputs`] for
//! AR rows so statements and A/R aging always share the exact same query and
//! calculation, and loads AP bills / vendor payments / bill applications only
//! when `include_ap` is explicitly requested.

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::bill::BillStatus;
use visibooks_domain::contact::ContactType;
use visibooks_domain::contact_statement::{
    ContactStatementInput, StatementBill, StatementBillApplication, StatementContact, StatementDebitNote,
    StatementDebitNoteApplication, StatementVendorPayment,
};
use visibooks_domain::payment::ApplicationStatus;
use visibooks_domain::vendor_payment::VendorPaymentStatus;

use crate::Tx;
use crate::ar_aging::{self, ArAgingQueryFilter, LoadedArAgingInputs};
use crate::contacts::Contact;

/// Owned inputs loaded from Postgres for [`visibooks_domain::contact_statement::compute_contact_statement`].
#[derive(Debug, Clone)]
pub struct LoadedContactStatementInputs {
    pub contact: StatementContact,
    pub ar: Option<LoadedArAgingInputs>,
    pub bills: Vec<StatementBill>,
    pub vendor_payments: Vec<StatementVendorPayment>,
    pub bill_applications: Vec<StatementBillApplication>,
    pub debit_notes: Vec<StatementDebitNote>,
    pub debit_note_applications: Vec<StatementDebitNoteApplication>,
}

impl LoadedContactStatementInputs {
    pub fn as_domain_input<'a>(
        &'a self,
        from: Option<NaiveDate>,
        to: NaiveDate,
        currency: &'a str,
        include_ap: bool,
    ) -> ContactStatementInput<'a> {
        let (invoices, payment_applications, payments, credit_notes, credit_note_applications) = match &self.ar {
            Some(ar) => (
                ar.invoices.as_slice(),
                ar.payment_applications.as_slice(),
                ar.payments.as_slice(),
                ar.credit_notes.as_slice(),
                ar.credit_note_applications.as_slice(),
            ),
            None => (&[][..], &[][..], &[][..], &[][..], &[][..]),
        };

        ContactStatementInput {
            contact: self.contact.clone(),
            from,
            to,
            currency,
            include_ap,
            invoices,
            payment_applications,
            payments,
            credit_notes,
            credit_note_applications,
            bills: &self.bills,
            vendor_payments: &self.vendor_payments,
            bill_applications: &self.bill_applications,
            debit_notes: &self.debit_notes,
            debit_note_applications: &self.debit_note_applications,
        }
    }
}

/// Loads all AR (and optionally AP) rows as of `to` for one contact and currency.
pub async fn load_contact_statement_inputs(
    tx: &mut Tx,
    company_id: Uuid,
    contact: &Contact,
    to: NaiveDate,
    currency: &str,
    include_ap: bool,
) -> anyhow::Result<LoadedContactStatementInputs> {
    let want_ar = matches!(contact.contact_type, ContactType::Customer | ContactType::Both);
    let want_ap = include_ap && matches!(contact.contact_type, ContactType::Vendor | ContactType::Both);

    let ar = if want_ar {
        Some(
            ar_aging::load_ar_aging_inputs(
                tx,
                company_id,
                to,
                &ArAgingQueryFilter {
                    contact_id: Some(contact.id),
                    currency: Some(currency.to_owned()),
                },
            )
            .await?,
        )
    } else {
        None
    };

    let ap_inputs = if want_ap {
        load_ap_statement_inputs(tx, contact.id, to, currency).await?
    } else {
        LoadedApStatementInputs::default()
    };

    Ok(LoadedContactStatementInputs {
        contact: StatementContact {
            id: contact.id,
            name: contact.name.clone(),
            email: contact.email.clone(),
            contact_type: contact.contact_type,
        },
        ar,
        bills: ap_inputs.bills,
        vendor_payments: ap_inputs.vendor_payments,
        bill_applications: ap_inputs.bill_applications,
        debit_notes: ap_inputs.debit_notes,
        debit_note_applications: ap_inputs.debit_note_applications,
    })
}

#[derive(Default)]
struct LoadedApStatementInputs {
    bills: Vec<StatementBill>,
    vendor_payments: Vec<StatementVendorPayment>,
    bill_applications: Vec<StatementBillApplication>,
    debit_notes: Vec<StatementDebitNote>,
    debit_note_applications: Vec<StatementDebitNoteApplication>,
}

async fn load_ap_statement_inputs(
    tx: &mut Tx,
    contact_id: Uuid,
    as_of: NaiveDate,
    currency: &str,
) -> anyhow::Result<LoadedApStatementInputs> {
    let bill_rows = sqlx::query(
        "SELECT
             b.id,
             b.contact_id,
             c.name AS contact_name,
             b.bill_number,
             b.status,
             b.issue_date,
             b.due_date,
             b.currency,
             b.total_cents
         FROM bills b
         JOIN contacts c ON c.id = b.contact_id
         WHERE b.contact_id = $1
           AND b.currency = $2
           AND b.status = 'posted'
           AND b.issue_date <= $3
         ORDER BY b.due_date ASC, b.issue_date ASC, b.id ASC",
    )
    .bind(contact_id)
    .bind(currency)
    .bind(as_of)
    .fetch_all(&mut **tx)
    .await?;

    let mut bills = Vec::with_capacity(bill_rows.len());
    for r in &bill_rows {
        let raw_status: &str = r.get("status");
        let status =
            BillStatus::parse(raw_status).ok_or_else(|| anyhow::anyhow!("invalid bill status in db: {raw_status}"))?;
        bills.push(StatementBill {
            id: r.get("id"),
            contact_id: r.get("contact_id"),
            contact_name: r.get("contact_name"),
            bill_number: r.get("bill_number"),
            status,
            issue_date: r.get("issue_date"),
            due_date: r.get("due_date"),
            currency: r.get("currency"),
            total_cents: Cents(r.get("total_cents")),
        });
    }

    let to_exclusive_ts: Option<DateTime<Utc>> = as_of
        .succ_opt()
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|ndt| Utc.from_utc_datetime(&ndt));

    let vp_rows = sqlx::query(
        "SELECT
             vp.id,
             vp.contact_id,
             c.name AS contact_name,
             vp.currency,
             vp.paid_at,
             vp.amount_cents,
             vp.status,
             vp.payment_reference
         FROM vendor_payments vp
         JOIN contacts c ON c.id = vp.contact_id
         WHERE vp.contact_id = $1
           AND vp.currency = $2
           AND vp.status = 'confirmed'
           AND ($3::timestamptz IS NULL OR vp.paid_at < $3)
         ORDER BY vp.paid_at ASC, vp.id ASC",
    )
    .bind(contact_id)
    .bind(currency)
    .bind(to_exclusive_ts)
    .fetch_all(&mut **tx)
    .await?;

    let mut vendor_payments = Vec::with_capacity(vp_rows.len());
    for r in &vp_rows {
        let raw_status: &str = r.get("status");
        let status = VendorPaymentStatus::parse(raw_status)
            .ok_or_else(|| anyhow::anyhow!("invalid vendor_payment status in db: {raw_status}"))?;
        let paid_at: DateTime<Utc> = r.get("paid_at");
        vendor_payments.push(StatementVendorPayment {
            id: r.get("id"),
            contact_id: r.get("contact_id"),
            contact_name: r.get("contact_name"),
            currency: r.get("currency"),
            paid_on: paid_at.date_naive(),
            amount_cents: Cents(r.get("amount_cents")),
            status,
            payment_reference: r.get("payment_reference"),
        });
    }

    let app_rows = sqlx::query(
        "SELECT
             ba.id,
             ba.vendor_payment_id,
             ba.bill_id,
             ba.amount_cents,
             ba.applied_on,
             ba.status
         FROM bill_applications ba
         JOIN bills b ON b.id = ba.bill_id
         WHERE ba.status = 'active'
           AND ba.applied_on <= $1
           AND b.contact_id = $2
           AND b.currency = $3
           AND b.status = 'posted'
         ORDER BY ba.applied_on ASC, ba.id ASC",
    )
    .bind(as_of)
    .bind(contact_id)
    .bind(currency)
    .fetch_all(&mut **tx)
    .await?;

    let mut bill_applications = Vec::with_capacity(app_rows.len());
    for r in &app_rows {
        let raw_status: &str = r.get("status");
        let status = ApplicationStatus::parse(raw_status)
            .ok_or_else(|| anyhow::anyhow!("invalid bill_application status in db: {raw_status}"))?;
        bill_applications.push(StatementBillApplication {
            id: r.get("id"),
            vendor_payment_id: r.get("vendor_payment_id"),
            bill_id: r.get("bill_id"),
            amount_cents: Cents(r.get("amount_cents")),
            applied_on: r.get("applied_on"),
            status,
        });
    }

    let dn_rows = sqlx::query(
        "SELECT
             dn.id,
             dn.debit_note_number,
             dn.contact_id,
             c.name AS contact_name,
             dn.currency,
             dn.issue_date,
             dn.total_cents,
             dn.journal_entry_id
         FROM debit_notes dn
         JOIN contacts c ON c.id = dn.contact_id
         WHERE dn.contact_id = $1
           AND dn.currency = $2
           AND dn.status = 'posted'
           AND dn.issue_date <= $3
         ORDER BY dn.issue_date ASC, dn.id ASC",
    )
    .bind(contact_id)
    .bind(currency)
    .bind(as_of)
    .fetch_all(&mut **tx)
    .await?;

    let mut debit_notes = Vec::with_capacity(dn_rows.len());
    for r in &dn_rows {
        debit_notes.push(StatementDebitNote {
            id: r.get("id"),
            debit_note_number: r.get("debit_note_number"),
            contact_id: r.get("contact_id"),
            contact_name: r.get("contact_name"),
            currency: r.get("currency"),
            issue_date: r.get("issue_date"),
            total_cents: Cents(r.get("total_cents")),
            posted: true,
            journal_entry_id: r.get("journal_entry_id"),
        });
    }

    let dna_rows = sqlx::query(
        "SELECT
             dna.id,
             dna.debit_note_id,
             dna.bill_id,
             dna.amount_cents,
             dna.applied_on,
             dna.status
         FROM debit_note_applications dna
         JOIN bills b ON b.id = dna.bill_id
         WHERE dna.status = 'active'
           AND dna.applied_on <= $1
           AND b.contact_id = $2
           AND b.currency = $3
           AND b.status = 'posted'
         ORDER BY dna.applied_on ASC, dna.id ASC",
    )
    .bind(as_of)
    .bind(contact_id)
    .bind(currency)
    .fetch_all(&mut **tx)
    .await?;

    let mut debit_note_applications = Vec::with_capacity(dna_rows.len());
    for r in &dna_rows {
        let raw_status: &str = r.get("status");
        let status = ApplicationStatus::parse(raw_status)
            .ok_or_else(|| anyhow::anyhow!("invalid debit_note_application status in db: {raw_status}"))?;
        debit_note_applications.push(StatementDebitNoteApplication {
            id: r.get("id"),
            debit_note_id: r.get("debit_note_id"),
            bill_id: r.get("bill_id"),
            amount_cents: Cents(r.get("amount_cents")),
            applied_on: r.get("applied_on"),
            status,
        });
    }

    Ok(LoadedApStatementInputs {
        bills,
        vendor_payments,
        bill_applications,
        debit_notes,
        debit_note_applications,
    })
}

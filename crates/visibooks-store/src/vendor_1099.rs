//! Storage queries for the 1099-NEC vendor payment report (issue #94).
//!
//! Every query runs inside a company-scoped [`Tx`] protected by forced
//! row-level security. Loads 1099-eligible contacts, their active bill
//! applications from confirmed, non-card vendor payments paid in the target
//! calendar year (pending and void payments are excluded), and the bill lines
//! (with account 1099-reportability) for those bills in one batch without N+1
//! queries.

use std::collections::{BTreeSet, HashMap};

use chrono::{DateTime, Utc};
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::payment::ApplicationStatus;
use visibooks_domain::vendor_1099::{
    BillLine1099Input, Vendor1099ApplicationInput, Vendor1099ContactInput, year_utc_bounds,
};
use visibooks_domain::vendor_payment::{VendorPaymentMethod, VendorPaymentStatus};

use crate::Tx;

/// Company-scoped inputs loaded for [`visibooks_domain::vendor_1099::vendor_1099_report`].
#[derive(Debug, Default)]
pub struct LoadedVendor1099Inputs {
    pub contacts: Vec<Vendor1099ContactInput>,
    pub applications: Vec<Vendor1099ApplicationInput>,
}

/// Loads all 1099-eligible contacts and their qualifying active bill
/// applications for calendar `year` (UTC) inside the current company's RLS
/// transaction.
pub async fn load_vendor_1099_inputs(tx: &mut Tx, year: i32) -> anyhow::Result<LoadedVendor1099Inputs> {
    let (start_utc, end_exclusive_utc) = year_utc_bounds(year)?;

    let contact_rows = sqlx::query(
        "SELECT id, name, tax_id, is_1099_eligible
         FROM contacts
         WHERE is_1099_eligible = true
         ORDER BY lower(name) ASC, name ASC, id ASC",
    )
    .fetch_all(&mut **tx)
    .await?;

    if contact_rows.is_empty() {
        return Ok(LoadedVendor1099Inputs::default());
    }

    let contacts: Vec<Vendor1099ContactInput> = contact_rows
        .into_iter()
        .map(|r| Vendor1099ContactInput {
            contact_id: r.get("id"),
            contact_name: r.get("name"),
            raw_tax_id: r.get("tax_id"),
            is_1099_eligible: r.get("is_1099_eligible"),
        })
        .collect();

    let app_rows = sqlx::query(
        "SELECT
             ba.id AS application_id,
             ba.vendor_payment_id,
             vp.contact_id AS payment_contact_id,
             vp.paid_at AS payment_paid_at,
             vp.method AS payment_method,
             vp.status AS payment_status,
             ba.status AS application_status,
             ba.amount_cents,
             b.id AS bill_id,
             b.bill_number
         FROM bill_applications ba
         JOIN vendor_payments vp ON vp.id = ba.vendor_payment_id
         JOIN contacts c ON c.id = vp.contact_id
         JOIN bills b ON b.id = ba.bill_id
         WHERE c.is_1099_eligible = true
           AND ba.status = 'active'
           AND vp.status = 'confirmed'
           AND vp.method <> 'card'
           AND vp.paid_at >= $1
           AND vp.paid_at < $2
         ORDER BY vp.contact_id ASC, b.id ASC, ba.id ASC",
    )
    .bind(start_utc)
    .bind(end_exclusive_utc)
    .fetch_all(&mut **tx)
    .await?;

    if app_rows.is_empty() {
        return Ok(LoadedVendor1099Inputs {
            contacts,
            applications: Vec::new(),
        });
    }

    let bill_ids: Vec<Uuid> = app_rows
        .iter()
        .map(|r| r.get::<Uuid, _>("bill_id"))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    let line_rows = sqlx::query(
        "SELECT
             bl.bill_id,
             bl.account_id,
             a.number AS account_number,
             a.name AS account_name,
             COALESCE(a.is_1099_reportable, false) AS is_1099_reportable
         FROM bill_lines bl
         LEFT JOIN accounts a ON a.id = bl.account_id
         WHERE bl.bill_id = ANY($1)
         ORDER BY bl.bill_id ASC, bl.position ASC, bl.id ASC",
    )
    .bind(&bill_ids)
    .fetch_all(&mut **tx)
    .await?;

    let mut lines_by_bill: HashMap<Uuid, Vec<BillLine1099Input>> = HashMap::with_capacity(bill_ids.len());
    for row in line_rows {
        let bill_id: Uuid = row.get("bill_id");
        lines_by_bill.entry(bill_id).or_default().push(BillLine1099Input {
            account_id: row.get("account_id"),
            account_number: row.get("account_number"),
            account_name: row.get("account_name"),
            is_1099_reportable: row.get("is_1099_reportable"),
        });
    }

    let mut applications = Vec::with_capacity(app_rows.len());
    for r in app_rows {
        let raw_method: &str = r.get("payment_method");
        let payment_method = VendorPaymentMethod::parse(raw_method)
            .ok_or_else(|| anyhow::anyhow!("invalid vendor_payment method in db: {raw_method}"))?;
        let raw_status: &str = r.get("payment_status");
        let payment_status = VendorPaymentStatus::parse(raw_status)
            .ok_or_else(|| anyhow::anyhow!("invalid vendor_payment status in db: {raw_status}"))?;
        let raw_app_status: &str = r.get("application_status");
        let application_status = ApplicationStatus::parse(raw_app_status)
            .ok_or_else(|| anyhow::anyhow!("invalid bill_application status in db: {raw_app_status}"))?;
        let bill_id: Uuid = r.get("bill_id");
        let bill_lines = lines_by_bill.get(&bill_id).cloned().unwrap_or_default();

        applications.push(Vendor1099ApplicationInput {
            application_id: r.get("application_id"),
            vendor_payment_id: r.get("vendor_payment_id"),
            payment_contact_id: r.get("payment_contact_id"),
            payment_paid_at: r.get::<DateTime<Utc>, _>("payment_paid_at"),
            payment_method,
            payment_status,
            application_status,
            amount_cents: Cents(r.get("amount_cents")),
            bill_id,
            bill_number: r.get("bill_number"),
            bill_lines,
        });
    }

    Ok(LoadedVendor1099Inputs { contacts, applications })
}

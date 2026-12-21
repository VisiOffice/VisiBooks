//! Storage queries for vendor credit on account (issue #91).
//!
//! Every query runs inside a company-scoped [`Tx`] protected by forced RLS.
//! Company-wide and per-vendor credit summaries run in at most two queries,
//! matching the Rails `Books::VendorCredits` pattern.

use std::collections::{HashMap, HashSet};

use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::vendor_credit::{self, VendorCreditPaymentInput};
use visibooks_domain::vendor_payment::{VendorPaymentMethod, VendorPaymentStatus};

use crate::Tx;

/// Loads all confirmed vendor payments (optionally filtered to one `contact_id`)
/// paired with their active applied totals in **two queries**:
/// 1. Active `bill_applications` summed per `vendor_payment_id`.
/// 2. Confirmed `vendor_payments` joined with `contacts`, ordered oldest first
///    (`paid_at ASC, id ASC`). Pending and void payments are excluded.
pub async fn load_credit_inputs(
    tx: &mut Tx,
    contact_id: Option<Uuid>,
) -> anyhow::Result<Vec<VendorCreditPaymentInput>> {
    // Query 1: active bill applications grouped by vendor_payment_id.
    let applied_rows = sqlx::query(
        "SELECT vendor_payment_id, COALESCE(SUM(amount_cents), 0)::bigint AS applied_cents \
         FROM bill_applications \
         WHERE status = 'active' \
         GROUP BY vendor_payment_id",
    )
    .fetch_all(&mut **tx)
    .await?;

    let mut applied_by_payment: HashMap<Uuid, Cents> = HashMap::with_capacity(applied_rows.len());
    for row in applied_rows {
        let vp_id: Uuid = row.get("vendor_payment_id");
        let applied: i64 = row.get("applied_cents");
        applied_by_payment.insert(vp_id, Cents(applied));
    }

    // Query 2: confirmed vendor payments with contact names, oldest first.
    let payment_rows = sqlx::query(
        "SELECT vp.id, vp.contact_id, c.name AS contact_name, vp.paid_at, vp.amount_cents, \
                vp.currency, vp.method, vp.status, vp.payment_reference, vp.notes, \
                vp.duplicate_of_vendor_payment_id \
         FROM vendor_payments vp \
         JOIN contacts c ON c.id = vp.contact_id \
         WHERE vp.status = 'confirmed' \
           AND ($1::uuid IS NULL OR vp.contact_id = $1) \
         ORDER BY vp.paid_at ASC, vp.id ASC",
    )
    .bind(contact_id)
    .fetch_all(&mut **tx)
    .await?;

    let mut out = Vec::with_capacity(payment_rows.len());
    for r in payment_rows {
        let vp_id: Uuid = r.get("id");
        let raw_method: &str = r.get("method");
        let method = VendorPaymentMethod::parse(raw_method)
            .ok_or_else(|| anyhow::anyhow!("invalid vendor_payment method in db: {raw_method}"))?;
        let raw_status: &str = r.get("status");
        let status = VendorPaymentStatus::parse(raw_status)
            .ok_or_else(|| anyhow::anyhow!("invalid vendor_payment status in db: {raw_status}"))?;
        let applied_cents = applied_by_payment.get(&vp_id).copied().unwrap_or(Cents::ZERO);

        out.push(VendorCreditPaymentInput {
            vendor_payment_id: vp_id,
            contact_id: r.get("contact_id"),
            contact_name: r.get("contact_name"),
            paid_at: r.get("paid_at"),
            amount_cents: Cents(r.get("amount_cents")),
            applied_cents,
            currency: r.get("currency"),
            method,
            status,
            payment_reference: r.get("payment_reference"),
            notes: r.get("notes"),
            duplicate_of_vendor_payment_id: r.get("duplicate_of_vendor_payment_id"),
        });
    }

    Ok(out)
}

/// Computes the company-wide total vendor credit held on account in two queries.
pub async fn total_held_cents(tx: &mut Tx) -> anyhow::Result<Cents> {
    let inputs = load_credit_inputs(tx, None).await?;
    Ok(vendor_credit::total_available(&inputs))
}

/// Locks a vendor's confirmed, unposted vendor payments in ascending `id` order
/// (respecting the canonical lock order `vendor_payments -> bills` before
/// `vendor_payment.apply` locks the bill) and returns those eligible to be
/// drawn down against `bill_id` (excluding payments that already have an active
/// application to `bill_id`, pending payments, and void payments). Only
/// payments in the bill's `currency` are eligible: credit held in one currency
/// never settles a bill in another.
pub async fn lock_drawable_credits_for_bill(
    tx: &mut Tx,
    contact_id: Uuid,
    contact_name: &str,
    bill_id: Uuid,
    currency: &str,
) -> anyhow::Result<Vec<VendorCreditPaymentInput>> {
    // Lock candidate vendor payments in ascending ID order first.
    let payment_rows = sqlx::query(
        "SELECT id, contact_id, paid_at, amount_cents, currency, method, status, \
                payment_reference, notes, duplicate_of_vendor_payment_id \
         FROM vendor_payments \
         WHERE contact_id = $1 \
           AND currency = $2 \
           AND status = 'confirmed' \
           AND journal_entry_id IS NULL \
         ORDER BY id ASC \
         FOR UPDATE",
    )
    .bind(contact_id)
    .bind(currency)
    .fetch_all(&mut **tx)
    .await?;

    if payment_rows.is_empty() {
        return Ok(Vec::new());
    }

    let vp_ids: Vec<Uuid> = payment_rows.iter().map(|r| r.get("id")).collect();

    // Load active applied sums and which payments already have an active
    // application to `bill_id` in one query.
    let app_rows = sqlx::query(
        "SELECT vendor_payment_id, \
                COALESCE(SUM(amount_cents), 0)::bigint AS applied_cents, \
                BOOL_OR(bill_id = $2) AS applied_to_bill \
         FROM bill_applications \
         WHERE status = 'active' \
           AND vendor_payment_id = ANY($1) \
         GROUP BY vendor_payment_id",
    )
    .bind(&vp_ids)
    .bind(bill_id)
    .fetch_all(&mut **tx)
    .await?;

    let mut applied_by_payment: HashMap<Uuid, Cents> = HashMap::with_capacity(app_rows.len());
    let mut already_on_bill: HashSet<Uuid> = HashSet::new();
    for r in app_rows {
        let vp_id: Uuid = r.get("vendor_payment_id");
        let applied: i64 = r.get("applied_cents");
        let on_bill: bool = r.get("applied_to_bill");
        applied_by_payment.insert(vp_id, Cents(applied));
        if on_bill {
            already_on_bill.insert(vp_id);
        }
    }

    let mut out = Vec::with_capacity(payment_rows.len());
    for r in payment_rows {
        let vp_id: Uuid = r.get("id");
        if already_on_bill.contains(&vp_id) {
            continue;
        }
        let raw_method: &str = r.get("method");
        let method = VendorPaymentMethod::parse(raw_method)
            .ok_or_else(|| anyhow::anyhow!("invalid vendor_payment method in db: {raw_method}"))?;
        let raw_status: &str = r.get("status");
        let status = VendorPaymentStatus::parse(raw_status)
            .ok_or_else(|| anyhow::anyhow!("invalid vendor_payment status in db: {raw_status}"))?;
        let applied_cents = applied_by_payment.get(&vp_id).copied().unwrap_or(Cents::ZERO);

        out.push(VendorCreditPaymentInput {
            vendor_payment_id: vp_id,
            contact_id: r.get("contact_id"),
            contact_name: contact_name.to_owned(),
            paid_at: r.get("paid_at"),
            amount_cents: Cents(r.get("amount_cents")),
            applied_cents,
            currency: r.get("currency"),
            method,
            status,
            payment_reference: r.get("payment_reference"),
            notes: r.get("notes"),
            duplicate_of_vendor_payment_id: r.get("duplicate_of_vendor_payment_id"),
        });
    }

    Ok(out)
}

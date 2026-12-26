use std::collections::{HashMap, HashSet};

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::ap_ownership::ApOwner;
use visibooks_domain::bill::BillStatus;
use visibooks_domain::contact::ContactType;
use visibooks_domain::merchant_mapping;
use visibooks_domain::vendor_credit;
use visibooks_domain::vendor_payment::{self, VendorPaymentMethod, VendorPaymentStatus};
use visibooks_domain::vendor_resolver::{self, ExplicitVendorMapping, MAX_NEAR_MISS_CANDIDATES, VendorCandidate};
use visibooks_store::accounts;
use visibooks_store::bills::{self, Bill};
use visibooks_store::contacts::{self, ContactFilter};
use visibooks_store::merchant_mappings;
use visibooks_store::vendor_credits;
use visibooks_store::vendor_payments::{self, BillApplicationWithBill, VendorPayment};

use super::{CommandError, Cx, parse};

pub const DEFAULT_PAYMENTS_LIMIT: i64 = 12;
pub const MAX_PAYMENTS_LIMIT: i64 = 50;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "vendor.get" => get(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetInput {
    contact_id: Option<Uuid>,
    name: Option<String>,
    email_from: Option<String>,
    payments_limit: Option<i64>,
}

#[derive(Serialize)]
struct DefaultExpenseAccountView {
    id: Uuid,
    number: String,
    name: String,
}

#[derive(Serialize)]
struct VendorView {
    id: Uuid,
    name: String,
    email: Option<String>,
    contact_type: ContactType,
    external_source: Option<String>,
    external_id: Option<String>,
    default_expense_account: Option<DefaultExpenseAccountView>,
    archived: bool,
    ap_owner: ApOwner,
}

#[derive(Serialize)]
struct VendorBillRow {
    id: Uuid,
    bill_number: Option<String>,
    vendor_invoice_number: Option<String>,
    issue_date: NaiveDate,
    due_date: NaiveDate,
    currency: String,
    status: BillStatus,
    total_cents: Cents,
    paid_cents: Cents,
    balance_due_cents: Cents,
    gl_recorded: bool,
}

#[derive(Serialize)]
struct VendorPaymentApplicationRow {
    bill_id: Uuid,
    bill_number: Option<String>,
    vendor_invoice_number: Option<String>,
    amount_cents: Cents,
}

#[derive(Serialize)]
struct VendorPaymentRow {
    id: Uuid,
    paid_at: DateTime<Utc>,
    paid_on: NaiveDate,
    currency: String,
    method: VendorPaymentMethod,
    reference: Option<String>,
    status: VendorPaymentStatus,
    amount_cents: Cents,
    applied_cents: Cents,
    unapplied_cents: Cents,
    duplicate_of_vendor_payment_id: Option<Uuid>,
    applied_to: Vec<VendorPaymentApplicationRow>,
}

fn serialize_bill_row(bill: Bill) -> VendorBillRow {
    VendorBillRow {
        id: bill.id,
        bill_number: bill.bill_number,
        vendor_invoice_number: bill.vendor_invoice_number,
        issue_date: bill.issue_date,
        due_date: bill.due_date,
        currency: bill.currency,
        status: bill.status,
        total_cents: bill.total_cents,
        paid_cents: bill.amount_paid_cents,
        balance_due_cents: bill.balance_due_cents,
        gl_recorded: bill.journal_entry_id.is_some(),
    }
}

fn serialize_applied_to(apps: &[BillApplicationWithBill]) -> Vec<VendorPaymentApplicationRow> {
    apps.iter()
        .map(|a| VendorPaymentApplicationRow {
            bill_id: a.application.bill_id,
            bill_number: a.bill_number.clone(),
            vendor_invoice_number: a.vendor_invoice_number.clone(),
            amount_cents: a.application.amount_cents,
        })
        .collect()
}

fn serialize_credit_row(item: &vendor_credit::VendorCreditItem, apps: &[BillApplicationWithBill]) -> VendorPaymentRow {
    VendorPaymentRow {
        id: item.vendor_payment_id,
        paid_at: item.paid_at,
        paid_on: item.paid_on,
        currency: item.currency.clone(),
        method: item.method,
        reference: item.payment_reference.clone(),
        status: item.status,
        amount_cents: item.amount_cents,
        applied_cents: item.applied_cents,
        unapplied_cents: item.unapplied_cents,
        duplicate_of_vendor_payment_id: item.duplicate_of_vendor_payment_id,
        applied_to: serialize_applied_to(apps),
    }
}

fn serialize_payment_row(p: VendorPayment, apps: &[BillApplicationWithBill]) -> VendorPaymentRow {
    let applied_cents = Cents(apps.iter().map(|a| a.application.amount_cents.0).sum());
    let unapplied_cents = vendor_payment::unapplied_cents(p.amount_cents, applied_cents);
    VendorPaymentRow {
        id: p.id,
        paid_at: p.paid_at,
        paid_on: p.paid_at.date_naive(),
        currency: p.currency,
        method: p.method,
        reference: p.payment_reference,
        status: p.status,
        amount_cents: p.amount_cents,
        applied_cents,
        unapplied_cents,
        duplicate_of_vendor_payment_id: p.duplicate_of_vendor_payment_id,
        applied_to: serialize_applied_to(apps),
    }
}

async fn get(cx: &mut Cx<'_>, input: GetInput) -> Result<Value, CommandError> {
    let payments_limit = match input.payments_limit {
        None => DEFAULT_PAYMENTS_LIMIT,
        Some(n) if (1..=MAX_PAYMENTS_LIMIT).contains(&n) => n,
        Some(_) => {
            return Err(CommandError::Invalid(format!(
                "payments_limit must be between 1 and {MAX_PAYMENTS_LIMIT}"
            )));
        }
    };

    let contact = if let Some(contact_id) = input.contact_id {
        contacts::get_by_id(&mut cx.tx, contact_id)
            .await?
            .ok_or(CommandError::NotFound("contact"))?
    } else {
        let raw_name = input.name.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let raw_email_from = input.email_from.as_deref().map(str::trim).filter(|s| !s.is_empty());
        if raw_name.is_none() && raw_email_from.is_none() {
            return Err(CommandError::refused("vendor_required", "pass contact_id or name"));
        }

        let all_contacts = contacts::list(
            &mut cx.tx,
            ContactFilter {
                contact_type: None,
                include_archived: true,
                query: None,
            },
        )
        .await?;

        let mut explicit_mappings = Vec::new();
        if let Some(name) = raw_name {
            let normalized = merchant_mapping::normalize(name);
            if !normalized.is_empty()
                && let Some(m) = merchant_mappings::get_by_normalized_name(&mut cx.tx, &normalized).await?
                && let Some(cid) = m.contact_id
            {
                explicit_mappings.push(ExplicitVendorMapping {
                    normalized_merchant_name: m.normalized_merchant_name,
                    contact_id: cid,
                });
            }
        }

        // SEAM(#101): learned `vendor_settings.sender_addresses` and invoice-inbox
        // forwarder detection belong to the Payvy / inbox boundary. Until those
        // sources exist, sender matching resolves against `contacts.email`.
        let candidates: Vec<VendorCandidate> = all_contacts
            .iter()
            .map(|c| VendorCandidate {
                id: c.id,
                name: c.name.clone(),
                contact_type: c.contact_type,
                email: c.email.clone(),
                sender_addresses: Vec::new(),
                archived: c.archived_at.is_some(),
            })
            .collect();
        let forwarder_addresses: Vec<String> = Vec::new();

        let Some(matched) = vendor_resolver::resolve_vendor(
            raw_name,
            raw_email_from,
            &explicit_mappings,
            &candidates,
            &forwarder_addresses,
        ) else {
            let detail = if let Some(name) = raw_name {
                let near = vendor_resolver::near_miss_candidates(name, &candidates, MAX_NEAR_MISS_CANDIDATES);
                if near.is_empty() {
                    format!("no vendor contact matches {name:?}")
                } else {
                    let list: Vec<String> = near.iter().map(|(id, n)| format!("{n} ({id})")).collect();
                    format!("no vendor contact matches {name:?}; candidates: {}", list.join(", "))
                }
            } else {
                format!(
                    "no vendor contact matches sender {:?}",
                    raw_email_from.unwrap_or_default()
                )
            };
            return Err(CommandError::refused("vendor_not_found", detail));
        };

        all_contacts
            .into_iter()
            .find(|c| c.id == matched.contact_id)
            .ok_or(CommandError::NotFound("contact"))?
    };

    let default_expense_account = match contact.default_expense_account_id {
        Some(acct_id) => accounts::get_by_id(&mut cx.tx, acct_id)
            .await?
            .map(|a| DefaultExpenseAccountView {
                id: a.id,
                number: a.number,
                name: a.name,
            }),
        None => None,
    };

    // Reuse the shared vendor credit helpers rather than filtering statuses
    // locally so status rules (e.g. confirmed-only credit from #99) apply in
    // one place.
    let credit_inputs = vendor_credits::load_credit_inputs(&mut cx.tx, Some(contact.id)).await?;
    let available_credits = vendor_credit::available_credits(&credit_inputs);
    let credit_on_account_cents: Cents = available_credits.iter().map(|c| c.unapplied_cents).sum();

    let open_bills = bills::list_open_for_contact(&mut cx.tx, contact.id).await?;
    let mut balance_due_cents = Cents::ZERO;
    for bill in &open_bills {
        balance_due_cents = balance_due_cents
            .checked_add(bill.balance_due_cents)
            .ok_or_else(|| CommandError::refused("amount_overflow", "open bills balance overflow"))?;
    }
    // Credit only offsets bills in its own currency: net due is floored per
    // currency, then summed, so a credit in one currency never hides a balance
    // owed in another. With a single currency this equals
    // `max(balance_due - credit, 0)`, as in Rails.
    let mut per_currency: std::collections::BTreeMap<String, (Cents, Cents)> = std::collections::BTreeMap::new();
    for bill in &open_bills {
        let e = per_currency
            .entry(bill.currency.to_ascii_uppercase())
            .or_insert((Cents::ZERO, Cents::ZERO));
        e.0 = Cents(e.0.0 + bill.balance_due_cents.0);
    }
    for c in &available_credits {
        let e = per_currency
            .entry(c.currency.to_ascii_uppercase())
            .or_insert((Cents::ZERO, Cents::ZERO));
        e.1 = Cents(e.1.0 + c.unapplied_cents.0);
    }
    let mut net_due_cents = Cents::ZERO;
    let mut by_currency = Vec::with_capacity(per_currency.len());
    for (currency, (balance, credit)) in &per_currency {
        let net = vendor_credit::net_due_cents(*balance, *credit);
        net_due_cents = Cents(net_due_cents.0 + net.0);
        by_currency.push(json!({
            "currency": currency,
            "balance_due_cents": balance,
            "credit_on_account_cents": credit,
            "net_due_cents": net,
        }));
    }

    let recent_payments =
        vendor_payments::list_recent_non_void_for_contact(&mut cx.tx, contact.id, payments_limit).await?;

    let mut payment_ids = Vec::new();
    let mut seen_ids = HashSet::new();
    for c in &available_credits {
        if seen_ids.insert(c.vendor_payment_id) {
            payment_ids.push(c.vendor_payment_id);
        }
    }
    for p in &recent_payments {
        if seen_ids.insert(p.id) {
            payment_ids.push(p.id);
        }
    }

    let active_apps = vendor_payments::list_active_applications_for_payments(&mut cx.tx, &payment_ids).await?;
    let mut apps_by_payment: HashMap<Uuid, Vec<BillApplicationWithBill>> = HashMap::new();
    for app in active_apps {
        apps_by_payment
            .entry(app.application.vendor_payment_id)
            .or_default()
            .push(app);
    }

    let credit_rows: Vec<VendorPaymentRow> = available_credits
        .iter()
        .map(|item| {
            let apps = apps_by_payment
                .get(&item.vendor_payment_id)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            serialize_credit_row(item, apps)
        })
        .collect();

    let bill_rows: Vec<VendorBillRow> = open_bills.into_iter().map(serialize_bill_row).collect();

    let payment_rows: Vec<VendorPaymentRow> = recent_payments
        .into_iter()
        .map(|p| {
            let apps = apps_by_payment.get(&p.id).map(Vec::as_slice).unwrap_or(&[]);
            serialize_payment_row(p, apps)
        })
        .collect();

    let vendor_view = VendorView {
        id: contact.id,
        name: contact.name,
        email: contact.email,
        contact_type: contact.contact_type,
        external_source: contact.source,
        external_id: contact.external_id,
        default_expense_account,
        archived: contact.archived_at.is_some(),
        ap_owner: contact.ap_owner,
    };

    Ok(json!({
        "vendor": vendor_view,
        "credit_on_account_cents": credit_on_account_cents,
        "credits": credit_rows,
        "open_bills": {
            "count": bill_rows.len(),
            "balance_due_cents": balance_due_cents,
            "net_due_cents": net_due_cents,
            "by_currency": by_currency,
            "bills": bill_rows,
        },
        "payments": payment_rows,
    }))
}

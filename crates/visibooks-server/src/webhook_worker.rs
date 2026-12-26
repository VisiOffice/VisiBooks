//! Event-log-driven outbound webhook dispatcher, crash-safe delivery executor,
//! and background worker (issue #85).
//!
//! Architecture:
//! 1. Outbound webhooks are NEVER fired inside a command's write transaction.
//!    Instead, [`enqueue_company_events_in_tx`] scans committed `events` rows
//!    past the company's `webhook_dispatch_cursors` watermark, maps each books
//!    event to the fixed catalogue, builds `{event, event_id, occurred_at, data}`
//!    once (`event_id` = the stable event-log id), filters endpoints by
//!    subscription, creation watermark, echo guard (`owner_source`), and AP
//!    ownership (`SEAM(#97)`), and inserts one `pending` delivery per endpoint.
//! 2. [`deliver_one_webhook`] claims a due `pending` delivery (`pending -> sending`,
//!    `attempt += 1`) and COMMITS that claim BEFORE performing the HTTP call so
//!    two concurrent workers can never send the same delivery twice.
//! 3. Outside any DB transaction, the secret is decrypted, the body + timestamp
//!    are signed (`X-VisiBooks-Signature: sha256=<hex>` over `"{timestamp}.{body}"`),
//!    send-time DNS SSRF protection runs, and the request is sent with a 10 s timeout.
//! 4. A short final transaction records the result:
//!    - 2xx with JSON `"duplicate": true` -> `deduplicated` (not `success`),
//!      resets `consecutive_failures = 0`.
//!    - Other 2xx -> `success`, resets `consecutive_failures = 0`.
//!    - Non-2xx or network/SSRF error -> increments `consecutive_failures`
//!      (auto-disables endpoint at 10); reschedules with growing backoff while
//!      attempts remain and endpoint is still active, otherwise marks `failed`.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{Map, Value, json};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::webhook::{
    HTTP_TIMEOUT_SECS, PaymentAppliedWebhookInput, PaymentAppliedWebhookItem, build_contact_created_data,
    build_invoice_created_data, build_invoice_lifecycle_data, build_payment_applied_data, build_payment_created_data,
    build_payment_refunded_data, build_payment_voided_data, build_webhook_envelope, is_receiver_deduplicated,
    retry_backoff_seconds, should_deliver_to_endpoint, sign_outbound_webhook, truncate_error_message,
    truncate_response_body,
};
use visibooks_store::events::Event;
use visibooks_store::webhooks::{self as store_wh, NewWebhookDelivery};
use visibooks_store::{Store, Tx, accounts, bills, contacts, invoices, payments, periods, vendor_payments};

use crate::AppState;
use crate::credentials::CredentialCipher;
use crate::webhook_client::{WebhookHttpClient, WebhookHttpRequest, WebhookSecretCipher};

/// Default polling interval for the background webhook worker (5 seconds).
pub const DEFAULT_WEBHOOK_POLL_INTERVAL: Duration = Duration::from_secs(5);

/// Default per-pass batch limit for event scanning and delivery execution.
pub const DEFAULT_DISPATCH_BATCH_LIMIT: i64 = 100;

/// Summary of scanning and delivering webhooks for one company.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct CompanyWebhookDispatchReport {
    pub events_scanned: usize,
    pub deliveries_enqueued: usize,
    pub deliveries_attempted: usize,
    pub succeeded: usize,
    pub deduplicated: usize,
    pub retried: usize,
    pub failed: usize,
    pub suppressed: usize,
    pub skipped: usize,
}

/// Summary of one [`process_all_companies`] pass across all companies.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WebhookWorkerPassReport {
    pub companies_examined: usize,
    pub companies_processed: usize,
    pub companies_failed: usize,
    pub total_enqueued: usize,
    pub total_succeeded: usize,
    pub total_deduplicated: usize,
    pub total_retried: usize,
    pub total_failed: usize,
}

/// Outcome of attempting to deliver one `webhook_deliveries` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryAttemptOutcome {
    Succeeded {
        delivery_id: Uuid,
        http_status: i32,
    },
    Deduplicated {
        delivery_id: Uuid,
        http_status: i32,
    },
    Retried {
        delivery_id: Uuid,
        attempt: i32,
        next_attempt_at: DateTime<Utc>,
        http_status: Option<i32>,
        error: String,
    },
    Failed {
        delivery_id: Uuid,
        http_status: Option<i32>,
        error: String,
        endpoint_disabled: bool,
    },
    Suppressed {
        delivery_id: Uuid,
        reason: String,
    },
    AlreadyHandled,
}

/// Mapped books webhook event derived from one committed event-log row.
#[derive(Debug, Clone)]
pub struct MappedWebhookEvent {
    pub event_type: &'static str,
    pub data: Value,
    pub originated_from: Option<String>,
    pub ap_contact_id: Option<Uuid>,
    pub ap_bill_id: Option<Uuid>,
}

/// AP ownership suppression hook for Payvy-owned vendors.
///
/// SEAM(#97): Once issue #97 adds `contacts.ap_owner` (`visibooks` | `payvy`)
/// and vendor AP ownership rules, check whether the event's vendor contact
/// (`ap_contact_id`) or bill (`ap_bill_id`) is Payvy-owned and return
/// `Ok(true)` to suppress outbound webhooks for Payvy-owned AP.
pub async fn is_suppressed_by_ap_ownership(
    _tx: &mut Tx,
    _event_type: &str,
    _ap_contact_id: Option<Uuid>,
    _ap_bill_id: Option<Uuid>,
) -> anyhow::Result<bool> {
    Ok(false)
}

/// Maps one committed `events` row into a books outbound webhook event, or
/// returns `Ok(None)` if the event kind is not part of the books webhook
/// catalogue.
pub async fn map_event_to_webhook(tx: &mut Tx, event: &Event) -> anyhow::Result<Option<MappedWebhookEvent>> {
    match event.kind.as_str() {
        "contact.created" => map_contact_created(tx, event).await,
        "invoice.created" => map_invoice_created(tx, event).await,
        "invoice.posted" => map_invoice_lifecycle(tx, event, "books.invoice.posted").await,
        "invoice.voided" => map_invoice_lifecycle(tx, event, "books.invoice.voided").await,
        "invoice.paid" => Ok(map_invoice_paid(event)),
        "payment.recorded" => map_payment_created(tx, event).await,
        "payment_applied" => map_payment_applied(tx, event).await,
        "payment_voided" => map_payment_voided(tx, event).await,
        "payment_refunded" => map_payment_refunded(tx, event).await,
        "bill.created" => map_bill_created(tx, event).await,
        "bill.posted" => map_bill_posted(tx, event).await,
        "bill.voided" => map_bill_voided(tx, event).await,
        "bill.paid" => Ok(map_bill_paid(event)),
        "vendor_payment.recorded" => map_vendor_payment_created(tx, event).await,
        "vendor_payment_applied" => map_vendor_payment_applied(tx, event).await,
        "vendor_payment_voided" => map_vendor_payment_voided(tx, event).await,
        "period.closed" => Ok(map_period_event(event, "books.period.closed", "closed_by")),
        "period.reopened" => Ok(map_period_event(event, "books.period.reopened", "reopened_by")),
        "reconciliation.completed" => Ok(map_reconciliation_completed(event)),
        "reconciliation.invalidated" => map_reconciliation_invalidated(tx, event).await,
        // Explicitly ignored #82 / #84 events:
        // - `scheduled_invoice_posted`: `billing_plan.post_due` already invokes
        //   `invoice.create` and `post_invoice_in_tx` in the same savepoint,
        //   emitting `invoice.created` -> `books.invoice.created` and
        //   `invoice.posted` -> `books.invoice.posted`; mapping this row too
        //   would duplicate `books.invoice.posted`.
        // - `contact.upsert_unchanged`: idempotent no-op (new contacts created
        //   via `contact.upsert_by_external` already emit `contact.created`).
        // - `invoice.line_added|line_updated|line_deleted`: draft line edits
        //   are not part of the fixed books outbound webhook catalogue.
        "scheduled_invoice_posted"
        | "contact.upsert_unchanged"
        | "invoice.line_added"
        | "invoice.line_updated"
        | "invoice.line_deleted" => Ok(None),
        _ => Ok(None),
    }
}

fn uuid_from_value(v: &Value) -> Option<Uuid> {
    v.as_str().and_then(|s| Uuid::parse_str(s).ok())
}

async fn map_contact_created(tx: &mut Tx, event: &Event) -> anyhow::Result<Option<MappedWebhookEvent>> {
    let contact_id = event
        .entity_id
        .or_else(|| uuid_from_value(&event.payload["contact"]["id"]))
        .or_else(|| uuid_from_value(&event.payload["contact_id"]));
    let Some(contact_id) = contact_id else {
        return Ok(None);
    };
    let (external_id, source) = if let Some(c) = contacts::get_by_id(tx, contact_id).await? {
        (c.external_id, c.source)
    } else {
        (
            event.payload["external_id"]
                .as_str()
                .or_else(|| event.payload["contact"]["external_id"].as_str())
                .map(str::to_owned),
            event.payload["external_source"]
                .as_str()
                .or_else(|| event.payload["contact"]["source"].as_str())
                .map(str::to_owned),
        )
    };
    let data = build_contact_created_data(contact_id, external_id.as_deref(), source.as_deref());
    Ok(Some(MappedWebhookEvent {
        event_type: "books.contact.created",
        data,
        originated_from: source,
        ap_contact_id: None,
        ap_bill_id: None,
    }))
}

async fn map_invoice_created(tx: &mut Tx, event: &Event) -> anyhow::Result<Option<MappedWebhookEvent>> {
    let invoice_id = event
        .entity_id
        .or_else(|| uuid_from_value(&event.payload["invoice_id"]));
    let Some(invoice_id) = invoice_id else {
        return Ok(None);
    };
    let (external_id, source) = if let Some(inv) = invoices::get_by_id(tx, invoice_id).await?.map(|r| r.invoice) {
        (inv.external_id, inv.source)
    } else {
        (
            event.payload["external_id"].as_str().map(str::to_owned),
            event.payload["source"].as_str().map(str::to_owned),
        )
    };
    Ok(Some(MappedWebhookEvent {
        event_type: "books.invoice.created",
        data: build_invoice_created_data(invoice_id, external_id.as_deref()),
        originated_from: source,
        ap_contact_id: None,
        ap_bill_id: None,
    }))
}

async fn map_invoice_lifecycle(
    tx: &mut Tx,
    event: &Event,
    event_type: &'static str,
) -> anyhow::Result<Option<MappedWebhookEvent>> {
    let invoice_id = event
        .entity_id
        .or_else(|| uuid_from_value(&event.payload["invoice_id"]));
    let Some(invoice_id) = invoice_id else {
        return Ok(None);
    };
    let (external_id, invoice_number, source) =
        if let Some(inv) = invoices::get_by_id(tx, invoice_id).await?.map(|r| r.invoice) {
            (inv.external_id, inv.invoice_number, inv.source)
        } else {
            (
                event.payload["external_id"].as_str().map(str::to_owned),
                event.payload["invoice_number"].as_str().map(str::to_owned),
                event.payload["source"].as_str().map(str::to_owned),
            )
        };
    Ok(Some(MappedWebhookEvent {
        event_type,
        data: build_invoice_lifecycle_data(invoice_id, external_id.as_deref(), invoice_number.as_deref()),
        originated_from: source,
        ap_contact_id: None,
        ap_bill_id: None,
    }))
}

fn map_invoice_paid(event: &Event) -> Option<MappedWebhookEvent> {
    let invoice_id = event
        .entity_id
        .or_else(|| uuid_from_value(&event.payload["invoice_id"]))?;
    let external_id = event.payload["external_id"].as_str();
    let invoice_number = event.payload["invoice_number"].as_str();
    let originated_from = event.payload["originated_from"].as_str().map(str::to_owned);
    Some(MappedWebhookEvent {
        event_type: "books.invoice.paid",
        data: build_invoice_lifecycle_data(invoice_id, external_id, invoice_number),
        originated_from,
        ap_contact_id: None,
        ap_bill_id: None,
    })
}

async fn map_payment_created(tx: &mut Tx, event: &Event) -> anyhow::Result<Option<MappedWebhookEvent>> {
    let payment_id = event
        .entity_id
        .or_else(|| uuid_from_value(&event.payload["payment_id"]));
    let Some(payment_id) = payment_id else {
        return Ok(None);
    };
    let (external_id, originated_from) = if let Some(p) = payments::get_by_id(tx, payment_id).await?.map(|r| r.payment)
    {
        (p.external_id, p.originated_from.or(p.external_source))
    } else {
        (
            event.payload["external_id"].as_str().map(str::to_owned),
            event.payload["originated_from"]
                .as_str()
                .or_else(|| event.payload["external_source"].as_str())
                .map(str::to_owned),
        )
    };
    Ok(Some(MappedWebhookEvent {
        event_type: "books.payment.created",
        data: build_payment_created_data(payment_id, external_id.as_deref()),
        originated_from,
        ap_contact_id: None,
        ap_bill_id: None,
    }))
}

async fn map_payment_applied(tx: &mut Tx, event: &Event) -> anyhow::Result<Option<MappedWebhookEvent>> {
    let payment_id = event
        .entity_id
        .or_else(|| uuid_from_value(&event.payload["payment_id"]));
    let Some(payment_id) = payment_id else {
        return Ok(None);
    };
    let Some(payment) = payments::get_by_id(tx, payment_id).await?.map(|r| r.payment) else {
        return Ok(None);
    };
    let contact_external_id = contacts::get_by_id(tx, payment.contact_id)
        .await?
        .and_then(|c| c.external_id);

    // Prefer the point-in-time snapshot captured on the committed event row;
    // fall back to querying active applications for older event rows.
    let applications: Vec<PaymentAppliedWebhookItem> = match event.payload.get("active_applications") {
        Some(v) if v.is_array() => serde_json::from_value(v.clone())
            .unwrap_or(store_wh::list_active_payment_applications_for_webhook(tx, payment.id).await?),
        _ => store_wh::list_active_payment_applications_for_webhook(tx, payment.id).await?,
    };

    let data = build_payment_applied_data(PaymentAppliedWebhookInput {
        payment_id: payment.id,
        external_id: payment.external_id.as_deref(),
        contact_id: payment.contact_id,
        contact_external_id: contact_external_id.as_deref(),
        paid_on: payment.received_at.date_naive(),
        amount_cents: payment.amount_cents,
        currency: &payment.currency,
        method: payment.method,
        reference: payment.payment_reference.as_deref(),
        applications,
    });

    Ok(Some(MappedWebhookEvent {
        event_type: "books.payment.applied",
        data,
        originated_from: payment.originated_from.or(payment.external_source),
        ap_contact_id: None,
        ap_bill_id: None,
    }))
}

async fn map_payment_voided(tx: &mut Tx, event: &Event) -> anyhow::Result<Option<MappedWebhookEvent>> {
    let payment_id = event
        .entity_id
        .or_else(|| uuid_from_value(&event.payload["payment_id"]));
    let Some(payment_id) = payment_id else {
        return Ok(None);
    };
    let reason = event.payload["reason"].as_str().unwrap_or("voided");
    let (external_id, originated_from) = if let Some(p) = payments::get_by_id(tx, payment_id).await?.map(|r| r.payment)
    {
        (p.external_id, p.originated_from.or(p.external_source))
    } else {
        (
            event.payload["external_id"].as_str().map(str::to_owned),
            event.payload["originated_from"]
                .as_str()
                .or_else(|| event.payload["external_source"].as_str())
                .map(str::to_owned),
        )
    };
    Ok(Some(MappedWebhookEvent {
        event_type: "books.payment.voided",
        data: build_payment_voided_data(payment_id, external_id.as_deref(), reason),
        originated_from,
        ap_contact_id: None,
        ap_bill_id: None,
    }))
}

async fn map_payment_refunded(tx: &mut Tx, event: &Event) -> anyhow::Result<Option<MappedWebhookEvent>> {
    let payment_id = event
        .entity_id
        .or_else(|| uuid_from_value(&event.payload["payment_id"]));
    let Some(payment_id) = payment_id else {
        return Ok(None);
    };
    let refund_amount_cents = Cents(event.payload["amount_cents"].as_i64().unwrap_or(0));
    let credit_note_id = uuid_from_value(&event.payload["credit_note_id"]);
    let full_refund = event.payload["full_refund"].as_bool().unwrap_or(false);

    let mut invoice_ids = if let Some(cn_id) = credit_note_id {
        store_wh::list_credit_note_invoice_ids(tx, cn_id).await?
    } else {
        Vec::new()
    };
    if invoice_ids.is_empty()
        && let Some(arr) = event.payload["unapplied_applications"].as_array()
    {
        for item in arr {
            if let Some(inv_id) = uuid_from_value(&item["invoice_id"])
                && !invoice_ids.contains(&inv_id)
            {
                invoice_ids.push(inv_id);
            }
        }
    }

    let originated_from = payments::get_by_id(tx, payment_id)
        .await?
        .and_then(|p| p.payment.originated_from.or(p.payment.external_source));

    Ok(Some(MappedWebhookEvent {
        event_type: "books.payment.refunded",
        data: build_payment_refunded_data(
            payment_id,
            refund_amount_cents,
            credit_note_id,
            &invoice_ids,
            full_refund,
        ),
        originated_from,
        ap_contact_id: None,
        ap_bill_id: None,
    }))
}

async fn map_bill_created(tx: &mut Tx, event: &Event) -> anyhow::Result<Option<MappedWebhookEvent>> {
    let bill_id = event.entity_id.or_else(|| uuid_from_value(&event.payload["bill_id"]));
    let Some(bill_id) = bill_id else {
        return Ok(None);
    };
    let bill = bills::get_by_id(tx, bill_id).await?.map(|r| r.bill);
    let contact_id = bill
        .as_ref()
        .map(|b| b.contact_id)
        .or_else(|| uuid_from_value(&event.payload["contact_id"]));
    let total_cents = bill
        .as_ref()
        .map(|b| b.total_cents.0)
        .or_else(|| event.payload["total_cents"].as_i64())
        .unwrap_or(0);
    let vendor_invoice_number = bill
        .as_ref()
        .and_then(|b| b.vendor_invoice_number.clone())
        .or_else(|| event.payload["vendor_invoice_number"].as_str().map(str::to_owned));
    let external_id = bill
        .as_ref()
        .and_then(|b| b.external_id.clone())
        .or_else(|| event.payload["external_id"].as_str().map(str::to_owned));
    let originated_from = bill.as_ref().and_then(|b| b.external_source.clone());

    let mut data = Map::new();
    data.insert("bill_id".to_owned(), json!(bill_id));
    data.insert("contact_id".to_owned(), json!(contact_id));
    data.insert("total_cents".to_owned(), json!(total_cents));
    data.insert("vendor_invoice_number".to_owned(), json!(vendor_invoice_number));
    if let Some(ext) = external_id {
        data.insert("external_id".to_owned(), json!(ext));
    }

    Ok(Some(MappedWebhookEvent {
        event_type: "books.bill.created",
        data: Value::Object(data),
        originated_from,
        ap_contact_id: contact_id,
        ap_bill_id: Some(bill_id),
    }))
}

async fn map_bill_posted(tx: &mut Tx, event: &Event) -> anyhow::Result<Option<MappedWebhookEvent>> {
    let bill_id = event.entity_id.or_else(|| uuid_from_value(&event.payload["bill_id"]));
    let Some(bill_id) = bill_id else {
        return Ok(None);
    };
    let bill = bills::get_by_id(tx, bill_id).await?.map(|r| r.bill);
    let contact_id = bill
        .as_ref()
        .map(|b| b.contact_id)
        .or_else(|| uuid_from_value(&event.payload["contact_id"]));
    let bill_number = bill
        .as_ref()
        .and_then(|b| b.bill_number.clone())
        .or_else(|| event.payload["bill_number"].as_str().map(str::to_owned));
    let vendor_invoice_number = bill
        .as_ref()
        .and_then(|b| b.vendor_invoice_number.clone())
        .or_else(|| event.payload["vendor_invoice_number"].as_str().map(str::to_owned));
    let total_cents = bill
        .as_ref()
        .map(|b| b.total_cents.0)
        .or_else(|| event.payload["total_cents"].as_i64())
        .unwrap_or(0);
    let external_id = bill
        .as_ref()
        .and_then(|b| b.external_id.clone())
        .or_else(|| event.payload["external_id"].as_str().map(str::to_owned));
    let originated_from = bill.as_ref().and_then(|b| b.external_source.clone());

    let mut data = Map::new();
    data.insert("bill_id".to_owned(), json!(bill_id));
    data.insert("bill_number".to_owned(), json!(bill_number));
    data.insert("vendor_invoice_number".to_owned(), json!(vendor_invoice_number));
    data.insert("total_cents".to_owned(), json!(total_cents));
    data.insert("contact_id".to_owned(), json!(contact_id));
    if let Some(ext) = external_id {
        data.insert("external_id".to_owned(), json!(ext));
    }

    Ok(Some(MappedWebhookEvent {
        event_type: "books.bill.posted",
        data: Value::Object(data),
        originated_from,
        ap_contact_id: contact_id,
        ap_bill_id: Some(bill_id),
    }))
}

async fn map_bill_voided(tx: &mut Tx, event: &Event) -> anyhow::Result<Option<MappedWebhookEvent>> {
    let bill_id = event.entity_id.or_else(|| uuid_from_value(&event.payload["bill_id"]));
    let Some(bill_id) = bill_id else {
        return Ok(None);
    };
    let bill = bills::get_by_id(tx, bill_id).await?.map(|r| r.bill);
    let contact_id = bill
        .as_ref()
        .map(|b| b.contact_id)
        .or_else(|| uuid_from_value(&event.payload["contact_id"]));
    let bill_number = bill
        .as_ref()
        .and_then(|b| b.bill_number.clone())
        .or_else(|| event.payload["bill_number"].as_str().map(str::to_owned));
    let vendor_invoice_number = bill
        .as_ref()
        .and_then(|b| b.vendor_invoice_number.clone())
        .or_else(|| event.payload["vendor_invoice_number"].as_str().map(str::to_owned));
    let external_id = bill
        .as_ref()
        .and_then(|b| b.external_id.clone())
        .or_else(|| event.payload["external_id"].as_str().map(str::to_owned));
    let originated_from = bill.as_ref().and_then(|b| b.external_source.clone());

    let mut data = Map::new();
    data.insert("bill_id".to_owned(), json!(bill_id));
    data.insert("bill_number".to_owned(), json!(bill_number));
    data.insert("vendor_invoice_number".to_owned(), json!(vendor_invoice_number));
    if let Some(cid) = contact_id {
        data.insert("contact_id".to_owned(), json!(cid));
    }
    if let Some(ext) = external_id {
        data.insert("external_id".to_owned(), json!(ext));
    }

    Ok(Some(MappedWebhookEvent {
        event_type: "books.bill.voided",
        data: Value::Object(data),
        originated_from,
        ap_contact_id: contact_id,
        ap_bill_id: Some(bill_id),
    }))
}

fn map_bill_paid(event: &Event) -> Option<MappedWebhookEvent> {
    let data = event.payload.get("bill_paid")?.clone();
    if !data.is_object() {
        return None;
    }
    let ap_bill_id = event.entity_id.or_else(|| uuid_from_value(&data["bill_id"]));
    let ap_contact_id = uuid_from_value(&data["contact_id"]);
    let originated_from = event.payload["originated_from"].as_str().map(str::to_owned);
    Some(MappedWebhookEvent {
        event_type: "books.bill.paid",
        data,
        originated_from,
        ap_contact_id,
        ap_bill_id,
    })
}

async fn map_vendor_payment_created(tx: &mut Tx, event: &Event) -> anyhow::Result<Option<MappedWebhookEvent>> {
    let vp_id = event
        .entity_id
        .or_else(|| uuid_from_value(&event.payload["vendor_payment_id"]))
        .or_else(|| uuid_from_value(&event.payload["payment_id"]));
    let Some(vp_id) = vp_id else {
        return Ok(None);
    };
    let vp = vendor_payments::get_by_id(tx, vp_id).await?.map(|r| r.payment);
    let contact_id = vp
        .as_ref()
        .map(|p| p.contact_id)
        .or_else(|| uuid_from_value(&event.payload["contact_id"]));
    let originated_from = vp
        .as_ref()
        .and_then(|p| p.originated_from.clone().or(p.external_source.clone()));

    let data = json!({
        "payment_id": vp_id,
        "vendor_payment_id": vp_id,
        "contact_id": contact_id,
        "amount_cents": event.payload["amount_cents"],
        "paid_on": event.payload["paid_on"],
        "paid_at": event.payload["paid_at"],
    });

    Ok(Some(MappedWebhookEvent {
        event_type: "books.vendor_payment.created",
        data,
        originated_from,
        ap_contact_id: contact_id,
        ap_bill_id: None,
    }))
}

async fn map_vendor_payment_applied(tx: &mut Tx, event: &Event) -> anyhow::Result<Option<MappedWebhookEvent>> {
    let vp_id = event
        .entity_id
        .or_else(|| uuid_from_value(&event.payload["vendor_payment_id"]))
        .or_else(|| uuid_from_value(&event.payload["payment_id"]));
    let Some(vp_id) = vp_id else {
        return Ok(None);
    };
    let vp = vendor_payments::get_by_id(tx, vp_id).await?.map(|r| r.payment);
    let contact_id = vp
        .as_ref()
        .map(|p| p.contact_id)
        .or_else(|| uuid_from_value(&event.payload["contact_id"]));
    let originated_from = vp
        .as_ref()
        .and_then(|p| p.originated_from.clone().or(p.external_source.clone()));

    let applications: Vec<Value> = event.payload["applications"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .map(|a| {
                    json!({
                        "bill_id": a["bill_id"],
                        "amount_cents": a["amount_cents"],
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let data = json!({
        "payment_id": vp_id,
        "vendor_payment_id": vp_id,
        "contact_id": contact_id,
        "paid_on": event.payload["paid_on"],
        "paid_at": event.payload["paid_at"],
        "applications": applications,
    });

    Ok(Some(MappedWebhookEvent {
        event_type: "books.vendor_payment.applied",
        data,
        originated_from,
        ap_contact_id: contact_id,
        ap_bill_id: None,
    }))
}

async fn map_vendor_payment_voided(tx: &mut Tx, event: &Event) -> anyhow::Result<Option<MappedWebhookEvent>> {
    let vp_id = event
        .entity_id
        .or_else(|| uuid_from_value(&event.payload["vendor_payment_id"]))
        .or_else(|| uuid_from_value(&event.payload["payment_id"]));
    let Some(vp_id) = vp_id else {
        return Ok(None);
    };
    let vp = vendor_payments::get_by_id(tx, vp_id).await?.map(|r| r.payment);
    let contact_id = vp
        .as_ref()
        .map(|p| p.contact_id)
        .or_else(|| uuid_from_value(&event.payload["contact_id"]));
    let originated_from = vp
        .as_ref()
        .and_then(|p| p.originated_from.clone().or(p.external_source.clone()));

    let data = json!({
        "payment_id": vp_id,
        "vendor_payment_id": vp_id,
        "contact_id": contact_id,
        "paid_on": event.payload["paid_on"],
        "paid_at": event.payload["paid_at"],
    });

    Ok(Some(MappedWebhookEvent {
        event_type: "books.vendor_payment.voided",
        data,
        originated_from,
        ap_contact_id: contact_id,
        ap_bill_id: None,
    }))
}

fn map_period_event(event: &Event, event_type: &'static str, actor_field: &'static str) -> Option<MappedWebhookEvent> {
    let period_id = event.entity_id?;
    let mut data = Map::new();
    data.insert("period_id".to_owned(), json!(period_id));
    data.insert("name".to_owned(), event.payload["name"].clone());
    data.insert("start_date".to_owned(), event.payload["start_date"].clone());
    data.insert("end_date".to_owned(), event.payload["end_date"].clone());
    data.insert(actor_field.to_owned(), json!(event.actor_email));
    Some(MappedWebhookEvent {
        event_type,
        data: Value::Object(data),
        originated_from: None,
        ap_contact_id: None,
        ap_bill_id: None,
    })
}

fn map_reconciliation_completed(event: &Event) -> Option<MappedWebhookEvent> {
    let recon_id = event
        .entity_id
        .or_else(|| uuid_from_value(&event.payload["reconciliation_id"]))?;
    let data = json!({
        "reconciliation_id": recon_id,
        "account_id": event.payload["account_id"],
        "account_name": event.payload["account_name"],
        "period_id": event.payload["period_id"],
        "period_name": event.payload["period_name"],
        "end_date": event.payload["end_date"],
        "ending_balance_minor": event.payload["ending_balance_cents"],
        "completed_at": event.payload["completed_at"],
    });
    Some(MappedWebhookEvent {
        event_type: "books.reconciliation.completed",
        data,
        originated_from: None,
        ap_contact_id: None,
        ap_bill_id: None,
    })
}

async fn map_reconciliation_invalidated(tx: &mut Tx, event: &Event) -> anyhow::Result<Option<MappedWebhookEvent>> {
    let recon_id = event
        .entity_id
        .or_else(|| uuid_from_value(&event.payload["reconciliation_id"]));
    let Some(recon_id) = recon_id else {
        return Ok(None);
    };
    let account_id = uuid_from_value(&event.payload["account_id"]);
    let period_id = uuid_from_value(&event.payload["period_id"]);

    let account_name = match event.payload["account_name"].as_str() {
        Some(n) => Some(n.to_owned()),
        None => match account_id {
            Some(aid) => accounts::get_by_id(tx, aid).await?.map(|a| a.name),
            None => None,
        },
    };
    let period_name = match event.payload["period_name"].as_str() {
        Some(n) => Some(n.to_owned()),
        None => match period_id {
            Some(pid) => periods::get(tx, pid).await?.map(|p| p.name),
            None => None,
        },
    };

    let data = json!({
        "reconciliation_id": recon_id,
        "account_id": account_id,
        "account_name": account_name,
        "period_id": period_id,
        "period_name": period_name,
        "stale_reason": event.payload["stale_reason"],
    });

    Ok(Some(MappedWebhookEvent {
        event_type: "books.reconciliation.invalidated",
        data,
        originated_from: None,
        ap_contact_id: None,
        ap_bill_id: None,
    }))
}

// ── Event-log scanning & delivery enqueueing ──────────────────────────────────

/// Scans up to `limit` event-log rows past `company_id`'s cursor inside `tx`,
/// creates one `pending` delivery per subscribed active endpoint (respecting
/// `created_after_event_id`, echo guard, and `SEAM(#97)` AP ownership), and
/// advances the cursor.
///
/// Returns `(events_scanned, deliveries_enqueued)`.
pub async fn enqueue_company_events_in_tx(
    tx: &mut Tx,
    company_id: Uuid,
    now: DateTime<Utc>,
    limit: i64,
) -> anyhow::Result<(usize, usize)> {
    let last_event_id = store_wh::lock_or_get_cursor(tx, company_id, now).await?;
    // A writer of this company still in flight may hold an id below the visible
    // maximum; scan nothing this pass rather than skip its event forever.
    let Some(upper_bound) = store_wh::safe_event_upper_bound(tx).await? else {
        return Ok((0, 0));
    };
    let events = store_wh::list_events_after_cursor(tx, last_event_id, upper_bound, limit).await?;
    if events.is_empty() {
        return Ok((0, 0));
    }

    let active_endpoints = store_wh::list_active_endpoints(tx).await?;
    let events_scanned = events.len();
    let max_scanned_id = events.last().map(|e| e.id).unwrap_or(last_event_id);
    let mut enqueued = 0usize;

    if !active_endpoints.is_empty() {
        for event in &events {
            let Some(mapped) = map_event_to_webhook(tx, event).await? else {
                continue;
            };

            if is_suppressed_by_ap_ownership(tx, mapped.event_type, mapped.ap_contact_id, mapped.ap_bill_id).await? {
                continue;
            }

            let matching: Vec<_> = active_endpoints
                .iter()
                .filter(|ep| {
                    event.id > ep.created_after_event_id
                        && ep.events.iter().any(|e| e == mapped.event_type)
                        && should_deliver_to_endpoint(mapped.originated_from.as_deref(), ep.owner_source.as_deref())
                })
                .collect();

            if matching.is_empty() {
                continue;
            }

            // Build the envelope ONCE per event so every subscribed endpoint
            // and every retry sees the exact same event_id and body.
            let event_id = event.id.to_string();
            let request_body = build_webhook_envelope(mapped.event_type, &event_id, event.at, mapped.data);

            for ep in matching {
                let inserted = store_wh::enqueue_delivery(
                    tx,
                    company_id,
                    NewWebhookDelivery {
                        webhook_endpoint_id: ep.id,
                        event_log_id: Some(event.id),
                        event_id: &event_id,
                        event_type: mapped.event_type,
                        request_body: &request_body,
                        redelivery_of_id: None,
                    },
                    now,
                )
                .await?;
                if inserted.is_some() {
                    enqueued += 1;
                }
            }
        }
    }

    store_wh::advance_cursor(tx, company_id, max_scanned_id, now).await?;
    Ok((events_scanned, enqueued))
}

// ── Crash-safe claim-before-send delivery ─────────────────────────────────────

/// Claims and delivers one pending webhook delivery row using the crash-safe
/// claim-before-send protocol.
pub async fn deliver_one_webhook(
    store: &Store,
    credential_cipher: &CredentialCipher,
    http_client: &Arc<dyn WebhookHttpClient>,
    company_id: Uuid,
    delivery_id: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<DeliveryAttemptOutcome> {
    // Step 1: Atomically claim `pending -> sending` (`attempt += 1`) and COMMIT
    // BEFORE issuing any HTTP request.
    let mut claim_tx = store.begin(company_id).await?;
    let Some(claimed) = store_wh::claim_delivery_for_sending(&mut claim_tx, delivery_id, now).await? else {
        claim_tx.rollback().await.ok();
        return Ok(DeliveryAttemptOutcome::AlreadyHandled);
    };

    // A reclaimed delivery whose final attempt was interrupted (worker died
    // after the claim) is failed rather than sent beyond `max_attempts`.
    if claimed.delivery.attempt > claimed.delivery.max_attempts {
        let error = "delivery interrupted during its final attempt".to_owned();
        store_wh::mark_delivery_failed(&mut claim_tx, delivery_id, None, None, &error, now).await?;
        claim_tx.commit().await?;
        return Ok(DeliveryAttemptOutcome::Failed {
            delivery_id,
            http_status: None,
            error,
            endpoint_disabled: false,
        });
    }

    // SEAM(#97): Re-check AP ownership right before send so a vendor switched
    // to Payvy between enqueue and retry is suppressed rather than sent
    // (extract `contact_id` / `bill_id` from `claimed.delivery.request_body`
    // JSON `"data"` when #97 wires `is_suppressed_by_ap_ownership`).
    let ap_suppressed = is_suppressed_by_ap_ownership(&mut claim_tx, &claimed.delivery.event_type, None, None).await?;
    if ap_suppressed {
        let reason = "AP ownership prevents delivery";
        store_wh::mark_delivery_suppressed(&mut claim_tx, delivery_id, reason, now).await?;
        claim_tx.commit().await?;
        return Ok(DeliveryAttemptOutcome::Suppressed {
            delivery_id,
            reason: reason.to_owned(),
        });
    }
    claim_tx.commit().await?;

    // Step 2: Decrypt signing secret and sign `"{timestamp}.{body}"` outside any
    // database transaction.
    let secret_cipher = WebhookSecretCipher::from_credential_cipher(credential_cipher);
    let raw_secret = match secret_cipher.decrypt(
        company_id,
        claimed.delivery.webhook_endpoint_id,
        &claimed.endpoint_secret_ciphertext,
    ) {
        Ok(s) => s,
        Err(err) => {
            return record_delivery_failure(
                store,
                company_id,
                &claimed.delivery,
                None,
                None,
                &format!("failed to decrypt endpoint secret: {err}"),
                now,
            )
            .await;
        }
    };

    let timestamp = now.timestamp();
    let signature = sign_outbound_webhook(
        raw_secret.as_bytes(),
        timestamp,
        claimed.delivery.request_body.as_bytes(),
    );

    let req = WebhookHttpRequest {
        url: claimed.endpoint_url.clone(),
        event_type: claimed.delivery.event_type.clone(),
        delivery_id: claimed.delivery.id,
        timestamp,
        signature,
        body: claimed.delivery.request_body.clone(),
        timeout: Duration::from_secs(HTTP_TIMEOUT_SECS),
    };

    // Step 3: Perform HTTP send OUTSIDE any database transaction.
    match http_client.send(req).await {
        Ok(resp) if (200..300).contains(&resp.status) => {
            let deduplicated = is_receiver_deduplicated(&resp.body);
            let truncated_body = truncate_response_body(&resp.body);
            let http_status = i32::from(resp.status);

            let mut tx = store.begin(company_id).await?;
            store_wh::mark_delivery_acknowledged(
                &mut tx,
                delivery_id,
                deduplicated,
                http_status,
                truncated_body.as_deref(),
                now,
            )
            .await?;
            store_wh::record_endpoint_delivery_success(&mut tx, claimed.delivery.webhook_endpoint_id, now).await?;
            tx.commit().await?;

            if deduplicated {
                Ok(DeliveryAttemptOutcome::Deduplicated {
                    delivery_id,
                    http_status,
                })
            } else {
                Ok(DeliveryAttemptOutcome::Succeeded {
                    delivery_id,
                    http_status,
                })
            }
        }
        Ok(resp) => {
            let http_status = i32::from(resp.status);
            let truncated_body = truncate_response_body(&resp.body);
            let err_msg = format!("HTTP {http_status}");
            record_delivery_failure(
                store,
                company_id,
                &claimed.delivery,
                Some(http_status),
                truncated_body.as_deref(),
                &err_msg,
                now,
            )
            .await
        }
        Err(err) => {
            let err_msg = err.to_string();
            record_delivery_failure(store, company_id, &claimed.delivery, None, None, &err_msg, now).await
        }
    }
}

async fn record_delivery_failure(
    store: &Store,
    company_id: Uuid,
    delivery: &store_wh::WebhookDelivery,
    http_status: Option<i32>,
    response_body: Option<&str>,
    raw_error: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<DeliveryAttemptOutcome> {
    let error_msg = truncate_error_message(raw_error);
    let mut tx = store.begin(company_id).await?;
    let (_failures, endpoint_disabled) =
        store_wh::record_endpoint_delivery_failure(&mut tx, delivery.webhook_endpoint_id, now).await?;

    let can_retry = delivery.attempt < delivery.max_attempts && !endpoint_disabled;
    if can_retry {
        let backoff_secs = retry_backoff_seconds(delivery.attempt);
        let next_attempt_at = now + chrono::Duration::seconds(backoff_secs);
        store_wh::reschedule_delivery_retry(
            &mut tx,
            delivery.id,
            http_status,
            response_body,
            &error_msg,
            next_attempt_at,
            now,
        )
        .await?;
        tx.commit().await?;
        Ok(DeliveryAttemptOutcome::Retried {
            delivery_id: delivery.id,
            attempt: delivery.attempt,
            next_attempt_at,
            http_status,
            error: error_msg,
        })
    } else {
        store_wh::mark_delivery_failed(&mut tx, delivery.id, http_status, response_body, &error_msg, now).await?;
        tx.commit().await?;
        Ok(DeliveryAttemptOutcome::Failed {
            delivery_id: delivery.id,
            http_status,
            error: error_msg,
            endpoint_disabled,
        })
    }
}

/// Runs one full dispatch + delivery pass for a single company:
/// 1. Scans new event-log rows past the company's cursor and enqueues pending
///    deliveries in one committed transaction.
/// 2. Delivers up to `limit` due pending deliveries (including retries and
///    manual redeliveries) outside any long-lived transaction.
pub async fn dispatch_company_webhooks(
    store: &Store,
    credential_cipher: &CredentialCipher,
    http_client: &Arc<dyn WebhookHttpClient>,
    company_id: Uuid,
    now: DateTime<Utc>,
    limit: i64,
) -> anyhow::Result<CompanyWebhookDispatchReport> {
    let mut report = CompanyWebhookDispatchReport::default();

    // Phase 1: Scan event log and enqueue deliveries in a short transaction.
    {
        let mut tx = store.begin(company_id).await?;
        let (scanned, enqueued) = enqueue_company_events_in_tx(&mut tx, company_id, now, limit).await?;
        tx.commit().await?;
        report.events_scanned = scanned;
        report.deliveries_enqueued = enqueued;
    }

    // Phase 2: Find due pending deliveries and deliver each with claim-before-send.
    let due_ids = {
        let mut tx = store.begin(company_id).await?;
        let ids = store_wh::list_due_delivery_ids_for_company(&mut tx, now, limit).await?;
        tx.rollback().await.ok();
        ids
    };

    for delivery_id in due_ids {
        match deliver_one_webhook(store, credential_cipher, http_client, company_id, delivery_id, now).await? {
            DeliveryAttemptOutcome::Succeeded { .. } => {
                report.deliveries_attempted += 1;
                report.succeeded += 1;
            }
            DeliveryAttemptOutcome::Deduplicated { .. } => {
                report.deliveries_attempted += 1;
                report.deduplicated += 1;
            }
            DeliveryAttemptOutcome::Retried { .. } => {
                report.deliveries_attempted += 1;
                report.retried += 1;
            }
            DeliveryAttemptOutcome::Failed { .. } => {
                report.deliveries_attempted += 1;
                report.failed += 1;
            }
            DeliveryAttemptOutcome::Suppressed { .. } => {
                report.suppressed += 1;
            }
            DeliveryAttemptOutcome::AlreadyHandled => {
                report.skipped += 1;
            }
        }
    }

    Ok(report)
}

/// Runs [`dispatch_company_webhooks`] for every company that currently has an
/// active webhook endpoint or a due pending delivery, one company at a time.
/// Per-company errors are logged and never abort other companies.
pub async fn process_all_companies(state: &AppState) -> anyhow::Result<WebhookWorkerPassReport> {
    let now = (state.clock)();
    let company_ids = {
        let mut tx = state.store.begin_unscoped().await?;
        let ids = store_wh::list_companies_with_webhook_work(&mut tx, now).await?;
        tx.rollback().await.ok();
        ids
    };

    let mut report = WebhookWorkerPassReport {
        companies_examined: company_ids.len(),
        ..Default::default()
    };

    for company_id in company_ids {
        match dispatch_company_webhooks(
            &state.store,
            &state.credential_cipher,
            &state.webhook_http,
            company_id,
            now,
            DEFAULT_DISPATCH_BATCH_LIMIT,
        )
        .await
        {
            Ok(company_report) => {
                report.companies_processed += 1;
                report.total_enqueued += company_report.deliveries_enqueued;
                report.total_succeeded += company_report.succeeded;
                report.total_deduplicated += company_report.deduplicated;
                report.total_retried += company_report.retried;
                report.total_failed += company_report.failed;
            }
            Err(err) => {
                report.companies_failed += 1;
                tracing::error!(
                    company_id = %company_id,
                    error = ?err,
                    "failed processing outbound webhooks for company"
                );
            }
        }
    }

    Ok(report)
}

/// Background ticker that periodically runs [`process_all_companies`].
pub struct WebhookWorker {
    stop_tx: watch::Sender<bool>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl WebhookWorker {
    pub fn start(state: AppState) -> Self {
        Self::start_with_interval(state, DEFAULT_WEBHOOK_POLL_INTERVAL)
    }

    pub fn start_with_interval(state: AppState, interval: Duration) -> Self {
        let (stop_tx, mut stop_rx) = watch::channel(false);
        let handle = tokio::spawn(async move {
            let start = tokio::time::Instant::now() + interval;
            let mut ticker = tokio::time::interval_at(start, interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = stop_rx.changed() => {
                        if *stop_rx.borrow() {
                            return;
                        }
                    }
                    _ = ticker.tick() => {
                        match process_all_companies(&state).await {
                            Ok(report) => {
                                if report.total_enqueued > 0
                                    || report.total_succeeded > 0
                                    || report.total_deduplicated > 0
                                    || report.total_retried > 0
                                    || report.total_failed > 0
                                    || report.companies_failed > 0
                                {
                                    tracing::info!(
                                        companies_processed = report.companies_processed,
                                        companies_failed = report.companies_failed,
                                        enqueued = report.total_enqueued,
                                        succeeded = report.total_succeeded,
                                        deduplicated = report.total_deduplicated,
                                        retried = report.total_retried,
                                        failed = report.total_failed,
                                        "outbound webhook worker pass completed"
                                    );
                                }
                            }
                            Err(err) => {
                                tracing::warn!(error = ?err, "outbound webhook worker pass failed");
                            }
                        }
                    }
                }
            }
        });
        Self {
            stop_tx,
            handle: Mutex::new(Some(handle)),
        }
    }

    pub async fn close(self) {
        let _ = self.stop_tx.send(true);
        let handle = self.handle.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(h) = handle {
            let _ = h.await;
        }
    }
}

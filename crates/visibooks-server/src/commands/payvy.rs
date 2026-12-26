//! Command handlers for the Payvy ledger API (`payvy.*`).
//!
//! Every Payvy HTTP endpoint delegates here so all writes go through the
//! command registry, append audit events in the same transaction, and reuse
//! the single bill posting/voiding rules (`commands::bill::post_bill_in_tx`
//! and `commands::bill::void_bill_in_tx`).

use std::collections::HashMap;

use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::account::{AccountSubType, AccountType};
use visibooks_domain::bill::{self as domain_bill, BillStatus};
use visibooks_domain::contact::ContactType;
use visibooks_domain::invoice::Quantity;
use visibooks_domain::ledger::EntryStatus;
use visibooks_domain::payvy::{
    self as domain_payvy, EXTERNAL_SOURCE_PAYVY, PAYVY_END_REASON_PAYMENT_VOIDED, PayvyErrorCode, PayvyReceiptKind,
    PayvyRefusal,
};
use visibooks_domain::permissions::{self, Permission};
use visibooks_domain::vendor_payment::VendorPaymentStatus;
use visibooks_store::bills::{self, Bill, NewBillLine, NewDraftBill, WriteError as BillWriteError};
use visibooks_store::payvy::{self as payvy_store, ClaimOutcome, PayvyStoreError, is_pg_busy_anyhow, is_pg_busy_sqlx};
use visibooks_store::vendor_payments::{self, VendorPayment, WriteError as VendorPaymentWriteError};
use visibooks_store::{access, accounts, clearing, contacts, journal, periods, segments, settings};

use super::access_control;
use super::bill as bill_cmd;
use super::vendor_payment as vendor_payment_cmd;
use super::{CommandError, Cx, parse};
use crate::Actor;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "payvy.post_bill" => post_bill(cx, parse(input)?).await,
        "payvy.set_bill_document_link" => set_bill_document_link(cx, parse(input)?).await,
        "payvy.void_bill" => void_bill(cx, parse(input)?).await,
        "payvy.post_vendor_payment" => post_vendor_payment(cx, parse(input)?).await,
        "payvy.set_vendor_payment_bank_reference" => set_vendor_payment_bank_reference(cx, parse(input)?).await,
        "payvy.void_vendor_payment" => void_vendor_payment(cx, parse(input)?).await,
        "payvy.list_accounts" => list_accounts(cx, parse(input)?).await,
        "payvy.list_periods" => list_periods(cx, parse(input)?).await,
        "payvy.list_contacts" => list_contacts(cx, parse(input)?).await,
        "payvy.list_segments" => list_segments(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

// ── Shared helpers (reused by #96 vendor payments) ────────────────────────────

/// Builds a [`CommandError`] carrying a stable Payvy error code and the
/// matching conflict (409) vs unprocessable (422) HTTP status.
pub(crate) fn payvy_err(code: PayvyErrorCode, message: impl Into<String>) -> CommandError {
    if code.is_conflict() {
        CommandError::conflict_with(code.as_str(), message, Map::new())
    } else {
        CommandError::refused(code.as_str(), message)
    }
}

pub(crate) fn refusal_err(r: PayvyRefusal) -> CommandError {
    payvy_err(r.code, r.message)
}

pub(crate) fn map_store_err(e: PayvyStoreError) -> CommandError {
    match e {
        PayvyStoreError::Busy => payvy_err(PayvyErrorCode::Busy, "Ledger is busy; retry the same request"),
        PayvyStoreError::DuplicateKey | PayvyStoreError::DuplicateResource => payvy_err(
            PayvyErrorCode::Conflict,
            "An external record already exists; reconcile it before retrying",
        ),
        PayvyStoreError::Db(err) => {
            if is_pg_busy_anyhow(&err) {
                payvy_err(PayvyErrorCode::Busy, "Ledger is busy; retry the same request")
            } else {
                CommandError::Internal(err)
            }
        }
    }
}

pub(crate) fn map_anyhow_busy(err: anyhow::Error) -> CommandError {
    if is_pg_busy_anyhow(&err) {
        payvy_err(PayvyErrorCode::Busy, "Ledger is busy; retry the same request")
    } else {
        CommandError::Internal(err)
    }
}

pub(crate) fn map_sqlx_busy(err: sqlx::Error) -> CommandError {
    if is_pg_busy_sqlx(&err) {
        payvy_err(PayvyErrorCode::Busy, "Ledger is busy; retry the same request")
    } else {
        CommandError::from(err)
    }
}

fn map_bill_write_err(e: BillWriteError) -> CommandError {
    match e {
        BillWriteError::DuplicateExternalId => payvy_err(
            PayvyErrorCode::Conflict,
            "An external record already exists; reconcile it before retrying",
        ),
        BillWriteError::DuplicateBillNumber => {
            payvy_err(PayvyErrorCode::Conflict, "Bill number collision; retry the request")
        }
        BillWriteError::ImmutableBill => payvy_err(PayvyErrorCode::Conflict, "Bills cannot be modified after posting"),
        BillWriteError::Db(err) => map_anyhow_busy(err),
    }
}

/// Enforces that an API key acting on Payvy write commands belongs to a user
/// who currently holds editor/post access (`Accountant`, `Admin`, or `Owner`,
/// never `Viewer`) on this company.
///
/// Shared by Payvy bill and vendor-payment write commands.
pub(crate) async fn ensure_editor_access(cx: &mut Cx<'_>) -> Result<(), CommandError> {
    if let Actor::Agent { key_id, .. } = *cx.actor {
        let key = access::get_agent_key(&mut cx.tx, cx.company_id, key_id)
            .await
            .map_err(map_anyhow_busy)?
            .ok_or_else(|| CommandError::Forbidden("API key not found".into()))?;
        let creator_role = access_control::resolve_person_role_in_tx(cx, cx.company_id, key.created_by).await?;
        if !creator_role.is_some_and(|r| permissions::role_allows(r, Permission::Post)) {
            return Err(CommandError::Forbidden(
                "Insufficient company role for write operations".into(),
            ));
        }
    }
    Ok(())
}

/// Generic idempotency receipt claim helper for `(company_id, kind, external_id)`.
///
/// Shared by bill (`PayvyReceiptKind::Bill`) and vendor-payment
/// (`PayvyReceiptKind::VendorPayment`) recording.
pub(crate) async fn claim_idempotent_receipt(
    cx: &mut Cx<'_>,
    kind: PayvyReceiptKind,
    external_id: &str,
    body_hash: &str,
) -> Result<ClaimOutcome, CommandError> {
    let outcome = payvy_store::claim_receipt(&mut cx.tx, cx.company_id, kind, external_id, body_hash, cx.now)
        .await
        .map_err(map_store_err)?;
    if let ClaimOutcome::BodyMismatch { .. } = outcome {
        return Err(payvy_err(
            PayvyErrorCode::BodyMismatch,
            "This external ID already has a different body",
        ));
    }
    Ok(outcome)
}

fn bill_result(bill: &Bill, external_id: &str) -> Value {
    json!({
        "id": bill.id,
        "external_id": external_id,
        "status": bill.status.as_str(),
        "journal_entry_id": bill.journal_entry_id,
    })
}

fn map_post_bill_error(err: CommandError) -> CommandError {
    match err {
        CommandError::Internal(e) if is_pg_busy_anyhow(&e) => {
            payvy_err(PayvyErrorCode::Busy, "Ledger is busy; retry the same request")
        }
        CommandError::Internal(e) => CommandError::Internal(e),
        other => match other.code() {
            "period_closed" | "period_locked" | "period_not_open" | "ledger_start_date_missing" => {
                payvy_err(PayvyErrorCode::PeriodClosed, "Choose an open accounting period")
            }
            "missing_required_segment"
            | "closed_segment"
            | "unknown_segment"
            | "segment_wrong_type"
            | "segment_not_found"
            | "segment_inactive" => payvy_err(
                PayvyErrorCode::MissingField,
                "Journal accounts require open segment coding",
            ),
            "account_not_found" | "account_inactive" => payvy_err(
                PayvyErrorCode::UnknownAccount,
                "Choose an active expense account in this entity",
            ),
            "ap_account_not_configured" | "invalid_ap_account" => {
                payvy_err(PayvyErrorCode::ValidationError, other.to_string())
            }
            _ => payvy_err(PayvyErrorCode::ValidationError, other.to_string()),
        },
    }
}

fn map_void_bill_error(err: CommandError) -> CommandError {
    match err {
        CommandError::Internal(e) if is_pg_busy_anyhow(&e) => {
            payvy_err(PayvyErrorCode::Busy, "Ledger is busy; retry the same request")
        }
        CommandError::Internal(e) => CommandError::Internal(e),
        other => match other.code() {
            "bill_has_payments" | "bill_has_debit_notes" => payvy_err(
                PayvyErrorCode::Conflict,
                "Reverse active payments and credits before voiding this bill",
            ),
            "period_closed" | "period_locked" | "period_not_open" => {
                payvy_err(PayvyErrorCode::PeriodClosed, "Choose an open accounting period")
            }
            "bill_not_posted" => payvy_err(PayvyErrorCode::Conflict, other.to_string()),
            _ => payvy_err(PayvyErrorCode::Conflict, other.to_string()),
        },
    }
}

// ── payvy.post_bill ───────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PostBillInput {
    external_id: String,
    bill: Value,
}

async fn post_bill(cx: &mut Cx<'_>, input: PostBillInput) -> Result<Value, CommandError> {
    ensure_editor_access(cx).await?;
    let external_id = domain_payvy::validate_external_id(&input.external_id)
        .map_err(refusal_err)?
        .to_owned();

    let mut bill_obj = match input.bill {
        Value::Object(map) => map,
        _ => return Err(payvy_err(PayvyErrorCode::ValidationError, "Expected an object")),
    };

    // Normalize nested `service_period` into flat `service_period_start`/`_end`
    // BEFORE hashing so both spellings produce identical SHA-256 hashes.
    domain_payvy::normalize_service_period(&mut bill_obj).map_err(refusal_err)?;

    // Validate `document_url` (if supplied and non-null) BEFORE receipt lookup
    // so retries carrying a bad URL are still refused.
    if let Some(raw_url) = bill_obj.get("document_url")
        && !raw_url.is_null()
    {
        let Some(url_str) = raw_url.as_str() else {
            return Err(payvy_err(PayvyErrorCode::ValidationError, "Invalid text field"));
        };
        domain_payvy::validate_document_url(url_str).map_err(refusal_err)?;
    }

    let body_hash = domain_payvy::compute_body_hash(PayvyReceiptKind::Bill, &bill_obj);

    let receipt = match claim_idempotent_receipt(cx, PayvyReceiptKind::Bill, &external_id, &body_hash).await? {
        ClaimOutcome::Replay(existing) => {
            let resource_id = existing
                .resource_id
                .ok_or_else(|| payvy_err(PayvyErrorCode::Conflict, "Payvy receipt has no linked bill"))?;
            let bill = bills::get_for_update(&mut cx.tx, resource_id)
                .await
                .map_err(map_anyhow_busy)?
                .ok_or(CommandError::NotFound("bill"))?;
            cx.emit(
                "payvy.bill_replayed",
                Some(bill.id),
                json!({
                    "external_id": external_id,
                    "resource_id": bill.id,
                    "status": bill.status.as_str(),
                }),
            )
            .await?;
            return Ok(json!({
                "created": false,
                "data": bill_result(&bill, &external_id),
            }));
        }
        ClaimOutcome::Claimed(claimed) => claimed,
        ClaimOutcome::BodyMismatch { .. } => unreachable!("handled by claim_idempotent_receipt"),
    };

    // Never adopt an existing payvy-keyed bill that lacks a receipt.
    if bills::exists_by_external(&mut cx.tx, EXTERNAL_SOURCE_PAYVY, &external_id)
        .await
        .map_err(map_anyhow_busy)?
    {
        return Err(payvy_err(
            PayvyErrorCode::Conflict,
            "An existing record needs an explicit import link",
        ));
    }

    let parsed = domain_payvy::validate_bill_body(&bill_obj).map_err(refusal_err)?;

    // Lock the vendor row to serialize same-vendor duplicate-invoice checks.
    let vendor = contacts::get_for_update(&mut cx.tx, parsed.contact_id)
        .await
        .map_err(map_anyhow_busy)?;
    let Some(vendor) =
        vendor.filter(|c| c.archived_at.is_none() && matches!(c.contact_type, ContactType::Vendor | ContactType::Both))
    else {
        return Err(payvy_err(
            PayvyErrorCode::VendorUnlinked,
            "Choose an active vendor in this entity",
        ));
    };

    if let Some(target_norm) = domain_bill::normalize_vendor_invoice_number(Some(&parsed.vendor_invoice_number)) {
        let existing_numbers = bills::list_non_void_vendor_invoice_numbers(&mut cx.tx, vendor.id)
            .await
            .map_err(map_anyhow_busy)?;
        if existing_numbers
            .iter()
            .any(|raw| domain_bill::normalize_vendor_invoice_number(Some(raw)).as_deref() == Some(target_norm.as_str()))
        {
            return Err(payvy_err(
                PayvyErrorCode::DuplicateInvoice,
                "This vendor invoice already exists; link it rather than reposting",
            ));
        }
    }

    // Check ledger start date and covering period before creating a draft.
    let company_settings = settings::get_or_default(&mut cx.tx, cx.company_id)
        .await
        .map_err(map_anyhow_busy)?;
    let Some(ledger_start_date) = company_settings.ledger_start_date else {
        return Err(payvy_err(
            PayvyErrorCode::PeriodClosed,
            "Opening balances must be saved before posting bills",
        ));
    };
    if parsed.issue_date < ledger_start_date {
        return Err(payvy_err(
            PayvyErrorCode::PeriodClosed,
            "Date precedes the ledger start",
        ));
    }
    if let Some(period) = periods::find_covering_date_for_update(&mut cx.tx, parsed.issue_date)
        .await
        .map_err(map_sqlx_busy)?
        && !period.status.accepts_edits()
    {
        return Err(payvy_err(PayvyErrorCode::PeriodClosed, "Period is closed"));
    }

    // Validate each line's expense account, optional segment, and required
    // segment types (when segmentation is enabled).
    for line in &parsed.lines {
        let acct = accounts::get_by_id(&mut cx.tx, line.account_id)
            .await
            .map_err(map_anyhow_busy)?;
        let Some(acct) = acct.filter(|a| a.active && a.account_type == AccountType::Expense) else {
            return Err(payvy_err(
                PayvyErrorCode::UnknownAccount,
                "Choose an active expense account in this entity",
            ));
        };

        let seg_type_id = if let Some(seg_id) = line.segment_id {
            let seg = segments::get_segment_by_id(&mut cx.tx, seg_id)
                .await
                .map_err(map_anyhow_busy)?;
            let Some(seg) = seg.filter(|s| s.active && s.accepts_postings()) else {
                return Err(payvy_err(
                    PayvyErrorCode::MissingField,
                    "Choose an open segment in this entity",
                ));
            };
            Some(seg.segment_type_id)
        } else {
            None
        };

        if company_settings.segmentation_enabled {
            let reqs = segments::list_requirements(&mut cx.tx, Some(acct.id), None)
                .await
                .map_err(map_anyhow_busy)?;
            let uncovered = reqs.iter().any(|r| Some(r.segment_type_id) != seg_type_id);
            if uncovered {
                return Err(payvy_err(
                    PayvyErrorCode::MissingField,
                    "An account requires additional segment coding",
                ));
            }
        }
    }

    let mut evidence = Map::new();
    if let Some(ref url) = parsed.document_url {
        evidence.insert("document_url".to_owned(), json!(url));
    }
    if let Some((start, end)) = parsed.service_period {
        evidence.insert(
            "service_period_start".to_owned(),
            json!(start.format("%Y-%m-%d").to_string()),
        );
        evidence.insert(
            "service_period_end".to_owned(),
            json!(end.format("%Y-%m-%d").to_string()),
        );
    }
    let metadata = json!({ "payvy": Value::Object(evidence) });

    let new_lines: Vec<NewBillLine<'_>> = parsed
        .lines
        .iter()
        .enumerate()
        .map(|(idx, line)| NewBillLine {
            position: (idx as i32) + 1,
            account_id: Some(line.account_id),
            item_id: None,
            disposition: None,
            description: line.description.as_deref(),
            quantity: Quantity::ONE,
            unit_price_cents: line.amount_cents,
            amount_cents: line.amount_cents,
            tax_rate_id: None,
            tax_rate_millipercent_snapshot: None,
            tax_amount_cents: Cents::ZERO,
            segment_id: line.segment_id,
        })
        .collect();

    let (draft, _) = bills::create_draft(
        &mut cx.tx,
        cx.company_id,
        NewDraftBill {
            contact_id: vendor.id,
            vendor_invoice_number: Some(&parsed.vendor_invoice_number),
            po_number: None,
            issue_date: parsed.issue_date,
            due_date: parsed.due_date,
            currency: &parsed.currency,
            subtotal_cents: parsed.total_cents,
            tax_cents: Cents::ZERO,
            total_cents: parsed.total_cents,
            balance_due_cents: parsed.total_cents,
            notes: parsed.notes.as_deref(),
            external_source: Some(EXTERNAL_SOURCE_PAYVY),
            external_id: Some(&external_id),
            metadata: &metadata,
        },
        &new_lines,
        cx.now,
    )
    .await
    .map_err(map_bill_write_err)?;

    // Post through the single existing bill posting path. Any failure rolls back
    // the entire transaction so no draft and no receipt remain.
    let outcome = bill_cmd::post_bill_in_tx(cx, draft.id)
        .await
        .map_err(map_post_bill_error)?;

    payvy_store::attach_resource(&mut cx.tx, receipt.id, outcome.bill.id, None, cx.now)
        .await
        .map_err(map_store_err)?;

    cx.emit(
        "payvy.bill_posted",
        Some(outcome.bill.id),
        json!({
            "external_id": external_id,
            "resource_id": outcome.bill.id,
            "journal_entry_id": outcome.bill.journal_entry_id,
        }),
    )
    .await?;

    Ok(json!({
        "created": true,
        "data": bill_result(&outcome.bill, &external_id),
    }))
}

// ── payvy.set_bill_document_link ──────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetDocumentLinkInput {
    external_id: String,
    document_link: String,
}

async fn set_bill_document_link(cx: &mut Cx<'_>, input: SetDocumentLinkInput) -> Result<Value, CommandError> {
    ensure_editor_access(cx).await?;
    let external_id = domain_payvy::validate_external_id(&input.external_id)
        .map_err(refusal_err)?
        .to_owned();

    let receipt = payvy_store::get_by_external_id_for_update(&mut cx.tx, PayvyReceiptKind::Bill, &external_id)
        .await
        .map_err(map_store_err)?
        .ok_or(CommandError::NotFound("payvy_receipt"))?;

    let resource_id = receipt.resource_id.ok_or(CommandError::NotFound("bill"))?;

    let bill = bills::get_for_update(&mut cx.tx, resource_id)
        .await
        .map_err(map_anyhow_busy)?
        .ok_or(CommandError::NotFound("bill"))?;

    if bill.status == BillStatus::Void {
        return Err(payvy_err(
            PayvyErrorCode::Conflict,
            "A voided bill has no document link to set",
        ));
    }

    let validated_url = domain_payvy::validate_document_url(&input.document_link).map_err(refusal_err)?;

    let mut metadata = bill.metadata.as_object().cloned().unwrap_or_default();
    let mut payvy_meta = metadata
        .get("payvy")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    payvy_meta.insert("document_url".to_owned(), json!(validated_url));
    metadata.insert("payvy".to_owned(), Value::Object(payvy_meta));
    let new_metadata = Value::Object(metadata);

    let updated = bills::update_metadata(&mut cx.tx, bill.id, &new_metadata, cx.now)
        .await
        .map_err(map_bill_write_err)?
        .ok_or(CommandError::NotFound("bill"))?;

    cx.emit(
        "payvy.bill_document_link_updated",
        Some(updated.id),
        json!({
            "external_id": external_id,
            "resource_id": updated.id,
            "document_url": validated_url,
        }),
    )
    .await?;

    Ok(json!({
        "data": bill_result(&updated, &external_id),
    }))
}

// ── payvy.void_bill ───────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VoidBillInput {
    external_id: Option<String>,
    bill_id: Option<Uuid>,
}

async fn void_bill(cx: &mut Cx<'_>, input: VoidBillInput) -> Result<Value, CommandError> {
    ensure_editor_access(cx).await?;

    let receipt = match (input.external_id.as_deref(), input.bill_id) {
        (Some(raw_ext), None) => {
            let ext = domain_payvy::validate_external_id(raw_ext).map_err(refusal_err)?;
            payvy_store::get_by_external_id_for_update(&mut cx.tx, PayvyReceiptKind::Bill, ext)
                .await
                .map_err(map_store_err)?
                .ok_or(CommandError::NotFound("payvy_receipt"))?
        }
        (None, Some(bill_id)) => {
            // Resolves only receipts in the caller's company (forced RLS).
            payvy_store::get_by_resource_id_for_update(&mut cx.tx, PayvyReceiptKind::Bill, bill_id)
                .await
                .map_err(map_store_err)?
                .ok_or(CommandError::NotFound("payvy_receipt"))?
        }
        _ => {
            return Err(payvy_err(
                PayvyErrorCode::ValidationError,
                "Provide exactly one of external_id or bill_id",
            ));
        }
    };

    let resource_id = receipt.resource_id.ok_or(CommandError::NotFound("bill"))?;
    let bill = bills::get_for_update(&mut cx.tx, resource_id)
        .await
        .map_err(map_anyhow_busy)?
        .ok_or(CommandError::NotFound("bill"))?;

    if bill.status == BillStatus::Void {
        cx.emit(
            "payvy.bill_void_replayed",
            Some(bill.id),
            json!({
                "external_id": receipt.external_id,
                "resource_id": bill.id,
            }),
        )
        .await?;
        return Ok(json!({
            "data": bill_result(&bill, &receipt.external_id),
        }));
    }

    // Verify posted journal exists before delegating to the single void path.
    let Some(je_id) = bill.journal_entry_id else {
        return Err(payvy_err(
            PayvyErrorCode::Conflict,
            "Missing posted journal; reconcile before voiding",
        ));
    };
    let je = journal::get_for_update(&mut cx.tx, je_id)
        .await
        .map_err(map_anyhow_busy)?
        .ok_or_else(|| {
            payvy_err(
                PayvyErrorCode::Conflict,
                "Missing posted journal; reconcile before voiding",
            )
        })?;
    if !matches!(je.status, EntryStatus::Posted | EntryStatus::Reversed) {
        return Err(payvy_err(PayvyErrorCode::Conflict, "Journal is not posted"));
    }

    let outcome = bill_cmd::void_bill_in_tx(cx, bill.id)
        .await
        .map_err(map_void_bill_error)?;

    cx.emit(
        "payvy.bill_voided",
        Some(outcome.bill.id),
        json!({
            "external_id": receipt.external_id,
            "resource_id": outcome.bill.id,
            "journal_entry_id": outcome.bill.journal_entry_id,
            "reversal_entry_id": outcome.reversal_entry_id,
        }),
    )
    .await?;

    Ok(json!({
        "data": bill_result(&outcome.bill, &receipt.external_id),
    }))
}

// ── Cached reads for the Payvy adapter ────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PageInput {
    limit: Option<i64>,
    after: Option<Uuid>,
}

fn build_page<T>(mut rows: Vec<T>, limit: i64, id_of: impl Fn(&T) -> Uuid) -> (Vec<T>, Value) {
    let cap = limit as usize;
    let has_more = rows.len() > cap;
    rows.truncate(cap);
    let next_cursor = if has_more {
        rows.last().map(|r| id_of(r).to_string())
    } else {
        None
    };
    let page = json!({
        "limit": limit,
        "has_more": has_more,
        "next_cursor": next_cursor,
    });
    (rows, page)
}

async fn list_accounts(cx: &mut Cx<'_>, input: PageInput) -> Result<Value, CommandError> {
    let limit = domain_payvy::validate_catalog_limit(input.limit).map_err(refusal_err)?;
    let raw = accounts::list_page_by_id(&mut cx.tx, input.after, limit)
        .await
        .map_err(map_anyhow_busy)?;
    let (rows, page) = build_page(raw, limit, |a| a.id);

    let account_ids: Vec<Uuid> = rows.iter().map(|a| a.id).collect();
    let reqs_by_acct = segments::list_required_segment_type_ids_for_accounts(&mut cx.tx, &account_ids)
        .await
        .map_err(map_anyhow_busy)?;

    let data: Vec<Value> = rows
        .into_iter()
        .map(|a| {
            let req_ids = reqs_by_acct.get(&a.id).cloned().unwrap_or_default();
            json!({
                "id": a.id,
                "number": a.number,
                "name": a.name,
                "account_type": a.account_type.as_str(),
                "sub_type": a.sub_type.map(|st| st.as_str()),
                "normal_balance": a.normal_balance.as_str(),
                "active": a.active,
                "required_segment_type_ids": req_ids,
            })
        })
        .collect();

    Ok(json!({
        "data": data,
        "page": page,
    }))
}

async fn list_periods(cx: &mut Cx<'_>, input: PageInput) -> Result<Value, CommandError> {
    let limit = domain_payvy::validate_catalog_limit(input.limit).map_err(refusal_err)?;
    let raw = periods::list_page_by_id(&mut cx.tx, input.after, limit)
        .await
        .map_err(map_sqlx_busy)?;
    let (rows, page) = build_page(raw, limit, |p| p.id);

    let company_settings = settings::get_or_default(&mut cx.tx, cx.company_id)
        .await
        .map_err(map_anyhow_busy)?;

    let data: Vec<Value> = rows
        .into_iter()
        .map(|p| {
            json!({
                "id": p.id,
                "name": p.name,
                "start_date": p.start_date,
                "end_date": p.end_date,
                "status": p.status.as_str(),
            })
        })
        .collect();

    Ok(json!({
        "data": data,
        "page": page,
        "ledger_start_date": company_settings.ledger_start_date,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListContactsInput {
    contact_type: Option<ContactType>,
    email: Option<String>,
    q: Option<String>,
    limit: Option<i64>,
    after: Option<Uuid>,
}

async fn list_contacts(cx: &mut Cx<'_>, input: ListContactsInput) -> Result<Value, CommandError> {
    let limit = domain_payvy::validate_catalog_limit(input.limit).map_err(refusal_err)?;
    let raw = contacts::list_page_by_id(
        &mut cx.tx,
        input.contact_type,
        input.email.as_deref(),
        input.q.as_deref(),
        input.after,
        limit,
    )
    .await
    .map_err(map_anyhow_busy)?;
    let (rows, page) = build_page(raw, limit, |c| c.id);

    let data: Vec<Value> = rows
        .into_iter()
        .map(|c| {
            // Never emit raw `tax_id` in list projections.
            json!({
                "id": c.id,
                "external_id": c.external_id,
                "external_source": c.source,
                "archived": c.archived_at.is_some(),
                "name": c.name,
                "email": c.email,
                "phone": c.phone,
                "contact_type": c.contact_type.as_str(),
                "ap_owner": c.ap_owner.as_str(),
                "billing_address": c.billing_address,
                "is_1099_eligible": c.is_1099_eligible,
                "default_expense_account_id": c.default_expense_account_id,
                "created_at": c.created_at,
                "updated_at": c.updated_at,
            })
        })
        .collect();

    Ok(json!({
        "data": data,
        "page": page,
    }))
}

async fn list_segments(cx: &mut Cx<'_>, input: PageInput) -> Result<Value, CommandError> {
    let limit = domain_payvy::validate_catalog_limit(input.limit).map_err(refusal_err)?;
    let raw = segments::list_segments_page_by_id(&mut cx.tx, input.after, limit)
        .await
        .map_err(map_anyhow_busy)?;
    let (rows, page) = build_page(raw, limit, |(s, _)| s.id);

    let company_settings = settings::get_or_default(&mut cx.tx, cx.company_id)
        .await
        .map_err(map_anyhow_busy)?;

    let data: Vec<Value> = rows
        .into_iter()
        .map(|(s, st)| {
            json!({
                "id": s.id,
                "name": s.name,
                "code": s.code,
                "active": s.active,
                "accepts_postings": s.accepts_postings(),
                "segment_type": {
                    "id": st.id,
                    "name": st.name,
                    "code": st.code,
                },
            })
        })
        .collect();

    Ok(json!({
        "data": data,
        "page": page,
        "segmentation_enabled": company_settings.segmentation_enabled,
    }))
}

// ── Vendor payment helpers & handlers (#96) ───────────────────────────────────

fn vendor_payment_result(payment: &VendorPayment, external_id: &str) -> Value {
    json!({
        "id": payment.id,
        "external_id": external_id,
        "status": payment.status.as_str(),
        "journal_entry_id": payment.journal_entry_id,
    })
}

fn map_vendor_payment_write_err(e: VendorPaymentWriteError) -> CommandError {
    match e {
        VendorPaymentWriteError::DuplicateExternalId => payvy_err(
            PayvyErrorCode::Conflict,
            "An external record already exists; reconcile it before retrying",
        ),
        VendorPaymentWriteError::DuplicateActiveApplication | VendorPaymentWriteError::ImmutableApplication => {
            payvy_err(PayvyErrorCode::Conflict, e.to_string())
        }
        VendorPaymentWriteError::Db(err) => map_anyhow_busy(err),
    }
}

fn map_post_vendor_payment_error(err: CommandError) -> CommandError {
    match err {
        CommandError::Internal(e) if is_pg_busy_anyhow(&e) => {
            payvy_err(PayvyErrorCode::Busy, "Ledger is busy; retry the same request")
        }
        CommandError::Internal(e) => CommandError::Internal(e),
        other => match other.code() {
            "period_closed" | "period_locked" | "period_not_open" | "ledger_start_date_missing" => {
                payvy_err(PayvyErrorCode::PeriodClosed, "Choose an open accounting period")
            }
            "missing_required_segment"
            | "closed_segment"
            | "unknown_segment"
            | "segment_wrong_type"
            | "segment_not_found"
            | "segment_inactive" => payvy_err(
                PayvyErrorCode::MissingField,
                "Journal accounts require open segment coding",
            ),
            "duplicate_external_id" | "application_already_exists" | "bill_not_payable" => payvy_err(
                PayvyErrorCode::Conflict,
                "An external record already exists; reconcile it before retrying",
            ),
            _ => payvy_err(PayvyErrorCode::ValidationError, other.to_string()),
        },
    }
}

fn map_void_vendor_payment_error(err: CommandError) -> CommandError {
    match err {
        CommandError::Internal(e) if is_pg_busy_anyhow(&e) => {
            payvy_err(PayvyErrorCode::Busy, "Ledger is busy; retry the same request")
        }
        CommandError::Internal(e) => CommandError::Internal(e),
        other => match other.code() {
            "vendor_payment_settled" => payvy_err(
                PayvyErrorCode::Conflict,
                "Reconcile the bank clearing settlement before voiding this payment",
            ),
            "period_closed" | "period_locked" | "period_not_open" => {
                payvy_err(PayvyErrorCode::PeriodClosed, "Choose an open accounting period")
            }
            _ => payvy_err(PayvyErrorCode::Conflict, other.to_string()),
        },
    }
}

/// Sets `payment_reference` on a locked vendor payment at most once:
/// - If already set to a different non-empty string -> `409 BODY_MISMATCH`.
/// - If already set to the same string -> returns `(payment, false)` (replay).
/// - If absent/blank -> persists it and returns `(updated, true)`.
async fn apply_bank_reference_once(
    cx: &mut Cx<'_>,
    payment: VendorPayment,
    reference: &str,
) -> Result<(VendorPayment, bool), CommandError> {
    if let Some(existing) = payment.payment_reference.as_deref().filter(|s| !s.trim().is_empty()) {
        if existing != reference {
            return Err(payvy_err(
                PayvyErrorCode::BodyMismatch,
                "Bank reference is already recorded",
            ));
        }
        return Ok((payment, false));
    }

    let updated = vendor_payments::set_payment_reference_if_blank(&mut cx.tx, payment.id, reference, cx.now)
        .await
        .map_err(map_vendor_payment_write_err)?
        .ok_or_else(|| payvy_err(PayvyErrorCode::BodyMismatch, "Bank reference is already recorded"))?;
    Ok((updated, true))
}

// ── payvy.post_vendor_payment ─────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PostVendorPaymentInput {
    external_id: String,
    payment: Value,
}

async fn post_vendor_payment(cx: &mut Cx<'_>, input: PostVendorPaymentInput) -> Result<Value, CommandError> {
    ensure_editor_access(cx).await?;
    let external_id = domain_payvy::validate_external_id(&input.external_id)
        .map_err(refusal_err)?
        .to_owned();

    let payment_obj = match input.payment {
        Value::Object(map) => map,
        _ => return Err(payvy_err(PayvyErrorCode::ValidationError, "Expected an object")),
    };

    // `bank_reference` is transport metadata excluded from the canonical body hash.
    let body_hash = domain_payvy::compute_body_hash(PayvyReceiptKind::VendorPayment, &payment_obj);

    let receipt = match claim_idempotent_receipt(cx, PayvyReceiptKind::VendorPayment, &external_id, &body_hash).await? {
        ClaimOutcome::Replay(existing) => {
            let resource_id = existing
                .resource_id
                .ok_or_else(|| payvy_err(PayvyErrorCode::Conflict, "Payvy receipt has no linked vendor payment"))?;
            let mut payment = vendor_payments::get_for_update(&mut cx.tx, resource_id)
                .await
                .map_err(map_anyhow_busy)?
                .ok_or(CommandError::NotFound("vendor_payment"))?;

            let mut reference_filled = false;
            if let Some(raw_ref) = payment_obj.get("bank_reference")
                && !raw_ref.is_null()
            {
                let validated = domain_payvy::validate_bank_reference_value(raw_ref).map_err(refusal_err)?;
                let (updated, changed) = apply_bank_reference_once(cx, payment, &validated).await?;
                payment = updated;
                reference_filled = changed;
            }

            cx.emit(
                "payvy.vendor_payment_replayed",
                Some(payment.id),
                json!({
                    "external_id": external_id,
                    "resource_id": payment.id,
                    "status": payment.status.as_str(),
                    "payment_reference": payment.payment_reference,
                    "reference_filled": reference_filled,
                }),
            )
            .await?;

            return Ok(json!({
                "created": false,
                "data": vendor_payment_result(&payment, &external_id),
            }));
        }
        ClaimOutcome::Claimed(claimed) => claimed,
        ClaimOutcome::BodyMismatch { .. } => unreachable!("handled by claim_idempotent_receipt"),
    };

    // Never adopt an existing payvy-keyed vendor payment that lacks a receipt.
    if vendor_payments::exists_by_external(&mut cx.tx, EXTERNAL_SOURCE_PAYVY, &external_id)
        .await
        .map_err(map_anyhow_busy)?
    {
        return Err(payvy_err(
            PayvyErrorCode::Conflict,
            "An existing record needs an explicit import link",
        ));
    }

    let parsed = domain_payvy::validate_vendor_payment_body(&payment_obj).map_err(refusal_err)?;

    // Lock the vendor row `FOR UPDATE` so Payvy payment recording serializes
    // with `contact.set_ap_ownership` rollback checks.
    let vendor = contacts::get_for_update(&mut cx.tx, parsed.contact_id)
        .await
        .map_err(map_anyhow_busy)?;
    let Some(vendor) =
        vendor.filter(|c| c.archived_at.is_none() && matches!(c.contact_type, ContactType::Vendor | ContactType::Both))
    else {
        return Err(payvy_err(
            PayvyErrorCode::VendorUnlinked,
            "Choose an active vendor in this entity",
        ));
    };

    // Active asset account with sub_type bank or cash (validated and stored on
    // the receipt only; never selects the credit account or posts to bank).
    let bank_acct = accounts::get_by_id(&mut cx.tx, parsed.bank_account_id)
        .await
        .map_err(map_anyhow_busy)?;
    let Some(bank_acct) = bank_acct.filter(|a| {
        a.active
            && a.account_type == AccountType::Asset
            && matches!(a.sub_type, Some(AccountSubType::Bank | AccountSubType::Cash))
    }) else {
        return Err(payvy_err(
            PayvyErrorCode::UnknownAccount,
            "Choose an active bank account in this entity",
        ));
    };

    // Ledger start date and covering period for `paid_on`.
    let company_settings = settings::get_or_default(&mut cx.tx, cx.company_id)
        .await
        .map_err(map_anyhow_busy)?;
    let Some(ledger_start_date) = company_settings.ledger_start_date else {
        return Err(payvy_err(
            PayvyErrorCode::PeriodClosed,
            "Opening balances must be saved before posting payments",
        ));
    };
    if parsed.paid_on < ledger_start_date {
        return Err(payvy_err(
            PayvyErrorCode::PeriodClosed,
            "Date precedes the ledger start",
        ));
    }
    if let Some(period) = periods::find_covering_date_for_update(&mut cx.tx, parsed.paid_on)
        .await
        .map_err(map_sqlx_busy)?
        && !period.status.accepts_edits()
    {
        return Err(payvy_err(PayvyErrorCode::PeriodClosed, "Period is closed"));
    }

    // Lock all referenced bills in ascending UUID order so concurrent payments
    // against overlapping bills serialize without deadlocks or over-application.
    let bill_ids: Vec<Uuid> = parsed.applications.iter().map(|a| a.bill_id).collect();
    let locked_bills = bills::get_many_for_update(&mut cx.tx, &bill_ids)
        .await
        .map_err(map_anyhow_busy)?;
    if locked_bills.len() != parsed.applications.len() {
        return Err(payvy_err(
            PayvyErrorCode::Conflict,
            "All applications must name bills in this entity",
        ));
    }

    let bill_by_id: HashMap<Uuid, &Bill> = locked_bills.iter().map(|b| (b.id, b)).collect();
    let app_pairs: Vec<(Uuid, Cents)> = parsed
        .applications
        .iter()
        .map(|a| (a.bill_id, a.amount_cents))
        .collect();

    let targets = vendor_payment_cmd::load_payable_bill_targets(cx, &bill_by_id, &app_pairs)
        .await
        .map_err(|err| match err {
            CommandError::Internal(e) => map_anyhow_busy(e),
            _ => payvy_err(
                PayvyErrorCode::Conflict,
                "All applications must name bills in this entity",
            ),
        })?;

    for target in &targets {
        let bill = bill_by_id[&target.bill_id];
        if !bill.currency.eq_ignore_ascii_case("USD")
            || vendor_payment_cmd::check_bill_payable_for_application(target, vendor.id).is_err()
        {
            return Err(payvy_err(
                PayvyErrorCode::Conflict,
                "Application exceeds the balance or names an ineligible bill",
            ));
        }
    }

    let evidence = json!({
        "source": EXTERNAL_SOURCE_PAYVY,
        "external_id": external_id,
    });

    // Record confirmed payment, apply to bills (no vendor email), and post the
    // clearing GL entry (`Dr AP / Cr payment clearing`) atomically through the
    // single existing vendor-payment path.
    let posted = vendor_payment_cmd::record_apply_and_post_in_tx(
        cx,
        vendor_payment_cmd::RecordApplyAndPostParams {
            contact_id: vendor.id,
            vendor_name: &vendor.name,
            paid_on: parsed.paid_on,
            amount_cents: parsed.amount_cents,
            currency: &parsed.currency,
            method: parsed.method,
            payment_reference: parsed.bank_reference.as_deref(),
            external_source: Some(EXTERNAL_SOURCE_PAYVY),
            external_id: Some(&external_id),
            applications: &app_pairs,
            locked_bills: &locked_bills,
            evidence: &evidence,
        },
    )
    .await
    .map_err(map_post_vendor_payment_error)?;

    payvy_store::attach_resource(&mut cx.tx, receipt.id, posted.id, Some(bank_acct.id), cx.now)
        .await
        .map_err(map_store_err)?;

    cx.emit(
        "payvy.vendor_payment_posted",
        Some(posted.id),
        json!({
            "external_id": external_id,
            "resource_id": posted.id,
            "bank_account_id": bank_acct.id,
            "journal_entry_id": posted.journal_entry_id,
        }),
    )
    .await?;

    Ok(json!({
        "created": true,
        "data": vendor_payment_result(&posted, &external_id),
    }))
}

// ── payvy.set_vendor_payment_bank_reference ───────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetBankReferenceInput {
    external_id: String,
    bank_reference: String,
}

async fn set_vendor_payment_bank_reference(
    cx: &mut Cx<'_>,
    input: SetBankReferenceInput,
) -> Result<Value, CommandError> {
    ensure_editor_access(cx).await?;
    let external_id = domain_payvy::validate_external_id(&input.external_id)
        .map_err(refusal_err)?
        .to_owned();

    let receipt = payvy_store::get_by_external_id_for_update(&mut cx.tx, PayvyReceiptKind::VendorPayment, &external_id)
        .await
        .map_err(map_store_err)?
        .ok_or(CommandError::NotFound("payvy_receipt"))?;

    let resource_id = receipt.resource_id.ok_or(CommandError::NotFound("vendor_payment"))?;
    let payment = vendor_payments::get_for_update(&mut cx.tx, resource_id)
        .await
        .map_err(map_anyhow_busy)?
        .ok_or(CommandError::NotFound("vendor_payment"))?;

    let validated_ref = domain_payvy::validate_bank_reference(&input.bank_reference).map_err(refusal_err)?;
    let (updated, changed) = apply_bank_reference_once(cx, payment, &validated_ref).await?;

    let event_kind = if changed {
        "payvy.vendor_payment_bank_reference_set"
    } else {
        "payvy.vendor_payment_bank_reference_replayed"
    };
    cx.emit(
        event_kind,
        Some(updated.id),
        json!({
            "external_id": external_id,
            "resource_id": updated.id,
            "bank_reference": validated_ref,
        }),
    )
    .await?;

    Ok(json!({
        "data": vendor_payment_result(&updated, &external_id),
    }))
}

// ── payvy.void_vendor_payment ─────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VoidVendorPaymentInput {
    external_id: Option<String>,
    vendor_payment_id: Option<Uuid>,
}

async fn void_vendor_payment(cx: &mut Cx<'_>, input: VoidVendorPaymentInput) -> Result<Value, CommandError> {
    ensure_editor_access(cx).await?;

    let receipt = match (input.external_id.as_deref(), input.vendor_payment_id) {
        (Some(raw_ext), None) => {
            let ext = domain_payvy::validate_external_id(raw_ext).map_err(refusal_err)?;
            payvy_store::get_by_external_id_for_update(&mut cx.tx, PayvyReceiptKind::VendorPayment, ext)
                .await
                .map_err(map_store_err)?
                .ok_or(CommandError::NotFound("payvy_receipt"))?
        }
        (None, Some(vp_id)) => {
            payvy_store::get_by_resource_id_for_update(&mut cx.tx, PayvyReceiptKind::VendorPayment, vp_id)
                .await
                .map_err(map_store_err)?
                .ok_or(CommandError::NotFound("payvy_receipt"))?
        }
        _ => {
            return Err(payvy_err(
                PayvyErrorCode::ValidationError,
                "Provide exactly one of external_id or vendor_payment_id",
            ));
        }
    };

    let resource_id = receipt.resource_id.ok_or(CommandError::NotFound("vendor_payment"))?;
    let payment = vendor_payments::get_for_update(&mut cx.tx, resource_id)
        .await
        .map_err(map_anyhow_busy)?
        .ok_or(CommandError::NotFound("vendor_payment"))?;

    if payment.status == VendorPaymentStatus::Void {
        cx.emit(
            "payvy.vendor_payment_void_replayed",
            Some(payment.id),
            json!({
                "external_id": receipt.external_id,
                "resource_id": payment.id,
            }),
        )
        .await?;
        return Ok(json!({
            "data": vendor_payment_result(&payment, &receipt.external_id),
        }));
    }

    if clearing::find_by_vendor_payment(&mut cx.tx, payment.id)
        .await
        .map_err(map_anyhow_busy)?
        .is_some()
    {
        return Err(payvy_err(
            PayvyErrorCode::Conflict,
            "Reconcile the bank clearing settlement before voiding this payment",
        ));
    }

    // Verify posted clearing journal exists before delegating to the single void path.
    let Some(je_id) = payment.journal_entry_id else {
        return Err(payvy_err(
            PayvyErrorCode::Conflict,
            "Missing posted journal; reconcile before voiding",
        ));
    };
    let je = journal::get_for_update(&mut cx.tx, je_id)
        .await
        .map_err(map_anyhow_busy)?
        .ok_or_else(|| {
            payvy_err(
                PayvyErrorCode::Conflict,
                "Missing posted journal; reconcile before voiding",
            )
        })?;
    if !matches!(je.status, EntryStatus::Posted | EntryStatus::Reversed) {
        return Err(payvy_err(PayvyErrorCode::Conflict, "Journal is not posted"));
    }

    let outcome = vendor_payment_cmd::void_vendor_payment_in_tx(
        cx,
        payment.id,
        PAYVY_END_REASON_PAYMENT_VOIDED,
        PAYVY_END_REASON_PAYMENT_VOIDED,
        None,
    )
    .await
    .map_err(map_void_vendor_payment_error)?;

    cx.emit(
        "payvy.vendor_payment_voided",
        Some(outcome.payment.id),
        json!({
            "external_id": receipt.external_id,
            "resource_id": outcome.payment.id,
            "journal_entry_id": outcome.payment.journal_entry_id,
            "reversal_entry_id": outcome.reversal_entry_id,
            "voided_application_count": outcome.voided_count,
        }),
    )
    .await?;

    Ok(json!({
        "data": vendor_payment_result(&outcome.payment, &receipt.external_id),
    }))
}

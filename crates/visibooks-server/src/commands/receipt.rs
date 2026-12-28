use std::collections::HashMap;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::attachment::{self, AllowedContentType, RecordType};
use visibooks_domain::bank_transaction::TransactionStatus;
use visibooks_domain::document_classifier::DocumentType;
use visibooks_domain::receipt::{
    self, DOWNLOAD_URL_TTL_SECS, HandoffDestination, HandoffStatus, MAX_RECEIPT_BASE64_LEN, ReceiptDocumentType,
    ReceiptError, ReceiptSource, ReceiptStatus, STATS_WINDOW_DAYS, StatusInput,
};
use visibooks_domain::receipt_coverage::DEFAULT_WINDOW_DAYS;
use visibooks_domain::receipt_match::{self, MatchReason, ReceiptMatchInput, TransactionMatchCandidate};
use visibooks_store::attachments::{self as store_attachments, NewAttachment};
use visibooks_store::events::ActorKind;
use visibooks_store::receipt_coverage as store_receipt_coverage;
use visibooks_store::receipts::{
    self, NewBillReviewHandoff, NewReceiptDocument, ReceiptBillReviewHandoffRow, ReceiptDocumentRow, ReceiptListFilter,
    UpdateReceiptDocument,
};
use visibooks_store::{bank_transactions, contacts, new_id};

use super::{CommandError, Cx, parse};
use crate::Actor;
use crate::receipt_extraction_worker::{self, DEFAULT_EXTRACTION_BATCH_LIMIT};
use crate::storage::SignedDownloadRequest;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "receipt.list" => list(cx, parse(input)?).await,
        "receipt.get" => get(cx, parse(input)?).await,
        "receipt.upload" => upload(cx, parse(input)?).await,
        "receipt.update" => update(cx, parse(input)?).await,
        "receipt.delete" => delete(cx, parse(input)?).await,
        "receipt.attach" => attach(cx, parse(input)?).await,
        "receipt.route_to_bill_review" => route_to_bill_review(cx, parse(input)?).await,
        "receipt.list_handoffs" => list_handoffs(cx, parse(input)?).await,
        "receipt.reextract" => reextract(cx, parse(input)?).await,
        "receipt.process_extractions" => process_extractions(cx, parse(input)?).await,
        "receipt.match_candidates" => match_candidates(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

fn deserialize_patch<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

fn actor_identity(actor: &Actor) -> (Option<ActorKind>, Option<Uuid>) {
    match actor {
        Actor::Person { person_id } => (Some(ActorKind::Person), Some(*person_id)),
        Actor::Agent { key_id, .. } => (Some(ActorKind::Agent), Some(*key_id)),
        Actor::System => (Some(ActorKind::System), None),
    }
}

fn uploaded_by(actor: &Actor) -> Option<Uuid> {
    match actor {
        Actor::Person { person_id } => Some(*person_id),
        Actor::Agent { .. } | Actor::System => None,
    }
}

fn rule_err(err: ReceiptError) -> CommandError {
    match err {
        ReceiptError::InvalidFilename
        | ReceiptError::MerchantNameTooLong
        | ReceiptError::InvalidCurrency
        | ReceiptError::InvalidCardLast4 => CommandError::Invalid(err.to_string()),
        other => CommandError::refused(other.code(), other.to_string()),
    }
}

#[derive(Serialize)]
struct SerializedReceipt {
    id: Uuid,
    source_type: ReceiptSource,
    status: ReceiptStatus,
    document_type: ReceiptDocumentType,
    filename: String,
    content_type: AllowedContentType,
    file_size_bytes: i64,
    sha256: String,
    extracted_merchant_name: Option<String>,
    extracted_transaction_date: Option<NaiveDate>,
    extracted_total_cents: Option<i64>,
    extracted_tax_cents: Option<i64>,
    extracted_currency: String,
    extracted_card_last4: Option<String>,
    extraction_method: Option<String>,
    extraction_error: Option<String>,
    possible_duplicate_receipt_document_id: Option<Value>,
    possible_duplicate_match_reason: Option<String>,
    contact_id: Option<Uuid>,
    imported_transaction_id: Option<Uuid>,
    attached_at: Option<DateTime<Utc>>,
    uploaded_by: Option<Uuid>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

#[derive(Serialize)]
struct SerializedReceiptDetail {
    #[serde(flatten)]
    base: SerializedReceipt,
    page_count: Option<i32>,
    extraction_result: Value,
    extraction_version: i32,
    extraction_success: Option<bool>,
    extraction_duration_ms: Option<i32>,
    missing_required_fields: Value,
    email_from: Option<String>,
    email_subject: Option<String>,
    email_received_at: Option<DateTime<Utc>>,
    generated_from: Option<String>,
    classification_signals: Value,
    email_headers: Value,
    dropped_attachments: Value,
    archived_at: Option<DateTime<Utc>>,
}

#[derive(Serialize)]
struct SerializedHandoff {
    id: Uuid,
    receipt_document_id: Option<Uuid>,
    destination: HandoffDestination,
    status: HandoffStatus,
    source_type: ReceiptSource,
    document_type: DocumentType,
    sha256: String,
    filename: String,
    content_type: AllowedContentType,
    file_size_bytes: i64,
    email_from: Option<String>,
    email_subject: Option<String>,
    email_received_at: Option<DateTime<Utc>>,
    generated_from: Option<String>,
    email_headers: Value,
    dropped_attachments: Value,
    classification_signals: Value,
    handed_off_by_kind: Option<ActorKind>,
    handed_off_by_id: Option<Uuid>,
    external_reference: Option<String>,
    handed_off_at: DateTime<Utc>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

fn serialize_document(row: &ReceiptDocumentRow) -> SerializedReceipt {
    let (dup_id, dup_reason) = receipt::possible_duplicate_summary(&row.extraction_result);
    SerializedReceipt {
        id: row.id,
        source_type: row.source_type,
        status: row.status,
        document_type: row.document_type,
        filename: row.filename.clone(),
        content_type: row.content_type,
        file_size_bytes: row.file_size_bytes,
        sha256: row.sha256.clone(),
        extracted_merchant_name: row.extracted_merchant_name.clone(),
        extracted_transaction_date: row.extracted_transaction_date,
        extracted_total_cents: row.extracted_total_cents,
        extracted_tax_cents: row.extracted_tax_cents,
        extracted_currency: row.extracted_currency.clone(),
        extracted_card_last4: row.extracted_card_last4.clone(),
        extraction_method: row.extraction_method.clone(),
        extraction_error: row.extraction_error.clone(),
        possible_duplicate_receipt_document_id: dup_id,
        possible_duplicate_match_reason: dup_reason,
        contact_id: row.contact_id,
        imported_transaction_id: row.imported_transaction_id,
        attached_at: row.attached_at,
        uploaded_by: row.uploaded_by,
        created_at: row.created_at,
        updated_at: row.updated_at,
    }
}

fn serialize_document_detail(row: ReceiptDocumentRow) -> SerializedReceiptDetail {
    let base = serialize_document(&row);
    SerializedReceiptDetail {
        base,
        page_count: row.page_count,
        extraction_result: row.extraction_result,
        extraction_version: row.extraction_version,
        extraction_success: row.extraction_success,
        extraction_duration_ms: row.extraction_duration_ms,
        missing_required_fields: row.missing_required_fields,
        email_from: row.email_from,
        email_subject: row.email_subject,
        email_received_at: row.email_received_at,
        generated_from: row.generated_from,
        classification_signals: row.classification_signals,
        email_headers: row.email_headers,
        dropped_attachments: row.dropped_attachments,
        archived_at: row.archived_at,
    }
}

fn serialize_handoff(row: ReceiptBillReviewHandoffRow) -> SerializedHandoff {
    SerializedHandoff {
        id: row.id,
        receipt_document_id: row.receipt_document_id,
        destination: row.destination,
        status: row.status,
        source_type: row.source_type,
        document_type: row.document_type,
        sha256: row.sha256,
        filename: row.filename,
        content_type: row.content_type,
        file_size_bytes: row.file_size_bytes,
        email_from: row.email_from,
        email_subject: row.email_subject,
        email_received_at: row.email_received_at,
        generated_from: row.generated_from,
        email_headers: row.email_headers,
        dropped_attachments: row.dropped_attachments,
        classification_signals: row.classification_signals,
        handed_off_by_kind: row.handed_off_by_kind,
        handed_off_by_id: row.handed_off_by_id,
        external_reference: row.external_reference,
        handed_off_at: row.handed_off_at,
        created_at: row.created_at,
        updated_at: row.updated_at,
    }
}

async fn signed_download_url(cx: &Cx<'_>, row: &ReceiptDocumentRow) -> Result<(String, DateTime<Utc>), CommandError> {
    let url = cx
        .blobs
        .signed_download_url(SignedDownloadRequest {
            key: &row.blob_key,
            filename: &row.filename,
            content_type: row.content_type.as_str(),
            now: cx.now,
            expires_in: Duration::from_secs(DOWNLOAD_URL_TTL_SECS),
        })
        .await
        .map_err(|e| CommandError::Internal(e.into()))?;
    let expires_at = cx.now + chrono::Duration::seconds(DOWNLOAD_URL_TTL_SECS as i64);
    Ok((url, expires_at))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    status: Option<ReceiptStatus>,
    document_type: Option<ReceiptDocumentType>,
}

async fn list(cx: &mut Cx<'_>, input: ListInput) -> Result<Value, CommandError> {
    let docs = receipts::list(
        &mut cx.tx,
        ReceiptListFilter {
            status: input.status,
            document_type: input.document_type,
        },
    )
    .await?;

    let cutoff = cx.now - chrono::Duration::days(STATS_WINDOW_DAYS);
    let stats = receipts::stats_since(&mut cx.tx, cutoff).await?;
    let coverage = store_receipt_coverage::evaluate_for_company(
        &mut cx.tx,
        cx.company_id,
        cx.now.date_naive(),
        DEFAULT_WINDOW_DAYS,
    )
    .await?
    .summary;

    let serialized: Vec<SerializedReceipt> = docs.iter().map(serialize_document).collect();

    Ok(json!({
        "receipt_documents": serialized,
        "stats": {
            "total": stats.total,
            "ready": stats.ready,
            "needs_review": stats.needs_review,
            "error": stats.error,
            "attached": stats.attached,
            "unknown": stats.unknown,
            "coverage": coverage,
        }
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetInput {
    id: Uuid,
}

async fn get(cx: &mut Cx<'_>, input: GetInput) -> Result<Value, CommandError> {
    let row = receipts::get(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("receipt_document"))?;
    let (document_url, expires_at) = signed_download_url(cx, &row).await?;
    Ok(json!({
        "receipt_document": serialize_document_detail(row),
        "document_url": document_url,
        "document_url_expires_at": expires_at,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UploadInput {
    filename: String,
    content_type: Option<String>,
    content_base64: String,
}

async fn upload(cx: &mut Cx<'_>, input: UploadInput) -> Result<Value, CommandError> {
    let filename = receipt::validate_filename(&input.filename).map_err(rule_err)?;

    // Check optional declared content type before checking payload size so
    // disallowed MIME types always return the Rails "File type not allowed" message.
    if let Some(ref ct) = input.content_type
        && AllowedContentType::parse(ct.trim()).is_none()
    {
        return Err(CommandError::refused("unsupported_file_type", "File type not allowed"));
    }

    if input.content_base64.len() > MAX_RECEIPT_BASE64_LEN {
        return Err(CommandError::refused("file_too_large", "File must be under 20 MB"));
    }
    let bytes = BASE64_STANDARD
        .decode(&input.content_base64)
        .map_err(|_| CommandError::Invalid("content_base64 is not valid standard base64".into()))?;
    let content_type = receipt::validate_upload(input.content_type.as_deref(), &bytes).map_err(rule_err)?;

    let sha256 = hex::encode(Sha256::digest(&bytes));
    if let Some(existing) = receipts::find_by_sha256(&mut cx.tx, &sha256).await? {
        let (document_url, expires_at) = signed_download_url(cx, &existing).await?;
        cx.emit(
            "receipt.upload_deduplicated",
            Some(existing.id),
            json!({
                "sha256": existing.sha256,
                "filename": filename,
                "existing": true,
            }),
        )
        .await?;
        return Ok(json!({
            "receipt_document": serialize_document(&existing),
            "document_url": document_url,
            "document_url_expires_at": expires_at,
            "existing": true,
        }));
    }

    let id = new_id();
    let blob_key = receipt::blob_key(cx.company_id, &sha256, content_type);
    let file_size_bytes = i64::try_from(bytes.len()).map_err(|_| CommandError::Invalid("file size overflow".into()))?;
    let had_handoff_blob = receipts::count_handoffs_by_blob_key(&mut cx.tx, &blob_key).await? > 0;

    let row = receipts::create(
        &mut cx.tx,
        cx.company_id,
        NewReceiptDocument {
            id,
            source_type: ReceiptSource::Upload,
            status: ReceiptStatus::Received,
            document_type: ReceiptDocumentType::Receipt,
            blob_key: &blob_key,
            sha256: &sha256,
            filename: &filename,
            content_type,
            file_size_bytes,
            email_from: None,
            email_subject: None,
            email_received_at: None,
            generated_from: None,
            classification_signals: json!({
                "method": "manual_upload",
                "signals": ["manual_receipt_upload"],
            }),
            email_headers: json!({}),
            dropped_attachments: json!([]),
            extracted_merchant_name: None,
            extracted_transaction_date: None,
            extracted_total_cents: None,
            extracted_tax_cents: None,
            extracted_currency: "USD",
            extracted_card_last4: None,
            extraction_result: json!({}),
            extraction_method: None,
            extraction_version: 1,
            extraction_success: None,
            extraction_error: None,
            extraction_duration_ms: None,
            page_count: None,
            missing_required_fields: json!([]),
            contact_id: None,
            imported_transaction_id: None,
            attached_at: None,
            uploaded_by: uploaded_by(cx.actor),
            archived_at: None,
        },
        cx.now,
    )
    .await?;

    let job = receipts::enqueue_extraction_job(&mut cx.tx, cx.company_id, row.id, None, cx.now).await?;

    cx.emit(
        "receipt.uploaded",
        Some(row.id),
        json!({
            "source_type": row.source_type,
            "status": row.status,
            "document_type": row.document_type,
            "filename": row.filename,
            "content_type": row.content_type,
            "file_size_bytes": row.file_size_bytes,
            "sha256": row.sha256,
            "extraction_job_id": job.id,
        }),
    )
    .await?;

    if !cx.preview {
        cx.blobs
            .put(&row.blob_key, &bytes, row.content_type.as_str())
            .await
            .map_err(|e| CommandError::Internal(e.into()))?;
        if !had_handoff_blob {
            cx.defer_blob_delete_on_rollback(row.blob_key.clone());
        }
    }

    let (document_url, expires_at) = signed_download_url(cx, &row).await?;
    Ok(json!({
        "receipt_document": serialize_document(&row),
        "document_url": document_url,
        "document_url_expires_at": expires_at,
        "existing": false,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateInput {
    id: Uuid,
    document_type: Option<ReceiptDocumentType>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    extracted_merchant_name: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    extracted_transaction_date: Option<Option<NaiveDate>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    extracted_total_cents: Option<Option<i64>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    extracted_tax_cents: Option<Option<i64>>,
    extracted_currency: Option<String>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    extracted_card_last4: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    contact_id: Option<Option<Uuid>>,
}

async fn update(cx: &mut Cx<'_>, input: UpdateInput) -> Result<Value, CommandError> {
    let existing = receipts::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("receipt_document"))?;

    let next_doc_type = input.document_type.unwrap_or(existing.document_type);
    let next_merchant = match input.extracted_merchant_name {
        Some(raw) => receipt::validate_merchant_name(raw.as_deref()).map_err(rule_err)?,
        None => existing.extracted_merchant_name.clone(),
    };
    let next_date = match input.extracted_transaction_date {
        Some(v) => v,
        None => existing.extracted_transaction_date,
    };
    let next_total = match input.extracted_total_cents {
        Some(v) => v,
        None => existing.extracted_total_cents,
    };
    let next_tax = match input.extracted_tax_cents {
        Some(v) => v,
        None => existing.extracted_tax_cents,
    };
    let next_currency = match input.extracted_currency {
        Some(ref raw) => receipt::validate_currency(raw).map_err(rule_err)?,
        None => existing.extracted_currency.clone(),
    };
    let next_card_last4 = match input.extracted_card_last4 {
        Some(raw) => receipt::validate_card_last4(raw.as_deref()).map_err(rule_err)?,
        None => existing.extracted_card_last4.clone(),
    };
    let next_contact_id = match input.contact_id {
        Some(Some(cid)) => {
            if contacts::get_by_id(&mut cx.tx, cid).await?.is_none() {
                return Err(CommandError::NotFound("contact"));
            }
            Some(cid)
        }
        Some(None) => None,
        None => existing.contact_id,
    };

    let next_status = receipt::compute_status(StatusInput {
        imported_transaction_id: existing.imported_transaction_id,
        document_type: next_doc_type,
        extraction_success: existing.extraction_success,
        extracted_total_cents: next_total,
        extracted_merchant_name: next_merchant.as_deref(),
        extracted_transaction_date: next_date,
    });

    let changed = next_doc_type != existing.document_type
        || next_merchant != existing.extracted_merchant_name
        || next_date != existing.extracted_transaction_date
        || next_total != existing.extracted_total_cents
        || next_tax != existing.extracted_tax_cents
        || next_currency != existing.extracted_currency
        || next_card_last4 != existing.extracted_card_last4
        || next_contact_id != existing.contact_id
        || next_status != existing.status;

    if !changed {
        return Err(CommandError::NoChange("receipt.update"));
    }

    let updated = receipts::update(
        &mut cx.tx,
        existing.id,
        UpdateReceiptDocument {
            status: next_status,
            document_type: next_doc_type,
            extracted_merchant_name: next_merchant.as_deref(),
            extracted_transaction_date: next_date,
            extracted_total_cents: next_total,
            extracted_tax_cents: next_tax,
            extracted_currency: &next_currency,
            extracted_card_last4: next_card_last4.as_deref(),
            contact_id: next_contact_id,
        },
        cx.now,
    )
    .await?
    .ok_or(CommandError::NotFound("receipt_document"))?;

    let updated = receipts::refresh_possible_duplicate(&mut cx.tx, updated, cx.now).await?;
    let (dup_id, _) = receipt::possible_duplicate_summary(&updated.extraction_result);

    cx.emit(
        "receipt.updated",
        Some(updated.id),
        json!({
            "previous_status": existing.status,
            "status": updated.status,
            "document_type": updated.document_type,
            "extracted_merchant_name": updated.extracted_merchant_name,
            "extracted_transaction_date": updated.extracted_transaction_date,
            "extracted_total_cents": updated.extracted_total_cents,
            "extracted_tax_cents": updated.extracted_tax_cents,
            "extracted_currency": updated.extracted_currency,
            "extracted_card_last4": updated.extracted_card_last4,
            "contact_id": updated.contact_id,
            "possible_duplicate_receipt_document_id": dup_id,
        }),
    )
    .await?;

    Ok(json!({ "receipt_document": serialize_document_detail(updated) }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteInput {
    id: Uuid,
}

async fn delete(cx: &mut Cx<'_>, input: DeleteInput) -> Result<Value, CommandError> {
    let row = receipts::delete(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("receipt_document"))?;
    let remaining_handoffs = receipts::count_handoffs_by_blob_key(&mut cx.tx, &row.blob_key).await?;

    cx.emit(
        "receipt.deleted",
        Some(row.id),
        json!({
            "source_type": row.source_type,
            "status": row.status,
            "document_type": row.document_type,
            "filename": row.filename,
            "content_type": row.content_type,
            "file_size_bytes": row.file_size_bytes,
            "sha256": row.sha256,
            "imported_transaction_id": row.imported_transaction_id,
        }),
    )
    .await?;

    if remaining_handoffs == 0 {
        cx.defer_blob_delete_after_commit(row.blob_key);
    }

    Ok(json!({ "deleted": true, "id": row.id }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AttachInput {
    id: Uuid,
    imported_transaction_id: Uuid,
}

async fn attach(cx: &mut Cx<'_>, input: AttachInput) -> Result<Value, CommandError> {
    let doc = receipts::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("receipt_document"))?;

    let txn = bank_transactions::get(&mut cx.tx, input.imported_transaction_id)
        .await?
        .ok_or(CommandError::NotFound("imported_transaction"))?;

    // A receipt backs one transaction. Re-attaching to the same row is idempotent; moving it to a
    // different row would leave the file on the first transaction with no receipt pointing at it.
    if let Some(current) = doc.imported_transaction_id
        && current != txn.id
    {
        return Err(CommandError::refused(
            "receipt_already_attached",
            format!("receipt is already attached to transaction {current}"),
        ));
    }

    let existing_attachment =
        store_attachments::find_by_record_and_sha256(&mut cx.tx, RecordType::ImportedTransaction, txn.id, &doc.sha256)
            .await?;

    let (attachment_id, reused_attachment) = match existing_attachment {
        Some(existing) => (existing.id, true),
        None => {
            let bytes = cx
                .blobs
                .get(&doc.blob_key)
                .await
                .map_err(|e| CommandError::Internal(e.into()))?
                .ok_or_else(|| {
                    CommandError::refused("receipt_blob_missing", "receipt file is missing from blob storage")
                })?;

            let att_id = new_id();
            let att_blob_key = attachment::blob_key(
                cx.company_id,
                RecordType::ImportedTransaction,
                txn.id,
                att_id,
                doc.content_type,
            );

            let created = store_attachments::create(
                &mut cx.tx,
                cx.company_id,
                NewAttachment {
                    id: att_id,
                    record_type: RecordType::ImportedTransaction,
                    record_id: txn.id,
                    filename: &doc.filename,
                    content_type: doc.content_type,
                    file_size_bytes: doc.file_size_bytes,
                    sha256: &doc.sha256,
                    blob_key: &att_blob_key,
                    uploaded_by: uploaded_by(cx.actor),
                },
                cx.now,
            )
            .await?;

            if !cx.preview {
                cx.blobs
                    .put(&created.blob_key, &bytes, created.content_type.as_str())
                    .await
                    .map_err(|e| CommandError::Internal(e.into()))?;
                cx.defer_blob_delete_on_rollback(created.blob_key.clone());
            }

            (created.id, false)
        }
    };

    let updated = receipts::mark_attached(&mut cx.tx, doc.id, txn.id, cx.now, cx.now)
        .await?
        .ok_or(CommandError::NotFound("receipt_document"))?;

    cx.emit(
        "receipt.attached",
        Some(updated.id),
        json!({
            "imported_transaction_id": txn.id,
            "attachment_id": attachment_id,
            "reused_attachment": reused_attachment,
            "sha256": updated.sha256,
        }),
    )
    .await?;

    Ok(json!({
        "receipt_document": serialize_document_detail(updated),
        "attachment_id": attachment_id,
        "imported_transaction_id": txn.id,
        "reused_attachment": reused_attachment,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RouteToBillReviewInput {
    id: Uuid,
}

async fn route_to_bill_review(cx: &mut Cx<'_>, input: RouteToBillReviewInput) -> Result<Value, CommandError> {
    let doc = receipts::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("receipt_document"))?;

    receipt::check_can_route_to_bill_review(doc.imported_transaction_id, doc.status, doc.content_type)
        .map_err(rule_err)?;

    let (handoff, existing) = match receipts::find_handoff_by_sha256(&mut cx.tx, &doc.sha256).await? {
        Some(found) => (found, true),
        None => {
            let (actor_kind, actor_id) = actor_identity(cx.actor);
            let created = receipts::create_handoff(
                &mut cx.tx,
                cx.company_id,
                NewBillReviewHandoff {
                    id: new_id(),
                    receipt_document_id: Some(doc.id),
                    destination: HandoffDestination::Payvy,
                    status: HandoffStatus::Pending,
                    source_type: doc.source_type,
                    document_type: match doc.document_type {
                        ReceiptDocumentType::Receipt => DocumentType::Receipt,
                        ReceiptDocumentType::Unknown => DocumentType::Unknown,
                    },
                    blob_key: &doc.blob_key,
                    sha256: &doc.sha256,
                    filename: &doc.filename,
                    content_type: doc.content_type,
                    file_size_bytes: doc.file_size_bytes,
                    email_from: doc.email_from.as_deref(),
                    email_subject: doc.email_subject.as_deref(),
                    email_received_at: doc.email_received_at,
                    generated_from: doc.generated_from.as_deref(),
                    email_headers: doc.email_headers.clone(),
                    dropped_attachments: doc.dropped_attachments.clone(),
                    classification_signals: doc.classification_signals.clone(),
                    handed_off_by_kind: actor_kind,
                    handed_off_by_id: actor_id,
                    external_reference: None,
                },
                cx.now,
            )
            .await?;
            (created, false)
        }
    };

    // Never remove the receipt before the hand-off row is persisted in the same
    // transaction. The blob is retained because `handoff.blob_key` owns it for
    // Payvy delivery.
    receipts::delete(&mut cx.tx, doc.id)
        .await?
        .ok_or(CommandError::NotFound("receipt_document"))?;

    // SEAM(#130): dispatch outbound hand-off delivery to Payvy once the Payvy
    // bill-review boundary decision (#130) is finalized.

    cx.emit(
        "receipt.routed_to_bill_review",
        Some(handoff.id),
        json!({
            "receipt_document_id": doc.id,
            "handoff_id": handoff.id,
            "destination": handoff.destination,
            "status": handoff.status,
            "existing": existing,
            "sha256": handoff.sha256,
            "filename": handoff.filename,
        }),
    )
    .await?;

    let handoff_id = handoff.id;
    let destination = handoff.destination;
    Ok(json!({
        "handoff": serialize_handoff(handoff),
        "handoff_id": handoff_id,
        "receipt_document_id": doc.id,
        "destination": destination,
        "existing": existing,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListHandoffsInput {}

async fn list_handoffs(cx: &mut Cx<'_>, _input: ListHandoffsInput) -> Result<Value, CommandError> {
    let rows = receipts::list_handoffs(&mut cx.tx).await?;
    let serialized: Vec<SerializedHandoff> = rows.into_iter().map(serialize_handoff).collect();
    Ok(json!({ "handoffs": serialized }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReextractInput {
    id: Uuid,
}

async fn reextract(cx: &mut Cx<'_>, input: ReextractInput) -> Result<Value, CommandError> {
    let doc = receipts::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("receipt_document"))?;

    let job = receipts::enqueue_extraction_job(&mut cx.tx, cx.company_id, doc.id, None, cx.now).await?;

    cx.emit(
        "receipt.reextract_queued",
        Some(doc.id),
        json!({
            "receipt_document_id": doc.id,
            "job_id": job.id,
            "status": doc.status,
        }),
    )
    .await?;

    Ok(json!({
        "ok": true,
        "receipt_document_id": doc.id,
        "job_id": job.id,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProcessExtractionsInput {
    limit: Option<i64>,
}

async fn process_extractions(cx: &mut Cx<'_>, input: ProcessExtractionsInput) -> Result<Value, CommandError> {
    let limit = input.limit.unwrap_or(DEFAULT_EXTRACTION_BATCH_LIMIT);
    if !(1..=200).contains(&limit) {
        return Err(CommandError::Invalid("limit must be between 1 and 200".into()));
    }

    if cx.preview {
        let due = receipts::list_due_extraction_job_ids_for_company(&mut cx.tx, cx.now, limit).await?;
        cx.emit(
            "receipt.extractions_processed",
            None,
            json!({
                "examined": due.len(),
                "completed": 0,
                "retried": 0,
                "skipped": 0,
                "failed": 0,
                "already_handled": 0,
            }),
        )
        .await?;
        return Ok(json!({
            "examined": due.len(),
            "completed": 0,
            "retried": 0,
            "skipped": 0,
            "failed": 0,
            "already_handled": 0,
        }));
    }

    let report = receipt_extraction_worker::process_due_extractions_for_company(
        cx.store,
        cx.blobs,
        cx.receipt_pdf_text,
        cx.receipt_ocr,
        cx.receipt_image_preprocessor,
        cx.company_id,
        cx.now,
        limit,
    )
    .await?;

    cx.emit(
        "receipt.extractions_processed",
        None,
        json!({
            "examined": report.examined,
            "completed": report.completed,
            "retried": report.retried,
            "skipped": report.skipped,
            "failed": report.failed,
            "already_handled": report.already_handled,
        }),
    )
    .await?;

    serde_json::to_value(report).map_err(|e| CommandError::Internal(e.into()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MatchCandidatesInput {
    id: Uuid,
}

#[derive(Serialize)]
struct SerializedMatchCandidate {
    transaction_id: Uuid,
    posted_on: NaiveDate,
    description: Option<String>,
    memo: Option<String>,
    amount_minor: Cents,
    currency: String,
    status: TransactionStatus,
    feed_account_name: String,
    contact_name: Option<String>,
    attachment_count: i64,
    confidence: f64,
    reasons: Vec<MatchReason>,
}

async fn match_candidates(cx: &mut Cx<'_>, input: MatchCandidatesInput) -> Result<Value, CommandError> {
    let doc = receipts::get(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("receipt_document"))?;

    let date_range = doc.extracted_transaction_date.map(receipt_match::match_date_bounds);
    let amount_range = doc
        .extracted_total_cents
        .map(Cents)
        .map(receipt_match::match_amount_bounds);

    let rows = bank_transactions::list_receipt_match_candidates(&mut cx.tx, date_range, amount_range).await?;

    let receipt_input = ReceiptMatchInput {
        merchant_name: doc.extracted_merchant_name.as_deref(),
        total: doc.extracted_total_cents.map(Cents),
        transaction_date: doc.extracted_transaction_date,
        card_last4: doc.extracted_card_last4.as_deref(),
    };

    let domain_candidates: Vec<TransactionMatchCandidate> = rows
        .iter()
        .map(|r| TransactionMatchCandidate {
            transaction_id: r.id,
            posted_on: r.posted_on,
            amount: r.amount_cents,
            status: r.status,
            description: r.description.clone(),
            memo: r.memo.clone(),
            contact_name: r.contact_name.clone(),
        })
        .collect();

    let ranked = receipt_match::rank_transaction_matches(&receipt_input, &domain_candidates);
    let top_ids: Vec<Uuid> = ranked.iter().map(|c| c.transaction_id).collect();
    let attachment_counts =
        store_attachments::counts_for_records(&mut cx.tx, RecordType::ImportedTransaction, &top_ids).await?;

    let by_id: HashMap<Uuid, _> = rows.into_iter().map(|r| (r.id, r)).collect();
    let mut serialized = Vec::with_capacity(ranked.len());
    for scored in ranked {
        if let Some(txn) = by_id.get(&scored.transaction_id) {
            serialized.push(SerializedMatchCandidate {
                transaction_id: txn.id,
                posted_on: txn.posted_on,
                description: txn.description.clone(),
                memo: txn.memo.clone(),
                amount_minor: txn.amount_cents,
                currency: txn.currency.clone(),
                status: txn.status,
                feed_account_name: txn.feed_account_name.clone(),
                contact_name: txn.contact_name.clone(),
                attachment_count: attachment_counts.get(&txn.id).copied().unwrap_or(0),
                confidence: scored.confidence(),
                reasons: scored.reasons,
            });
        }
    }

    Ok(json!({
        "receipt_document_id": doc.id,
        "candidates": serialized,
    }))
}

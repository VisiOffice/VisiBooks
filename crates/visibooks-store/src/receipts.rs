//! Receipt document and bill-review hand-off storage. Every query runs inside a
//! company-scoped [`Tx`] protected by forced row-level security.

use chrono::{DateTime, NaiveDate, Utc};
use serde::Serialize;
use serde_json::Value;
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::attachment::AllowedContentType;
use visibooks_domain::document_classifier::DocumentType;
use visibooks_domain::receipt::{HandoffDestination, HandoffStatus, ReceiptDocumentType, ReceiptSource, ReceiptStatus};

use crate::Tx;
use crate::events::ActorKind;

const RECEIPT_COLS: &str = "id, source_type, status, document_type, blob_key, sha256, \
     filename, content_type, file_size_bytes, email_from, email_subject, email_received_at, \
     generated_from, classification_signals, email_headers, dropped_attachments, \
     extracted_merchant_name, extracted_transaction_date, \
     extracted_total_cents, extracted_tax_cents, extracted_currency, extracted_card_last4, \
     extraction_result, extraction_method, extraction_version, extraction_success, extraction_error, \
     extraction_duration_ms, page_count, missing_required_fields, contact_id, \
     imported_transaction_id, attached_at, uploaded_by, archived_at, created_at, updated_at";

const HANDOFF_COLS: &str = "id, receipt_document_id, destination, status, source_type, \
     document_type, blob_key, sha256, filename, content_type, file_size_bytes, \
     email_from, email_subject, email_received_at, generated_from, email_headers, \
     dropped_attachments, classification_signals, handed_off_by_kind, handed_off_by_id, \
     external_reference, handed_off_at, created_at, updated_at";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiptDocumentRow {
    pub id: Uuid,
    pub source_type: ReceiptSource,
    pub status: ReceiptStatus,
    pub document_type: ReceiptDocumentType,
    pub blob_key: String,
    pub sha256: String,
    pub filename: String,
    pub content_type: AllowedContentType,
    pub file_size_bytes: i64,
    pub email_from: Option<String>,
    pub email_subject: Option<String>,
    pub email_received_at: Option<DateTime<Utc>>,
    pub generated_from: Option<String>,
    pub classification_signals: Value,
    pub email_headers: Value,
    pub dropped_attachments: Value,
    pub extracted_merchant_name: Option<String>,
    pub extracted_transaction_date: Option<NaiveDate>,
    pub extracted_total_cents: Option<i64>,
    pub extracted_tax_cents: Option<i64>,
    pub extracted_currency: String,
    pub extracted_card_last4: Option<String>,
    pub extraction_result: Value,
    pub extraction_method: Option<String>,
    pub extraction_version: i32,
    pub extraction_success: Option<bool>,
    pub extraction_error: Option<String>,
    pub extraction_duration_ms: Option<i32>,
    pub page_count: Option<i32>,
    pub missing_required_fields: Value,
    pub contact_id: Option<Uuid>,
    pub imported_transaction_id: Option<Uuid>,
    pub attached_at: Option<DateTime<Utc>>,
    pub uploaded_by: Option<Uuid>,
    pub archived_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiptBillReviewHandoffRow {
    pub id: Uuid,
    pub receipt_document_id: Option<Uuid>,
    pub destination: HandoffDestination,
    pub status: HandoffStatus,
    pub source_type: ReceiptSource,
    pub document_type: DocumentType,
    pub blob_key: String,
    pub sha256: String,
    pub filename: String,
    pub content_type: AllowedContentType,
    pub file_size_bytes: i64,
    pub email_from: Option<String>,
    pub email_subject: Option<String>,
    pub email_received_at: Option<DateTime<Utc>>,
    pub generated_from: Option<String>,
    pub email_headers: Value,
    pub dropped_attachments: Value,
    pub classification_signals: Value,
    pub handed_off_by_kind: Option<ActorKind>,
    pub handed_off_by_id: Option<Uuid>,
    pub external_reference: Option<String>,
    pub handed_off_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct ReceiptStats {
    pub total: i64,
    pub ready: i64,
    pub needs_review: i64,
    pub error: i64,
    pub attached: i64,
    pub unknown: i64,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct ReceiptListFilter {
    pub status: Option<ReceiptStatus>,
    pub document_type: Option<ReceiptDocumentType>,
}

pub struct NewReceiptDocument<'a> {
    pub id: Uuid,
    pub source_type: ReceiptSource,
    pub status: ReceiptStatus,
    pub document_type: ReceiptDocumentType,
    pub blob_key: &'a str,
    pub sha256: &'a str,
    pub filename: &'a str,
    pub content_type: AllowedContentType,
    pub file_size_bytes: i64,
    pub email_from: Option<&'a str>,
    pub email_subject: Option<&'a str>,
    pub email_received_at: Option<DateTime<Utc>>,
    pub generated_from: Option<&'a str>,
    pub classification_signals: Value,
    pub email_headers: Value,
    pub dropped_attachments: Value,
    pub extracted_merchant_name: Option<&'a str>,
    pub extracted_transaction_date: Option<NaiveDate>,
    pub extracted_total_cents: Option<i64>,
    pub extracted_tax_cents: Option<i64>,
    pub extracted_currency: &'a str,
    pub extracted_card_last4: Option<&'a str>,
    pub extraction_result: Value,
    pub extraction_method: Option<&'a str>,
    pub extraction_version: i32,
    pub extraction_success: Option<bool>,
    pub extraction_error: Option<&'a str>,
    pub extraction_duration_ms: Option<i32>,
    pub page_count: Option<i32>,
    pub missing_required_fields: Value,
    pub contact_id: Option<Uuid>,
    pub imported_transaction_id: Option<Uuid>,
    pub attached_at: Option<DateTime<Utc>>,
    pub uploaded_by: Option<Uuid>,
    pub archived_at: Option<DateTime<Utc>>,
}

pub struct UpdateReceiptDocument<'a> {
    pub status: ReceiptStatus,
    pub document_type: ReceiptDocumentType,
    pub extracted_merchant_name: Option<&'a str>,
    pub extracted_transaction_date: Option<NaiveDate>,
    pub extracted_total_cents: Option<i64>,
    pub extracted_tax_cents: Option<i64>,
    pub extracted_currency: &'a str,
    pub extracted_card_last4: Option<&'a str>,
    pub contact_id: Option<Uuid>,
}

pub struct NewBillReviewHandoff<'a> {
    pub id: Uuid,
    pub receipt_document_id: Option<Uuid>,
    pub destination: HandoffDestination,
    pub status: HandoffStatus,
    pub source_type: ReceiptSource,
    pub document_type: DocumentType,
    pub blob_key: &'a str,
    pub sha256: &'a str,
    pub filename: &'a str,
    pub content_type: AllowedContentType,
    pub file_size_bytes: i64,
    pub email_from: Option<&'a str>,
    pub email_subject: Option<&'a str>,
    pub email_received_at: Option<DateTime<Utc>>,
    pub generated_from: Option<&'a str>,
    pub email_headers: Value,
    pub dropped_attachments: Value,
    pub classification_signals: Value,
    pub handed_off_by_kind: Option<ActorKind>,
    pub handed_off_by_id: Option<Uuid>,
    pub external_reference: Option<&'a str>,
}

fn actor_kind_from_db(raw: &str) -> anyhow::Result<ActorKind> {
    match raw {
        "person" => Ok(ActorKind::Person),
        "agent" => Ok(ActorKind::Agent),
        "system" => Ok(ActorKind::System),
        other => anyhow::bail!("invalid actor_kind in db: {other}"),
    }
}

fn from_receipt_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<ReceiptDocumentRow> {
    let raw_source: &str = r.get("source_type");
    let source_type = ReceiptSource::parse(raw_source)
        .ok_or_else(|| anyhow::anyhow!("invalid receipt source_type in db: {raw_source}"))?;
    let raw_status: &str = r.get("status");
    let status = ReceiptStatus::parse(raw_status)
        .ok_or_else(|| anyhow::anyhow!("invalid receipt status in db: {raw_status}"))?;
    let raw_doc_type: &str = r.get("document_type");
    let document_type = ReceiptDocumentType::parse(raw_doc_type)
        .ok_or_else(|| anyhow::anyhow!("invalid receipt document_type in db: {raw_doc_type}"))?;
    let raw_ct: &str = r.get("content_type");
    let content_type = AllowedContentType::parse(raw_ct)
        .ok_or_else(|| anyhow::anyhow!("invalid receipt content_type in db: {raw_ct}"))?;

    Ok(ReceiptDocumentRow {
        id: r.get("id"),
        source_type,
        status,
        document_type,
        blob_key: r.get("blob_key"),
        sha256: r.get("sha256"),
        filename: r.get("filename"),
        content_type,
        file_size_bytes: r.get("file_size_bytes"),
        email_from: r.get("email_from"),
        email_subject: r.get("email_subject"),
        email_received_at: r.get("email_received_at"),
        generated_from: r.get("generated_from"),
        classification_signals: r.get("classification_signals"),
        email_headers: r.get("email_headers"),
        dropped_attachments: r.get("dropped_attachments"),
        extracted_merchant_name: r.get("extracted_merchant_name"),
        extracted_transaction_date: r.get("extracted_transaction_date"),
        extracted_total_cents: r.get("extracted_total_cents"),
        extracted_tax_cents: r.get("extracted_tax_cents"),
        extracted_currency: r.get("extracted_currency"),
        extracted_card_last4: r.get("extracted_card_last4"),
        extraction_result: r.get("extraction_result"),
        extraction_method: r.get("extraction_method"),
        extraction_version: r.get("extraction_version"),
        extraction_success: r.get("extraction_success"),
        extraction_error: r.get("extraction_error"),
        extraction_duration_ms: r.get("extraction_duration_ms"),
        page_count: r.get("page_count"),
        missing_required_fields: r.get("missing_required_fields"),
        contact_id: r.get("contact_id"),
        imported_transaction_id: r.get("imported_transaction_id"),
        attached_at: r.get("attached_at"),
        uploaded_by: r.get("uploaded_by"),
        archived_at: r.get("archived_at"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

fn from_handoff_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<ReceiptBillReviewHandoffRow> {
    let raw_dest: &str = r.get("destination");
    let destination = HandoffDestination::parse(raw_dest)
        .ok_or_else(|| anyhow::anyhow!("invalid handoff destination in db: {raw_dest}"))?;
    let raw_status: &str = r.get("status");
    let status = HandoffStatus::parse(raw_status)
        .ok_or_else(|| anyhow::anyhow!("invalid handoff status in db: {raw_status}"))?;
    let raw_source: &str = r.get("source_type");
    let source_type = ReceiptSource::parse(raw_source)
        .ok_or_else(|| anyhow::anyhow!("invalid handoff source_type in db: {raw_source}"))?;
    let raw_doc_type: &str = r.get("document_type");
    let document_type = DocumentType::parse(raw_doc_type)
        .ok_or_else(|| anyhow::anyhow!("invalid handoff document_type in db: {raw_doc_type}"))?;
    let raw_ct: &str = r.get("content_type");
    let content_type = AllowedContentType::parse(raw_ct)
        .ok_or_else(|| anyhow::anyhow!("invalid handoff content_type in db: {raw_ct}"))?;
    let raw_actor_kind: Option<&str> = r.get("handed_off_by_kind");
    let handed_off_by_kind = raw_actor_kind.map(actor_kind_from_db).transpose()?;

    Ok(ReceiptBillReviewHandoffRow {
        id: r.get("id"),
        receipt_document_id: r.get("receipt_document_id"),
        destination,
        status,
        source_type,
        document_type,
        blob_key: r.get("blob_key"),
        sha256: r.get("sha256"),
        filename: r.get("filename"),
        content_type,
        file_size_bytes: r.get("file_size_bytes"),
        email_from: r.get("email_from"),
        email_subject: r.get("email_subject"),
        email_received_at: r.get("email_received_at"),
        generated_from: r.get("generated_from"),
        email_headers: r.get("email_headers"),
        dropped_attachments: r.get("dropped_attachments"),
        classification_signals: r.get("classification_signals"),
        handed_off_by_kind,
        handed_off_by_id: r.get("handed_off_by_id"),
        external_reference: r.get("external_reference"),
        handed_off_at: r.get("handed_off_at"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

/// Lists receipt documents in the company, newest first, with optional status
/// and document_type filters.
pub async fn list(tx: &mut Tx, filter: ReceiptListFilter) -> anyhow::Result<Vec<ReceiptDocumentRow>> {
    let sql = format!(
        "SELECT {RECEIPT_COLS}
         FROM receipt_documents
         WHERE ($1::text IS NULL OR status = $1)
           AND ($2::text IS NULL OR document_type = $2)
         ORDER BY created_at DESC, id DESC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(filter.status.map(ReceiptStatus::as_str))
        .bind(filter.document_type.map(ReceiptDocumentType::as_str))
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(from_receipt_row).collect()
}

/// Computes receipt inbox stats for documents created at or after `cutoff`.
pub async fn stats_since(tx: &mut Tx, cutoff: DateTime<Utc>) -> anyhow::Result<ReceiptStats> {
    let row = sqlx::query(
        "SELECT
            COUNT(*)::bigint AS total,
            COUNT(*) FILTER (WHERE status = 'ready')::bigint AS ready,
            COUNT(*) FILTER (WHERE status = 'needs_review')::bigint AS needs_review,
            COUNT(*) FILTER (WHERE status = 'error')::bigint AS error,
            COUNT(*) FILTER (WHERE status = 'attached')::bigint AS attached,
            COUNT(*) FILTER (WHERE document_type = 'unknown')::bigint AS unknown
         FROM receipt_documents
         WHERE created_at >= $1",
    )
    .bind(cutoff)
    .fetch_one(&mut **tx)
    .await?;

    Ok(ReceiptStats {
        total: row.get("total"),
        ready: row.get("ready"),
        needs_review: row.get("needs_review"),
        error: row.get("error"),
        attached: row.get("attached"),
        unknown: row.get("unknown"),
    })
}

pub async fn get(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<ReceiptDocumentRow>> {
    let sql = format!("SELECT {RECEIPT_COLS} FROM receipt_documents WHERE id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_receipt_row).transpose()
}

pub async fn get_for_update(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<ReceiptDocumentRow>> {
    let sql = format!("SELECT {RECEIPT_COLS} FROM receipt_documents WHERE id = $1 FOR UPDATE");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_receipt_row).transpose()
}

pub async fn find_by_sha256(tx: &mut Tx, sha256: &str) -> anyhow::Result<Option<ReceiptDocumentRow>> {
    let sql = format!("SELECT {RECEIPT_COLS} FROM receipt_documents WHERE sha256 = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(sha256)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_receipt_row).transpose()
}

pub async fn create(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewReceiptDocument<'_>,
    now: DateTime<Utc>,
) -> anyhow::Result<ReceiptDocumentRow> {
    create_with_timestamps(tx, company_id, new, now, now).await
}

pub async fn create_with_timestamps(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewReceiptDocument<'_>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
) -> anyhow::Result<ReceiptDocumentRow> {
    let sql = format!(
        "INSERT INTO receipt_documents (
             id, company_id, source_type, status, document_type, blob_key, sha256,
             filename, content_type, file_size_bytes, email_from, email_subject,
             email_received_at, generated_from, classification_signals,
             email_headers, dropped_attachments,
             extracted_merchant_name, extracted_transaction_date, extracted_total_cents,
             extracted_tax_cents, extracted_currency, extracted_card_last4,
             extraction_result, extraction_method, extraction_version,
             extraction_success, extraction_error, extraction_duration_ms, page_count,
             missing_required_fields, contact_id, imported_transaction_id, attached_at,
             uploaded_by, archived_at, created_at, updated_at
         ) VALUES (
             $1, $2, $3, $4, $5, $6, $7,
             $8, $9, $10, $11, $12,
             $13, $14, $15,
             $16, $17,
             $18, $19, $20,
             $21, $22, $23,
             $24, $25, $26,
             $27, $28, $29, $30,
             $31, $32, $33, $34,
             $35, $36, $37, $38
         )
         RETURNING {RECEIPT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(new.id)
        .bind(company_id)
        .bind(new.source_type.as_str())
        .bind(new.status.as_str())
        .bind(new.document_type.as_str())
        .bind(new.blob_key)
        .bind(new.sha256)
        .bind(new.filename)
        .bind(new.content_type.as_str())
        .bind(new.file_size_bytes)
        .bind(new.email_from)
        .bind(new.email_subject)
        .bind(new.email_received_at)
        .bind(new.generated_from)
        .bind(new.classification_signals)
        .bind(new.email_headers)
        .bind(new.dropped_attachments)
        .bind(new.extracted_merchant_name)
        .bind(new.extracted_transaction_date)
        .bind(new.extracted_total_cents)
        .bind(new.extracted_tax_cents)
        .bind(new.extracted_currency)
        .bind(new.extracted_card_last4)
        .bind(new.extraction_result)
        .bind(new.extraction_method)
        .bind(new.extraction_version)
        .bind(new.extraction_success)
        .bind(new.extraction_error)
        .bind(new.extraction_duration_ms)
        .bind(new.page_count)
        .bind(new.missing_required_fields)
        .bind(new.contact_id)
        .bind(new.imported_transaction_id)
        .bind(new.attached_at)
        .bind(new.uploaded_by)
        .bind(new.archived_at)
        .bind(created_at)
        .bind(updated_at)
        .fetch_one(&mut **tx)
        .await?;
    from_receipt_row(&row)
}

pub async fn update(
    tx: &mut Tx,
    id: Uuid,
    upd: UpdateReceiptDocument<'_>,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<ReceiptDocumentRow>> {
    let sql = format!(
        "UPDATE receipt_documents
         SET status = $2,
             document_type = $3,
             extracted_merchant_name = $4,
             extracted_transaction_date = $5,
             extracted_total_cents = $6,
             extracted_tax_cents = $7,
             extracted_currency = $8,
             extracted_card_last4 = $9,
             contact_id = $10,
             updated_at = $11
         WHERE id = $1
         RETURNING {RECEIPT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(upd.status.as_str())
        .bind(upd.document_type.as_str())
        .bind(upd.extracted_merchant_name)
        .bind(upd.extracted_transaction_date)
        .bind(upd.extracted_total_cents)
        .bind(upd.extracted_tax_cents)
        .bind(upd.extracted_currency)
        .bind(upd.extracted_card_last4)
        .bind(upd.contact_id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_receipt_row).transpose()
}

pub async fn mark_attached(
    tx: &mut Tx,
    id: Uuid,
    imported_transaction_id: Uuid,
    attached_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<ReceiptDocumentRow>> {
    let sql = format!(
        "UPDATE receipt_documents
         SET imported_transaction_id = $2,
             attached_at = $3,
             status = 'attached',
             updated_at = $4
         WHERE id = $1
         RETURNING {RECEIPT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(imported_transaction_id)
        .bind(attached_at)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_receipt_row).transpose()
}

pub async fn delete(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<ReceiptDocumentRow>> {
    let sql = format!("DELETE FROM receipt_documents WHERE id = $1 RETURNING {RECEIPT_COLS}");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_receipt_row).transpose()
}

pub async fn find_handoff_by_sha256(tx: &mut Tx, sha256: &str) -> anyhow::Result<Option<ReceiptBillReviewHandoffRow>> {
    let sql = format!("SELECT {HANDOFF_COLS} FROM receipt_bill_review_handoffs WHERE sha256 = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(sha256)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_handoff_row).transpose()
}

pub async fn create_handoff(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewBillReviewHandoff<'_>,
    now: DateTime<Utc>,
) -> anyhow::Result<ReceiptBillReviewHandoffRow> {
    let sql = format!(
        "INSERT INTO receipt_bill_review_handoffs (
             id, company_id, receipt_document_id, destination, status, source_type,
             document_type, blob_key, sha256, filename, content_type, file_size_bytes,
             email_from, email_subject, email_received_at, generated_from, email_headers,
             dropped_attachments, classification_signals, handed_off_by_kind,
             handed_off_by_id, external_reference, handed_off_at, created_at, updated_at
         ) VALUES (
             $1, $2, $3, $4, $5, $6,
             $7, $8, $9, $10, $11, $12,
             $13, $14, $15, $16, $17,
             $18, $19, $20,
             $21, $22, $23, $24, $25
         )
         RETURNING {HANDOFF_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(new.id)
        .bind(company_id)
        .bind(new.receipt_document_id)
        .bind(new.destination.as_str())
        .bind(new.status.as_str())
        .bind(new.source_type.as_str())
        .bind(new.document_type.as_str())
        .bind(new.blob_key)
        .bind(new.sha256)
        .bind(new.filename)
        .bind(new.content_type.as_str())
        .bind(new.file_size_bytes)
        .bind(new.email_from)
        .bind(new.email_subject)
        .bind(new.email_received_at)
        .bind(new.generated_from)
        .bind(new.email_headers)
        .bind(new.dropped_attachments)
        .bind(new.classification_signals)
        .bind(new.handed_off_by_kind.map(ActorKind::as_str))
        .bind(new.handed_off_by_id)
        .bind(new.external_reference)
        .bind(now)
        .bind(now)
        .bind(now)
        .fetch_one(&mut **tx)
        .await?;
    from_handoff_row(&row)
}

pub async fn list_handoffs(tx: &mut Tx) -> anyhow::Result<Vec<ReceiptBillReviewHandoffRow>> {
    let sql = format!(
        "SELECT {HANDOFF_COLS}
         FROM receipt_bill_review_handoffs
         ORDER BY handed_off_at DESC, id DESC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql)).fetch_all(&mut **tx).await?;
    rows.iter().map(from_handoff_row).collect()
}

pub async fn count_handoffs_by_blob_key(tx: &mut Tx, blob_key: &str) -> anyhow::Result<i64> {
    let count: i64 =
        sqlx::query_scalar("SELECT count(*)::bigint FROM receipt_bill_review_handoffs WHERE blob_key = $1")
            .bind(blob_key)
            .fetch_one(&mut **tx)
            .await?;
    Ok(count)
}

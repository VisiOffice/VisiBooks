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

// ── Receipt extraction & crash-safe extraction job queue (issue #105) ────────

use visibooks_domain::receipt_extract::{
    DEFAULT_MAX_EXTRACTION_ATTEMPTS, EXTRACTION_PROCESSING_LEASE_SECS, ExtractionJobStatus,
};

const EXTRACTION_JOB_COLS: &str = "id, company_id, receipt_document_id, status, attempts, max_attempts, \
     last_attempt_at, next_attempt_at, error, completed_at, created_at, updated_at";

/// One persisted row in `receipt_extraction_jobs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReceiptExtractionJobRow {
    pub id: Uuid,
    pub company_id: Uuid,
    pub receipt_document_id: Uuid,
    pub status: ExtractionJobStatus,
    pub attempts: i32,
    pub max_attempts: i32,
    pub last_attempt_at: Option<DateTime<Utc>>,
    pub next_attempt_at: Option<DateTime<Utc>>,
    pub error: Option<String>,
    pub completed_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Minimal identifier for a due extraction job returned to the background worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DueExtractionJob {
    pub id: Uuid,
    pub company_id: Uuid,
}

/// Extraction outcome fields written back to `receipt_documents`.
pub struct ApplyReceiptExtraction<'a> {
    pub status: ReceiptStatus,
    pub extracted_merchant_name: Option<&'a str>,
    pub extracted_transaction_date: Option<NaiveDate>,
    pub extracted_total_cents: Option<i64>,
    pub extracted_tax_cents: Option<i64>,
    pub extracted_card_last4: Option<&'a str>,
    pub extraction_result: &'a Value,
    pub extraction_method: &'a str,
    pub extraction_version: i32,
    pub extraction_success: bool,
    pub extraction_error: Option<&'a str>,
    pub extraction_duration_ms: i32,
    pub page_count: i32,
    pub missing_required_fields: &'a Value,
}

fn from_extraction_job_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<ReceiptExtractionJobRow> {
    let raw_status: &str = r.get("status");
    let status = ExtractionJobStatus::parse(raw_status)
        .ok_or_else(|| anyhow::anyhow!("invalid receipt_extraction_jobs.status: {raw_status:?}"))?;
    Ok(ReceiptExtractionJobRow {
        id: r.get("id"),
        company_id: r.get("company_id"),
        receipt_document_id: r.get("receipt_document_id"),
        status,
        attempts: r.get("attempts"),
        max_attempts: r.get("max_attempts"),
        last_attempt_at: r.get("last_attempt_at"),
        next_attempt_at: r.get("next_attempt_at"),
        error: r.get("error"),
        completed_at: r.get("completed_at"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

fn stale_extraction_processing_cutoff(now: DateTime<Utc>) -> DateTime<Utc> {
    now - chrono::Duration::seconds(EXTRACTION_PROCESSING_LEASE_SECS)
}

/// Transitions an unattached receipt document to `extracting`.
pub async fn mark_extracting(tx: &mut Tx, id: Uuid, now: DateTime<Utc>) -> anyhow::Result<Option<ReceiptDocumentRow>> {
    let sql = format!(
        "UPDATE receipt_documents
         SET status = 'extracting',
             updated_at = $2
         WHERE id = $1
           AND imported_transaction_id IS NULL
           AND status <> 'attached'
         RETURNING {RECEIPT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_receipt_row).transpose()
}

/// Persists extraction results and recomputed status on an unattached receipt document.
pub async fn apply_extraction(
    tx: &mut Tx,
    id: Uuid,
    upd: ApplyReceiptExtraction<'_>,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<ReceiptDocumentRow>> {
    let sql = format!(
        "UPDATE receipt_documents
         SET status = $2,
             extracted_merchant_name = $3,
             extracted_transaction_date = $4,
             extracted_total_cents = $5,
             extracted_tax_cents = $6,
             extracted_card_last4 = $7,
             extraction_result = $8,
             extraction_method = $9,
             extraction_version = $10,
             extraction_success = $11,
             extraction_error = $12,
             extraction_duration_ms = $13,
             page_count = $14,
             missing_required_fields = $15,
             updated_at = $16
         WHERE id = $1
           AND imported_transaction_id IS NULL
           AND status <> 'attached'
         RETURNING {RECEIPT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(upd.status.as_str())
        .bind(upd.extracted_merchant_name)
        .bind(upd.extracted_transaction_date)
        .bind(upd.extracted_total_cents)
        .bind(upd.extracted_tax_cents)
        .bind(upd.extracted_card_last4)
        .bind(upd.extraction_result)
        .bind(upd.extraction_method)
        .bind(upd.extraction_version)
        .bind(upd.extraction_success)
        .bind(upd.extraction_error)
        .bind(upd.extraction_duration_ms)
        .bind(upd.page_count)
        .bind(upd.missing_required_fields)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_receipt_row).transpose()
}

/// Marks an unattached receipt document as `error` after all extraction
/// attempts have been exhausted.
pub async fn mark_extraction_error(
    tx: &mut Tx,
    id: Uuid,
    error: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<ReceiptDocumentRow>> {
    let sql = format!(
        "UPDATE receipt_documents
         SET status = 'error',
             extraction_success = false,
             extraction_error = $2,
             updated_at = $3
         WHERE id = $1
           AND imported_transaction_id IS NULL
           AND status <> 'attached'
         RETURNING {RECEIPT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(error)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_receipt_row).transpose()
}

/// Enqueues a `pending` extraction job inside the caller's transaction.
/// If a `pending` job already exists for this receipt, makes it due immediately
/// (at `LEAST(next_attempt_at, now)`) and returns it.
pub async fn enqueue_extraction_job(
    tx: &mut Tx,
    company_id: Uuid,
    receipt_document_id: Uuid,
    max_attempts: Option<i32>,
    now: DateTime<Utc>,
) -> anyhow::Result<ReceiptExtractionJobRow> {
    let id = crate::new_id();
    let max_attempts = max_attempts.unwrap_or(DEFAULT_MAX_EXTRACTION_ATTEMPTS).max(1);
    let sql = format!(
        "INSERT INTO receipt_extraction_jobs (
             id, company_id, receipt_document_id, status, attempts, max_attempts,
             next_attempt_at, created_at, updated_at
         ) VALUES (
             $1, $2, $3, 'pending', 0, $4,
             $5, $5, $5
         )
         ON CONFLICT (company_id, receipt_document_id) WHERE status = 'pending'
         DO UPDATE SET
             next_attempt_at = LEAST(COALESCE(receipt_extraction_jobs.next_attempt_at, EXCLUDED.next_attempt_at), EXCLUDED.next_attempt_at),
             updated_at = EXCLUDED.updated_at
         RETURNING {EXTRACTION_JOB_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(company_id)
        .bind(receipt_document_id)
        .bind(max_attempts)
        .bind(now)
        .fetch_one(&mut **tx)
        .await?;
    from_extraction_job_row(&row)
}

/// Fetches a single extraction job by ID within the scoped company.
pub async fn get_extraction_job(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<ReceiptExtractionJobRow>> {
    let sql = format!("SELECT {EXTRACTION_JOB_COLS} FROM receipt_extraction_jobs WHERE id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_extraction_job_row).transpose()
}

/// Lists extraction jobs for one receipt document, newest first.
pub async fn list_extraction_jobs_for_receipt(
    tx: &mut Tx,
    receipt_document_id: Uuid,
) -> anyhow::Result<Vec<ReceiptExtractionJobRow>> {
    let sql = format!(
        "SELECT {EXTRACTION_JOB_COLS}
         FROM receipt_extraction_jobs
         WHERE receipt_document_id = $1
         ORDER BY created_at DESC, id DESC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(receipt_document_id)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(from_extraction_job_row).collect()
}

/// Atomically claims one due `pending` extraction job, or a `processing` job
/// whose lease expired (`-> processing`, `attempts += 1`). Caller MUST commit
/// before downloading the blob or running OCR.
pub async fn claim_extraction_job(
    tx: &mut Tx,
    job_id: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<ReceiptExtractionJobRow>> {
    let sql = format!(
        "UPDATE receipt_extraction_jobs
         SET status = 'processing',
             attempts = attempts + 1,
             last_attempt_at = $2,
             updated_at = $2
         WHERE id = $1
           AND (
               (status = 'pending' AND (next_attempt_at IS NULL OR next_attempt_at <= $2))
               OR (status = 'processing' AND last_attempt_at <= $3)
           )
         RETURNING {EXTRACTION_JOB_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(job_id)
        .bind(now)
        .bind(stale_extraction_processing_cutoff(now))
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_extraction_job_row).transpose()
}

/// Marks a claimed `'processing'` job as `'completed'`.
pub async fn mark_extraction_job_completed(
    tx: &mut Tx,
    job_id: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<ReceiptExtractionJobRow>> {
    let sql = format!(
        "UPDATE receipt_extraction_jobs
         SET status = 'completed',
             completed_at = $2,
             error = NULL,
             next_attempt_at = NULL,
             updated_at = $2
         WHERE id = $1 AND status = 'processing'
         RETURNING {EXTRACTION_JOB_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(job_id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_extraction_job_row).transpose()
}

/// Marks a claimed `'processing'` job as `'skipped'` (e.g. receipt already attached).
pub async fn mark_extraction_job_skipped(
    tx: &mut Tx,
    job_id: Uuid,
    reason: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<ReceiptExtractionJobRow>> {
    let sql = format!(
        "UPDATE receipt_extraction_jobs
         SET status = 'skipped',
             completed_at = $3,
             error = $2,
             next_attempt_at = NULL,
             updated_at = $3
         WHERE id = $1 AND status = 'processing'
         RETURNING {EXTRACTION_JOB_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(job_id)
        .bind(reason)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_extraction_job_row).transpose()
}

/// Returns a claimed `'processing'` job back to `'pending'` with exponential backoff.
pub async fn reschedule_extraction_job_retry(
    tx: &mut Tx,
    job_id: Uuid,
    error: &str,
    next_attempt_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<ReceiptExtractionJobRow>> {
    let sql = format!(
        "UPDATE receipt_extraction_jobs
         SET status = 'pending',
             error = $2,
             next_attempt_at = $3,
             updated_at = $4
         WHERE id = $1 AND status = 'processing'
         RETURNING {EXTRACTION_JOB_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(job_id)
        .bind(error)
        .bind(next_attempt_at)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_extraction_job_row).transpose()
}

/// Marks a claimed `'processing'` job as permanently `'failed'`.
pub async fn mark_extraction_job_failed(
    tx: &mut Tx,
    job_id: Uuid,
    error: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<ReceiptExtractionJobRow>> {
    let sql = format!(
        "UPDATE receipt_extraction_jobs
         SET status = 'failed',
             error = $2,
             next_attempt_at = NULL,
             updated_at = $3
         WHERE id = $1 AND status = 'processing'
         RETURNING {EXTRACTION_JOB_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(job_id)
        .bind(error)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_extraction_job_row).transpose()
}

/// Lists due `pending` (or lease-expired `processing`) extraction job IDs for
/// the currently scoped company.
pub async fn list_due_extraction_job_ids_for_company(
    tx: &mut Tx,
    now: DateTime<Utc>,
    limit: i64,
) -> anyhow::Result<Vec<Uuid>> {
    let rows = sqlx::query(
        "SELECT id
         FROM receipt_extraction_jobs
         WHERE (status = 'pending' AND (next_attempt_at IS NULL OR next_attempt_at <= $1))
            OR (status = 'processing' AND last_attempt_at <= $3)
         ORDER BY COALESCE(next_attempt_at, created_at) ASC, id ASC
         LIMIT $2",
    )
    .bind(now)
    .bind(limit.clamp(1, 200))
    .bind(stale_extraction_processing_cutoff(now))
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.into_iter().map(|r| r.get("id")).collect())
}

/// Lists up to `limit` due extraction jobs across companies for the background
/// worker via the narrow `receipt_extraction_jobs_due_worker_lookup` SELECT
/// policy, immediately resetting the GUC before returning.
pub async fn list_due_extraction_jobs(
    tx: &mut Tx,
    now: DateTime<Utc>,
    limit: i64,
) -> anyhow::Result<Vec<DueExtractionJob>> {
    sqlx::query("SELECT set_config('visibooks.receipt_extraction_worker', '1', true)")
        .execute(&mut **tx)
        .await?;

    let rows = sqlx::query(
        "SELECT id, company_id
         FROM receipt_extraction_jobs
         WHERE (status = 'pending' AND (next_attempt_at IS NULL OR next_attempt_at <= $1))
            OR (status = 'processing' AND last_attempt_at <= $3)
         ORDER BY COALESCE(next_attempt_at, created_at) ASC, id ASC
         LIMIT $2",
    )
    .bind(now)
    .bind(limit.clamp(1, 200))
    .bind(stale_extraction_processing_cutoff(now))
    .fetch_all(&mut **tx)
    .await;

    if rows.is_ok() {
        sqlx::query("SELECT set_config('visibooks.receipt_extraction_worker', '', true)")
            .execute(&mut **tx)
            .await?;
    }

    let rows = rows?;
    Ok(rows
        .into_iter()
        .map(|r| DueExtractionJob {
            id: r.get("id"),
            company_id: r.get("company_id"),
        })
        .collect())
}

// ── Possible-duplicate receipt detection storage (issue #106) ────────────────

use visibooks_domain::Cents;
use visibooks_domain::receipt_match::{self, DUPLICATE_MAX_CANDIDATES, DuplicateCandidate, DuplicateReceiptInput};

/// Loads up to `limit` other `document_type = 'receipt'` rows in the current
/// company created at or after `created_since` whose `extracted_total_cents`
/// falls within `[min_total_cents, max_total_cents]`, newest first.
pub async fn list_duplicate_candidates(
    tx: &mut Tx,
    exclude_id: Uuid,
    min_total_cents: i64,
    max_total_cents: i64,
    created_since: DateTime<Utc>,
    limit: i64,
) -> anyhow::Result<Vec<ReceiptDocumentRow>> {
    let sql = format!(
        "SELECT {RECEIPT_COLS}
         FROM receipt_documents
         WHERE document_type = 'receipt'
           AND id <> $1
           AND extracted_total_cents IS NOT NULL
           AND extracted_total_cents >= $2
           AND extracted_total_cents <= $3
           AND created_at >= $4
         ORDER BY created_at DESC, id DESC
         LIMIT $5"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(exclude_id)
        .bind(min_total_cents)
        .bind(max_total_cents)
        .bind(created_since)
        .bind(limit.max(0))
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(from_receipt_row).collect()
}

/// Updates `extraction_result` and `updated_at` on a receipt document.
pub async fn update_extraction_result(
    tx: &mut Tx,
    id: Uuid,
    extraction_result: &Value,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<ReceiptDocumentRow>> {
    let sql = format!(
        "UPDATE receipt_documents
         SET extraction_result = $2,
             updated_at = $3
         WHERE id = $1
         RETURNING {RECEIPT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(extraction_result)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_receipt_row).transpose()
}

/// Re-runs possible-duplicate detection for `doc` inside the caller's
/// transaction, storing the best match under
/// `extraction_result.possible_duplicate` or clearing it when none matches.
pub async fn refresh_possible_duplicate(
    tx: &mut Tx,
    doc: ReceiptDocumentRow,
    now: DateTime<Utc>,
) -> anyhow::Result<ReceiptDocumentRow> {
    let target = DuplicateReceiptInput {
        id: doc.id,
        total: doc.extracted_total_cents.map(Cents),
        transaction_date: doc.extracted_transaction_date,
        merchant_name: doc.extracted_merchant_name.as_deref(),
        card_last4: doc.extracted_card_last4.as_deref(),
    };

    let matched = if let Some(total) = target.total
        && receipt_match::is_duplicate_eligible(&target)
    {
        let (min_total, max_total) = receipt_match::duplicate_total_bounds(total);
        let cutoff = receipt_match::duplicate_window_cutoff(now);
        let rows =
            list_duplicate_candidates(tx, doc.id, min_total, max_total, cutoff, DUPLICATE_MAX_CANDIDATES).await?;
        let candidates: Vec<DuplicateCandidate> = rows
            .into_iter()
            .map(|r| DuplicateCandidate {
                id: r.id,
                document_type: r.document_type,
                total: r.extracted_total_cents.map(Cents),
                transaction_date: r.extracted_transaction_date,
                merchant_name: r.extracted_merchant_name,
                card_last4: r.extracted_card_last4,
                created_at: r.created_at,
            })
            .collect();
        receipt_match::detect_possible_duplicate(&target, &candidates)
    } else {
        None
    };

    let next_result =
        receipt_match::apply_possible_duplicate_to_extraction_result(&doc.extraction_result, matched.as_ref());
    if next_result == doc.extraction_result {
        return Ok(doc);
    }
    Ok(update_extraction_result(tx, doc.id, &next_result, now)
        .await?
        .unwrap_or(doc))
}

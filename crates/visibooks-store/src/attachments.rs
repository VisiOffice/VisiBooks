//! Attachment metadata storage. Every query runs inside a company-scoped
//! transaction from [`crate::Store::begin`], where forced RLS isolates rows by
//! `company_id`.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::attachment::{AllowedContentType, RecordType};

use crate::Tx;

const ATTACHMENT_COLS: &str =
    "id, record_type, record_id, filename, content_type, file_size_bytes, sha256, blob_key, uploaded_by, created_at";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AttachmentRow {
    pub id: Uuid,
    pub record_type: RecordType,
    pub record_id: Uuid,
    pub filename: String,
    pub content_type: AllowedContentType,
    pub file_size_bytes: i64,
    pub sha256: String,
    pub blob_key: String,
    pub uploaded_by: Option<Uuid>,
    pub created_at: DateTime<Utc>,
}

pub struct NewAttachment<'a> {
    pub id: Uuid,
    pub record_type: RecordType,
    pub record_id: Uuid,
    pub filename: &'a str,
    pub content_type: AllowedContentType,
    pub file_size_bytes: i64,
    pub sha256: &'a str,
    pub blob_key: &'a str,
    pub uploaded_by: Option<Uuid>,
}

fn from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<AttachmentRow> {
    let raw_record_type: &str = r.get("record_type");
    let record_type = RecordType::parse(raw_record_type)
        .ok_or_else(|| anyhow::anyhow!("invalid attachment record_type in db: {raw_record_type}"))?;
    let raw_content_type: &str = r.get("content_type");
    let content_type = AllowedContentType::parse(raw_content_type)
        .ok_or_else(|| anyhow::anyhow!("invalid attachment content_type in db: {raw_content_type}"))?;

    Ok(AttachmentRow {
        id: r.get("id"),
        record_type,
        record_id: r.get("record_id"),
        filename: r.get("filename"),
        content_type,
        file_size_bytes: r.get("file_size_bytes"),
        sha256: r.get("sha256"),
        blob_key: r.get("blob_key"),
        uploaded_by: r.get("uploaded_by"),
        created_at: r.get("created_at"),
    })
}

/// Lists attachments for one ledger record, newest first.
pub async fn list_for_record(
    tx: &mut Tx,
    record_type: RecordType,
    record_id: Uuid,
) -> anyhow::Result<Vec<AttachmentRow>> {
    let sql = format!(
        "SELECT {ATTACHMENT_COLS}
         FROM attachments
         WHERE record_type = $1 AND record_id = $2
         ORDER BY created_at DESC, id DESC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(record_type.as_str())
        .bind(record_id)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(from_row).collect()
}

pub async fn get(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<AttachmentRow>> {
    let sql = format!("SELECT {ATTACHMENT_COLS} FROM attachments WHERE id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_row).transpose()
}

pub async fn create(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewAttachment<'_>,
    now: DateTime<Utc>,
) -> anyhow::Result<AttachmentRow> {
    let sql = format!(
        "INSERT INTO attachments (
             id, company_id, record_type, record_id, filename,
             content_type, file_size_bytes, sha256, blob_key, uploaded_by, created_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
         RETURNING {ATTACHMENT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(new.id)
        .bind(company_id)
        .bind(new.record_type.as_str())
        .bind(new.record_id)
        .bind(new.filename)
        .bind(new.content_type.as_str())
        .bind(new.file_size_bytes)
        .bind(new.sha256)
        .bind(new.blob_key)
        .bind(new.uploaded_by)
        .bind(now)
        .fetch_one(&mut **tx)
        .await?;
    from_row(&row)
}

/// Deletes one attachment and returns the deleted row if it existed in this company.
pub async fn delete(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<AttachmentRow>> {
    let sql = format!("DELETE FROM attachments WHERE id = $1 RETURNING {ATTACHMENT_COLS}");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_row).transpose()
}

/// Counts attachments for a batch of records of the same `record_type`.
pub async fn counts_for_records(
    tx: &mut Tx,
    record_type: RecordType,
    record_ids: &[Uuid],
) -> anyhow::Result<HashMap<Uuid, i64>> {
    if record_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query(
        "SELECT record_id, count(*)::bigint AS attachment_count
         FROM attachments
         WHERE record_type = $1 AND record_id = ANY($2)
         GROUP BY record_id",
    )
    .bind(record_type.as_str())
    .bind(record_ids)
    .fetch_all(&mut **tx)
    .await?;

    let mut out = HashMap::with_capacity(rows.len());
    for r in rows {
        let record_id: Uuid = r.get("record_id");
        let count: i64 = r.get("attachment_count");
        out.insert(record_id, count);
    }
    Ok(out)
}

/// Counts attachments on a single record.
pub async fn count_for_record(tx: &mut Tx, record_type: RecordType, record_id: Uuid) -> anyhow::Result<i64> {
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint
         FROM attachments
         WHERE record_type = $1 AND record_id = $2",
    )
    .bind(record_type.as_str())
    .bind(record_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(count)
}

/// Finds an existing attachment on a record with the given SHA-256 digest.
pub async fn find_by_record_and_sha256(
    tx: &mut Tx,
    record_type: RecordType,
    record_id: Uuid,
    sha256: &str,
) -> anyhow::Result<Option<AttachmentRow>> {
    let sql = format!(
        "SELECT {ATTACHMENT_COLS}
         FROM attachments
         WHERE record_type = $1 AND record_id = $2 AND sha256 = $3
         ORDER BY created_at ASC, id ASC
         LIMIT 1"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(record_type.as_str())
        .bind(record_id)
        .bind(sha256)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_row).transpose()
}

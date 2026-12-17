//! Year-end tax document metadata storage. Every query runs inside a
//! company-scoped transaction from [`crate::Store::begin`], where forced RLS
//! isolates rows by `company_id`.

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::tax_document::{TaxDocumentContentType, TaxDocumentKind};

use crate::Tx;

const TAX_DOCUMENT_COLS: &str = "id, year, kind, contact_id, counterparty, description, filename, \
     content_type, file_size_bytes, sha256, blob_key, uploaded_by, archived_at, created_at, updated_at";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TaxDocumentRow {
    pub id: Uuid,
    pub year: i32,
    pub kind: TaxDocumentKind,
    pub contact_id: Option<Uuid>,
    pub counterparty: Option<String>,
    pub description: Option<String>,
    pub filename: String,
    pub content_type: TaxDocumentContentType,
    pub file_size_bytes: i64,
    pub sha256: String,
    pub blob_key: String,
    pub uploaded_by: Option<Uuid>,
    pub archived_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

pub struct NewTaxDocument<'a> {
    pub id: Uuid,
    pub year: i32,
    pub kind: TaxDocumentKind,
    pub contact_id: Option<Uuid>,
    pub counterparty: Option<&'a str>,
    pub description: Option<&'a str>,
    pub filename: &'a str,
    pub content_type: TaxDocumentContentType,
    pub file_size_bytes: i64,
    pub sha256: &'a str,
    pub blob_key: &'a str,
    pub uploaded_by: Option<Uuid>,
    pub archived_at: Option<DateTime<Utc>>,
}

fn from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<TaxDocumentRow> {
    let raw_kind: &str = r.get("kind");
    let kind = TaxDocumentKind::parse(raw_kind)
        .ok_or_else(|| anyhow::anyhow!("invalid tax_document kind in db: {raw_kind}"))?;
    let raw_content_type: &str = r.get("content_type");
    let content_type = TaxDocumentContentType::parse(raw_content_type)
        .ok_or_else(|| anyhow::anyhow!("invalid tax_document content_type in db: {raw_content_type}"))?;

    Ok(TaxDocumentRow {
        id: r.get("id"),
        year: r.get("year"),
        kind,
        contact_id: r.get("contact_id"),
        counterparty: r.get("counterparty"),
        description: r.get("description"),
        filename: r.get("filename"),
        content_type,
        file_size_bytes: r.get("file_size_bytes"),
        sha256: r.get("sha256"),
        blob_key: r.get("blob_key"),
        uploaded_by: r.get("uploaded_by"),
        archived_at: r.get("archived_at"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

/// Lists tax documents for a year, newest first, optionally filtered by `kind`
/// and whether archived documents are included.
pub async fn list_for_year(
    tx: &mut Tx,
    year: i32,
    kind: Option<TaxDocumentKind>,
    include_archived: bool,
) -> anyhow::Result<Vec<TaxDocumentRow>> {
    let sql = format!(
        "SELECT {TAX_DOCUMENT_COLS}
         FROM tax_documents
         WHERE year = $1
           AND ($2::text IS NULL OR kind = $2)
           AND ($3::boolean OR archived_at IS NULL)
         ORDER BY created_at DESC, id DESC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(year)
        .bind(kind.map(TaxDocumentKind::as_str))
        .bind(include_archived)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(from_row).collect()
}

/// Lists non-archived tax documents for inclusion in a year's tax package,
/// ordered by kind and counterparty (matching Rails `TaxPackage::Builder`).
///
/// SEAM(tax-package): When the tax package builder lands, call this helper so
/// documents archived to cold storage (`archived_at IS NOT NULL`) are always
/// excluded from bundled tax packages.
pub async fn list_for_tax_package(tx: &mut Tx, year: i32) -> anyhow::Result<Vec<TaxDocumentRow>> {
    let sql = format!(
        "SELECT {TAX_DOCUMENT_COLS}
         FROM tax_documents
         WHERE year = $1
           AND archived_at IS NULL
         ORDER BY kind ASC, counterparty ASC NULLS LAST, created_at ASC, id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(year)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(from_row).collect()
}

pub async fn get(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<TaxDocumentRow>> {
    let sql = format!("SELECT {TAX_DOCUMENT_COLS} FROM tax_documents WHERE id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_row).transpose()
}

/// Counts rows in this company that reference `blob_key`. Used to avoid
/// removing a shared content-addressed blob while another tax document still
/// points to it.
pub async fn count_by_blob_key(tx: &mut Tx, blob_key: &str) -> anyhow::Result<i64> {
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint
         FROM tax_documents
         WHERE blob_key = $1",
    )
    .bind(blob_key)
    .fetch_one(&mut **tx)
    .await?;
    Ok(count)
}

pub async fn create(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewTaxDocument<'_>,
    now: DateTime<Utc>,
) -> anyhow::Result<TaxDocumentRow> {
    create_with_timestamps(tx, company_id, new, now, now).await
}

/// Inserts a tax document preserving explicit `created_at` and `updated_at`
/// timestamps (used by `visibooks-import-rails`).
pub async fn create_with_timestamps(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewTaxDocument<'_>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
) -> anyhow::Result<TaxDocumentRow> {
    let sql = format!(
        "INSERT INTO tax_documents (
             id, company_id, year, kind, contact_id, counterparty, description,
             filename, content_type, file_size_bytes, sha256, blob_key,
             uploaded_by, archived_at, created_at, updated_at
         ) VALUES (
             $1, $2, $3, $4, $5, $6, $7,
             $8, $9, $10, $11, $12,
             $13, $14, $15, $16
         )
         RETURNING {TAX_DOCUMENT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(new.id)
        .bind(company_id)
        .bind(new.year)
        .bind(new.kind.as_str())
        .bind(new.contact_id)
        .bind(new.counterparty)
        .bind(new.description)
        .bind(new.filename)
        .bind(new.content_type.as_str())
        .bind(new.file_size_bytes)
        .bind(new.sha256)
        .bind(new.blob_key)
        .bind(new.uploaded_by)
        .bind(new.archived_at)
        .bind(created_at)
        .bind(updated_at)
        .fetch_one(&mut **tx)
        .await?;
    from_row(&row)
}

/// Deletes one tax document and returns the deleted row if it existed in this company.
pub async fn delete(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<TaxDocumentRow>> {
    let sql = format!("DELETE FROM tax_documents WHERE id = $1 RETURNING {TAX_DOCUMENT_COLS}");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_row).transpose()
}

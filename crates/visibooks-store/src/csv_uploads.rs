//! CSV journal upload storage. Every query runs inside a company-scoped
//! transaction from [`crate::Store::begin`], where forced RLS isolates by
//! `company_id`.

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use sqlx::{Acquire, Row};
use uuid::Uuid;
use visibooks_domain::csv_import::{CsvUploadStatus, GroupingMode};

use crate::Tx;

const META_COLS: &str = "id, created_by, filename, sha256, byte_size, blob_key, row_count, entry_count, \
    imported_count, skipped_count, status, column_mapping, grouping_mode, created_at, updated_at";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CsvUploadRow {
    pub id: Uuid,
    pub created_by: Option<Uuid>,
    pub filename: String,
    pub sha256: String,
    pub byte_size: i64,
    pub blob_key: Option<String>,
    pub row_count: i32,
    pub entry_count: i32,
    pub imported_count: i32,
    pub skipped_count: i32,
    pub status: CsvUploadStatus,
    pub column_mapping: Value,
    pub grouping_mode: GroupingMode,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct CsvUploadWithData {
    pub upload: CsvUploadRow,
    pub raw_csv: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CsvUploadProvenance {
    pub id: Uuid,
    pub filename: String,
    pub uploaded_at: DateTime<Utc>,
}

pub struct NewCsvUpload<'a> {
    pub id: Uuid,
    pub created_by: Option<Uuid>,
    pub filename: &'a str,
    pub sha256: &'a str,
    pub byte_size: i64,
    pub blob_key: Option<&'a str>,
    pub raw_csv: Option<&'a [u8]>,
    pub row_count: i32,
    pub entry_count: i32,
    pub column_mapping: &'a Value,
    pub grouping_mode: GroupingMode,
}

#[derive(Debug)]
pub enum CreateError {
    DuplicateSha256(Uuid),
    Db(anyhow::Error),
}

fn from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<CsvUploadRow> {
    let raw_status: &str = r.get("status");
    let status = CsvUploadStatus::parse(raw_status)
        .ok_or_else(|| anyhow::anyhow!("invalid csv_upload status in db: {raw_status}"))?;
    let raw_mode: &str = r.get("grouping_mode");
    let grouping_mode = GroupingMode::parse(raw_mode)
        .ok_or_else(|| anyhow::anyhow!("invalid csv_upload grouping_mode in db: {raw_mode}"))?;

    Ok(CsvUploadRow {
        id: r.get("id"),
        created_by: r.get("created_by"),
        filename: r.get("filename"),
        sha256: r.get("sha256"),
        byte_size: r.get("byte_size"),
        blob_key: r.get("blob_key"),
        row_count: r.get("row_count"),
        entry_count: r.get("entry_count"),
        imported_count: r.get("imported_count"),
        skipped_count: r.get("skipped_count"),
        status,
        column_mapping: r.get("column_mapping"),
        grouping_mode,
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

pub async fn find_by_sha256(tx: &mut Tx, sha256: &str) -> anyhow::Result<Option<CsvUploadRow>> {
    let sql = format!("SELECT {META_COLS} FROM csv_uploads WHERE sha256 = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(sha256)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_row).transpose()
}

pub async fn create(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewCsvUpload<'_>,
    now: DateTime<Utc>,
) -> Result<CsvUploadRow, CreateError> {
    let sql = format!(
        "INSERT INTO csv_uploads (
             id, company_id, created_by, filename, sha256, byte_size, blob_key, raw_csv,
             row_count, entry_count, imported_count, skipped_count, status,
             column_mapping, grouping_mode, created_at, updated_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, 0, 0, 'pending', $11, $12, $13, $13)
         RETURNING {META_COLS}"
    );

    let mut sp = tx.begin().await.map_err(|e| CreateError::Db(e.into()))?;
    let res = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(new.id)
        .bind(company_id)
        .bind(new.created_by)
        .bind(new.filename)
        .bind(new.sha256)
        .bind(new.byte_size)
        .bind(new.blob_key)
        .bind(new.raw_csv)
        .bind(new.row_count)
        .bind(new.entry_count)
        .bind(new.column_mapping)
        .bind(new.grouping_mode.as_str())
        .bind(now)
        .fetch_one(&mut *sp)
        .await;

    match res {
        Ok(row) => {
            sp.commit().await.map_err(|e| CreateError::Db(e.into()))?;
            from_row(&row).map_err(CreateError::Db)
        }
        Err(sqlx::Error::Database(ref db_err))
            if db_err.code().as_deref() == Some("23505")
                && db_err.constraint() == Some("csv_uploads_company_sha256_unique") =>
        {
            sp.rollback().await.map_err(|e| CreateError::Db(e.into()))?;
            let existing = find_by_sha256(tx, new.sha256)
                .await
                .map_err(CreateError::Db)?
                .ok_or_else(|| CreateError::Db(anyhow::anyhow!("duplicate sha256 upload vanished")))?;
            Err(CreateError::DuplicateSha256(existing.id))
        }
        Err(err) => {
            sp.rollback().await.ok();
            Err(CreateError::Db(err.into()))
        }
    }
}

pub async fn get(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<CsvUploadRow>> {
    let sql = format!("SELECT {META_COLS} FROM csv_uploads WHERE id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_row).transpose()
}

pub async fn get_for_update(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<CsvUploadRow>> {
    let sql = format!("SELECT {META_COLS} FROM csv_uploads WHERE id = $1 FOR UPDATE");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_row).transpose()
}

pub async fn get_for_update_with_data(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<CsvUploadWithData>> {
    let sql = format!("SELECT {META_COLS}, raw_csv FROM csv_uploads WHERE id = $1 FOR UPDATE");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref()
        .map(|r| {
            let upload = from_row(r)?;
            let raw_csv: Option<Vec<u8>> = r.get("raw_csv");
            Ok(CsvUploadWithData { upload, raw_csv })
        })
        .transpose()
}

pub async fn list(tx: &mut Tx, status: Option<CsvUploadStatus>) -> anyhow::Result<Vec<CsvUploadRow>> {
    let sql = format!(
        "SELECT {META_COLS}
         FROM csv_uploads
         WHERE ($1::text IS NULL OR status = $1)
         ORDER BY created_at DESC, id DESC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(status.map(CsvUploadStatus::as_str))
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(from_row).collect()
}

pub async fn mark_imported(
    tx: &mut Tx,
    id: Uuid,
    grouping_mode: GroupingMode,
    entry_count: i32,
    imported_count: i32,
    skipped_count: i32,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<CsvUploadRow>> {
    let sql = format!(
        "UPDATE csv_uploads
         SET status = 'imported',
             grouping_mode = $2,
             entry_count = $3,
             imported_count = $4,
             skipped_count = $5,
             updated_at = $6
         WHERE id = $1 AND status = 'pending'
         RETURNING {META_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(grouping_mode.as_str())
        .bind(entry_count)
        .bind(imported_count)
        .bind(skipped_count)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_row).transpose()
}

pub async fn mark_cancelled(tx: &mut Tx, id: Uuid, now: DateTime<Utc>) -> anyhow::Result<Option<CsvUploadRow>> {
    let sql = format!(
        "UPDATE csv_uploads
         SET status = 'cancelled', updated_at = $2
         WHERE id = $1 AND status = 'pending'
         RETURNING {META_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_row).transpose()
}

pub async fn provenance_for(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<CsvUploadProvenance>> {
    let row = sqlx::query("SELECT id, filename, created_at FROM csv_uploads WHERE id = $1")
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(row.map(|r| CsvUploadProvenance {
        id: r.get("id"),
        filename: r.get("filename"),
        uploaded_at: r.get("created_at"),
    }))
}

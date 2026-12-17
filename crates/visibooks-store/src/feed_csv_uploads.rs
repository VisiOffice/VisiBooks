//! Bank feed CSV upload session storage.
//!
//! Every query runs inside a company-scoped [`Tx`] protected by forced
//! row-level security.

use std::collections::HashSet;

use chrono::{DateTime, NaiveDate, Utc};
use serde::Serialize;
use serde_json::Value;
use sqlx::{Acquire, Row};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::feed_csv::FeedCsvUploadStatus;

use crate::Tx;

const COLS: &str = "id, feed_account_id, created_by, prior_upload_id, csv_blob_key, filename, \
    sha256, byte_size, status, column_mapping, row_count, imported_count, duplicate_count, \
    error_count, min_date, max_date, confirm_digest, normalized_sha256, normalized_blob_key, \
    created_at, updated_at";

/// Persisted bank feed CSV upload session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FeedCsvUploadRow {
    pub id: Uuid,
    pub feed_account_id: Uuid,
    pub created_by: Option<Uuid>,
    pub prior_upload_id: Option<Uuid>,
    pub csv_blob_key: Option<String>,
    pub filename: String,
    pub sha256: String,
    pub byte_size: i64,
    pub status: FeedCsvUploadStatus,
    pub column_mapping: Value,
    pub row_count: i32,
    pub imported_count: i32,
    pub duplicate_count: i32,
    pub error_count: i32,
    pub min_date: Option<NaiveDate>,
    pub max_date: Option<NaiveDate>,
    pub confirm_digest: Option<String>,
    pub normalized_sha256: Option<String>,
    pub normalized_blob_key: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Summary date range of a prior imported CSV upload for overlap awareness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PriorUploadRange {
    pub id: Uuid,
    pub filename: String,
    pub min_date: NaiveDate,
    pub max_date: NaiveDate,
    pub created_at: DateTime<Utc>,
}

/// Parameters for creating a new `previewed` upload session.
pub struct NewFeedCsvUpload<'a> {
    pub id: Uuid,
    pub feed_account_id: Uuid,
    pub created_by: Option<Uuid>,
    pub prior_upload_id: Option<Uuid>,
    pub csv_blob_key: Option<&'a str>,
    pub filename: &'a str,
    pub sha256: &'a str,
    pub byte_size: i64,
    pub column_mapping: &'a Value,
    pub row_count: i32,
}

/// Parameters for marking a `previewed` session `imported`.
pub struct MarkImported<'a> {
    pub imported_count: i32,
    pub duplicate_count: i32,
    pub error_count: i32,
    pub min_date: Option<NaiveDate>,
    pub max_date: Option<NaiveDate>,
    pub confirm_digest: &'a str,
    pub normalized_sha256: &'a str,
    pub normalized_blob_key: &'a str,
}

/// Outcome of inserting a new preview session.
#[derive(Debug)]
pub enum CreatePreviewOutcome {
    Created(FeedCsvUploadRow),
    /// Concurrent caller created an active `previewed` row for the same
    /// `(feed_account_id, sha256)` first.
    ExistingPreviewed(FeedCsvUploadRow),
}

fn from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<FeedCsvUploadRow> {
    let raw_status: &str = r.get("status");
    let status = FeedCsvUploadStatus::parse(raw_status)
        .ok_or_else(|| anyhow::anyhow!("invalid feed_csv_uploads.status in db: {raw_status}"))?;
    Ok(FeedCsvUploadRow {
        id: r.get("id"),
        feed_account_id: r.get("feed_account_id"),
        created_by: r.get("created_by"),
        prior_upload_id: r.get("prior_upload_id"),
        csv_blob_key: r.get("csv_blob_key"),
        filename: r.get("filename"),
        sha256: r.get("sha256"),
        byte_size: r.get("byte_size"),
        status,
        column_mapping: r.get("column_mapping"),
        row_count: r.get("row_count"),
        imported_count: r.get("imported_count"),
        duplicate_count: r.get("duplicate_count"),
        error_count: r.get("error_count"),
        min_date: r.get("min_date"),
        max_date: r.get("max_date"),
        confirm_digest: r.get("confirm_digest"),
        normalized_sha256: r.get("normalized_sha256"),
        normalized_blob_key: r.get("normalized_blob_key"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

/// Finds an active `previewed` upload session for `(feed_account_id, sha256)`.
pub async fn find_previewed_by_feed_and_sha256(
    tx: &mut Tx,
    feed_account_id: Uuid,
    sha256: &str,
) -> anyhow::Result<Option<FeedCsvUploadRow>> {
    let sql = format!(
        "SELECT {COLS} FROM feed_csv_uploads
         WHERE feed_account_id = $1 AND sha256 = $2 AND status = 'previewed'
         LIMIT 1"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(feed_account_id)
        .bind(sha256)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_row).transpose()
}

/// Finds the most recent prior upload session (of any status) for
/// `(feed_account_id, sha256)` so re-uploads link via `prior_upload_id`.
pub async fn find_latest_by_feed_and_sha256(
    tx: &mut Tx,
    feed_account_id: Uuid,
    sha256: &str,
) -> anyhow::Result<Option<FeedCsvUploadRow>> {
    let sql = format!(
        "SELECT {COLS} FROM feed_csv_uploads
         WHERE feed_account_id = $1 AND sha256 = $2
         ORDER BY created_at DESC, id DESC
         LIMIT 1"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(feed_account_id)
        .bind(sha256)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_row).transpose()
}

/// Inserts a new `previewed` session, handling concurrent duplicate preview
/// inserts on `(feed_account_id, sha256)` via a savepoint.
pub async fn create_preview(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewFeedCsvUpload<'_>,
    now: DateTime<Utc>,
) -> anyhow::Result<CreatePreviewOutcome> {
    let sql = format!(
        "INSERT INTO feed_csv_uploads (
             id, company_id, feed_account_id, created_by, prior_upload_id,
             csv_blob_key, filename, sha256, byte_size, status,
             column_mapping, row_count, imported_count, duplicate_count, error_count,
             created_at, updated_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, 'previewed', $10, $11, 0, 0, 0, $12, $12)
         RETURNING {COLS}"
    );

    let mut sp = tx.begin().await?;
    let res = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(new.id)
        .bind(company_id)
        .bind(new.feed_account_id)
        .bind(new.created_by)
        .bind(new.prior_upload_id)
        .bind(new.csv_blob_key)
        .bind(new.filename)
        .bind(new.sha256)
        .bind(new.byte_size)
        .bind(new.column_mapping)
        .bind(new.row_count)
        .bind(now)
        .fetch_one(&mut *sp)
        .await;

    match res {
        Ok(row) => {
            sp.commit().await?;
            Ok(CreatePreviewOutcome::Created(from_row(&row)?))
        }
        Err(sqlx::Error::Database(ref db_err))
            if db_err.code().as_deref() == Some("23505")
                && db_err.constraint() == Some("feed_csv_uploads_feed_sha256_previewed_unique") =>
        {
            sp.rollback().await?;
            let existing = find_previewed_by_feed_and_sha256(tx, new.feed_account_id, new.sha256)
                .await?
                .ok_or_else(|| anyhow::anyhow!("concurrent previewed feed_csv_upload vanished"))?;
            Ok(CreatePreviewOutcome::ExistingPreviewed(existing))
        }
        Err(err) => {
            sp.rollback().await.ok();
            Err(err.into())
        }
    }
}

/// Refreshes metadata on an already-active `previewed` session when the same
/// file is previewed again before confirmation.
#[allow(clippy::too_many_arguments)]
pub async fn refresh_preview(
    tx: &mut Tx,
    id: Uuid,
    filename: &str,
    csv_blob_key: &str,
    byte_size: i64,
    column_mapping: &Value,
    row_count: i32,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<FeedCsvUploadRow>> {
    let sql = format!(
        "UPDATE feed_csv_uploads
         SET filename = $2,
             csv_blob_key = $3,
             byte_size = $4,
             column_mapping = $5,
             row_count = $6,
             updated_at = $7
         WHERE id = $1 AND status = 'previewed'
         RETURNING {COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(filename)
        .bind(csv_blob_key)
        .bind(byte_size)
        .bind(column_mapping)
        .bind(row_count)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_row).transpose()
}

pub async fn get(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<FeedCsvUploadRow>> {
    let sql = format!("SELECT {COLS} FROM feed_csv_uploads WHERE id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_row).transpose()
}

pub async fn get_for_update(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<FeedCsvUploadRow>> {
    let sql = format!("SELECT {COLS} FROM feed_csv_uploads WHERE id = $1 FOR UPDATE");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_row).transpose()
}

pub async fn list(
    tx: &mut Tx,
    feed_account_id: Option<Uuid>,
    status: Option<FeedCsvUploadStatus>,
    limit: usize,
) -> anyhow::Result<Vec<FeedCsvUploadRow>> {
    let sql = format!(
        "SELECT {COLS}
         FROM feed_csv_uploads
         WHERE ($1::uuid IS NULL OR feed_account_id = $1)
           AND ($2::text IS NULL OR status = $2)
         ORDER BY created_at DESC, id DESC
         LIMIT $3"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(feed_account_id)
        .bind(status.map(FeedCsvUploadStatus::as_str))
        .bind(i64::try_from(limit).unwrap_or(50))
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(from_row).collect()
}

/// Lists the most recent imported uploads on `feed_account_id` that have a
/// recorded date range, newest first (used for overlap awareness in preview).
pub async fn list_recent_imported_ranges(
    tx: &mut Tx,
    feed_account_id: Uuid,
    limit: usize,
) -> anyhow::Result<Vec<PriorUploadRange>> {
    let rows = sqlx::query(
        "SELECT id, filename, min_date, max_date, created_at
         FROM feed_csv_uploads
         WHERE feed_account_id = $1
           AND status = 'imported'
           AND min_date IS NOT NULL
           AND max_date IS NOT NULL
         ORDER BY created_at DESC, id DESC
         LIMIT $2",
    )
    .bind(feed_account_id)
    .bind(i64::try_from(limit).unwrap_or(5))
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| PriorUploadRange {
            id: r.get("id"),
            filename: r.get("filename"),
            min_date: r.get("min_date"),
            max_date: r.get("max_date"),
            created_at: r.get("created_at"),
        })
        .collect())
}

/// Transitions a `previewed` upload session to `imported`.
pub async fn mark_imported(
    tx: &mut Tx,
    id: Uuid,
    upd: MarkImported<'_>,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<FeedCsvUploadRow>> {
    let sql = format!(
        "UPDATE feed_csv_uploads
         SET status = 'imported',
             imported_count = $2,
             duplicate_count = $3,
             error_count = $4,
             min_date = $5,
             max_date = $6,
             confirm_digest = $7,
             normalized_sha256 = $8,
             normalized_blob_key = $9,
             updated_at = $10
         WHERE id = $1 AND status = 'previewed'
         RETURNING {COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(upd.imported_count)
        .bind(upd.duplicate_count)
        .bind(upd.error_count)
        .bind(upd.min_date)
        .bind(upd.max_date)
        .bind(upd.confirm_digest)
        .bind(upd.normalized_sha256)
        .bind(upd.normalized_blob_key)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_row).transpose()
}

// ── Feed-scoped dedupe lookup queries against imported_transactions ───────────

/// Returns the subset of `external_ids` that already exist on `feed_account_id`.
pub async fn existing_external_ids(
    tx: &mut Tx,
    feed_account_id: Uuid,
    external_ids: &[String],
) -> anyhow::Result<HashSet<String>> {
    if external_ids.is_empty() {
        return Ok(HashSet::new());
    }
    let rows = sqlx::query(
        "SELECT external_id
         FROM imported_transactions
         WHERE feed_account_id = $1 AND external_id = ANY($2)",
    )
    .bind(feed_account_id)
    .bind(external_ids)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.into_iter().map(|r| r.get("external_id")).collect())
}

/// Returns existing `(posted_on, amount_cents)` pairs on `feed_account_id` for
/// any date in `dates` (used for cross-source duplicate warnings).
pub async fn existing_date_amounts(
    tx: &mut Tx,
    feed_account_id: Uuid,
    dates: &[NaiveDate],
) -> anyhow::Result<HashSet<(NaiveDate, Cents)>> {
    if dates.is_empty() {
        return Ok(HashSet::new());
    }
    let rows = sqlx::query(
        "SELECT posted_on, amount_cents
         FROM imported_transactions
         WHERE feed_account_id = $1 AND posted_on = ANY($2)",
    )
    .bind(feed_account_id)
    .bind(dates)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            (
                r.get::<NaiveDate, _>("posted_on"),
                Cents(r.get::<i64, _>("amount_cents")),
            )
        })
        .collect())
}

/// Returns IDs of `imported_transactions` on `feed_account_id` matching any
/// fingerprint in `external_ids`, ordered deterministically by `id ASC`
/// (used for idempotent `confirm` replay).
pub async fn list_transaction_ids_by_external_ids(
    tx: &mut Tx,
    feed_account_id: Uuid,
    external_ids: &[String],
) -> anyhow::Result<Vec<Uuid>> {
    if external_ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query(
        "SELECT id
         FROM imported_transactions
         WHERE feed_account_id = $1 AND external_id = ANY($2)
         ORDER BY id ASC",
    )
    .bind(feed_account_id)
    .bind(external_ids)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.into_iter().map(|r| r.get("id")).collect())
}

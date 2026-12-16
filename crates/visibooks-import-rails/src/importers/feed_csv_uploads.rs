//! Imports Rails `books_feed_csv_uploads` into VisiBooks `feed_csv_uploads`.
//!
//! Runs after [`crate::importers::connections::FeedAccountsImporter`] and
//! [`crate::importers::people::PeopleImporter`] so `feed_account_id` and
//! `created_by` resolve through `import_id_map`. When a [`BlobCopier`] is
//! configured, both the raw CSV file (`csv_blob_key`, verified against `sha256`
//! and `MAX_FEED_CSV_BYTES`) and, when present, the normalized JSON artifact
//! (`normalized_blob_key`, verified against `normalized_sha256`) are copied
//! from legacy Rails storage into content-addressed VisiBooks blob keys.
//! Missing or mismatched blobs are flagged without aborting metadata import.

use std::collections::HashSet;
use std::sync::Arc;

use chrono::{DateTime, NaiveDate, Utc};
use serde_json::{Value, json};
use sqlx::{Acquire, Row};
use uuid::Uuid;
use visibooks_domain::feed_csv::{self, FeedCsvUploadStatus, MAX_FEED_CSV_BYTES};
use visibooks_store::import::UpsertOutcome;
use visibooks_store::new_id;

use crate::ImportContext;
use crate::blobs::{BlobCopier, CopyBlobRequest};
use crate::importers::connections::RAILS_TABLE_FEED_ACCOUNTS;
use crate::importers::people::RAILS_TABLE_USERS;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_FEED_CSV_UPLOADS: &str = "books_feed_csv_uploads";

fn translate_status(raw: i32) -> Option<FeedCsvUploadStatus> {
    Some(match raw {
        0 => FeedCsvUploadStatus::Previewed,
        1 => FeedCsvUploadStatus::Imported,
        2 => FeedCsvUploadStatus::Cancelled,
        _ => return None,
    })
}

#[derive(Default)]
pub struct FeedCsvUploadsImporter {
    copier: Option<Arc<dyn BlobCopier>>,
}

impl FeedCsvUploadsImporter {
    /// Creates an importer that imports metadata rows without copying blobs.
    pub fn new() -> Self {
        Self { copier: None }
    }

    /// Creates an importer that copies original CSV files and normalized JSON
    /// artifacts through `copier` (skipped during `--dry-run`).
    pub fn with_copier(copier: Arc<dyn BlobCopier>) -> Self {
        Self { copier: Some(copier) }
    }
}

impl TableImporter for FeedCsvUploadsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_FEED_CSV_UPLOADS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_FEED_CSV_UPLOADS);

            if !cx.rails_table_exists(RAILS_TABLE_FEED_CSV_UPLOADS).await? {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT id, feed_account_id, created_by_user_id, csv_blob_key, filename, sha256,
                        status, column_mapping, row_count, imported_count, duplicate_count,
                        error_count, min_date, max_date, confirm_digest, normalized_sha256,
                        normalized_blob_key,
                        archived_at::timestamptz AS archived_at,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_feed_csv_uploads
                 WHERE owner_type = $1 AND owner_id = $2
                 ORDER BY created_at ASC, id ASC",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            if rows.is_empty() {
                return Ok(outcome);
            }

            let user_map = cx.load_id_map(RAILS_TABLE_USERS).await?;
            let feed_map = cx.load_id_map(RAILS_TABLE_FEED_ACCOUNTS).await?;
            let existing_map = cx.load_id_map(RAILS_TABLE_FEED_CSV_UPLOADS).await?;
            let mut copied_keys_in_run: HashSet<String> = HashSet::new();

            for row in &rows {
                let rails_id: i64 = row.get("id");
                let rails_feed_account_id: i64 = row.get("feed_account_id");
                let rails_creator_id: Option<i64> = row.get("created_by_user_id");
                let raw_csv_blob_key: Option<String> = row.get("csv_blob_key");
                let raw_filename: String = row.get("filename");
                let raw_sha256: String = row.get("sha256");
                let raw_status: i32 = row.get("status");
                let column_mapping: Value = row
                    .get::<Option<Value>, _>("column_mapping")
                    .unwrap_or_else(|| json!({}));
                let row_count: i32 = row.get::<Option<i32>, _>("row_count").unwrap_or(0);
                let imported_count: i32 = row.get::<Option<i32>, _>("imported_count").unwrap_or(0);
                let duplicate_count: i32 = row.get::<Option<i32>, _>("duplicate_count").unwrap_or(0);
                let error_count: i32 = row.get::<Option<i32>, _>("error_count").unwrap_or(0);
                let min_date: Option<NaiveDate> = row.get("min_date");
                let max_date: Option<NaiveDate> = row.get("max_date");
                let raw_confirm_digest: Option<String> = row.get("confirm_digest");
                let raw_normalized_sha256: Option<String> = row.get("normalized_sha256");
                let raw_normalized_blob_key: Option<String> = row.get("normalized_blob_key");
                let archived_at: Option<DateTime<Utc>> = row.get("archived_at");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let Some(feed_account_id) = feed_map.get(&rails_feed_account_id).copied() else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unmapped_feed_account",
                        format!(
                            "Rails feed_csv_upload {rails_id} references books_feed_accounts id {rails_feed_account_id} \
                             which is not in import_id_map; skipped"
                        ),
                    );
                    continue;
                };

                let Some(status) = translate_status(raw_status) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_status",
                        format!("Rails feed_csv_upload {rails_id} has unknown status {raw_status}; skipped"),
                    );
                    continue;
                };

                let filename = raw_filename.trim().to_owned();
                if filename.is_empty() || filename.chars().count() > 255 {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_upload",
                        format!("Rails feed_csv_upload {rails_id} has invalid filename {raw_filename:?}; skipped"),
                    );
                    continue;
                }

                let Some(sha256) = feed_csv::normalize_sha256(&raw_sha256) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_sha256",
                        format!("Rails feed_csv_upload {rails_id} has invalid sha256 {raw_sha256:?}; skipped"),
                    );
                    continue;
                };

                if row_count < 0 || imported_count < 0 || duplicate_count < 0 || error_count < 0 {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "negative_count",
                        format!("Rails feed_csv_upload {rails_id} has negative counts; skipped"),
                    );
                    continue;
                }

                if let (Some(lo), Some(hi)) = (min_date, max_date)
                    && lo > hi
                {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_date_range",
                        format!("Rails feed_csv_upload {rails_id} has min_date {lo} > max_date {hi}; skipped"),
                    );
                    continue;
                }

                let confirm_digest = match raw_confirm_digest.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    None => None,
                    Some(raw) => match feed_csv::normalize_sha256(raw) {
                        Some(norm) => Some(norm),
                        None => {
                            outcome.flag(
                                rails_id,
                                "invalid_confirm_digest",
                                format!(
                                    "Rails feed_csv_upload {rails_id} has invalid confirm_digest {raw:?}; set to null"
                                ),
                            );
                            None
                        }
                    },
                };

                let normalized_sha256 = match raw_normalized_sha256
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    None => None,
                    Some(raw) => match feed_csv::normalize_sha256(raw) {
                        Some(norm) => Some(norm),
                        None => {
                            outcome.flag(
                                    rails_id,
                                    "invalid_normalized_sha256",
                                    format!(
                                        "Rails feed_csv_upload {rails_id} has invalid normalized_sha256 {raw:?}; set to null"
                                    ),
                                );
                            None
                        }
                    },
                };

                let created_by = match rails_creator_id {
                    Some(uid) => match user_map.get(&uid).copied() {
                        Some(pid) => Some(pid),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_creator",
                                format!(
                                    "Rails feed_csv_upload {rails_id} references user {uid} \
                                     which was not found in imported users; created_by set to null"
                                ),
                            );
                            None
                        }
                    },
                    None => None,
                };

                let existing_uuid = existing_map.get(&rails_id).copied();
                let source_csv_key = raw_csv_blob_key.as_deref().map(str::trim).filter(|s| !s.is_empty());
                let source_norm_key = raw_normalized_blob_key
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());

                let mut newly_copied_this_row: Vec<(Arc<dyn BlobCopier>, String)> = Vec::new();
                let mut pending_flags: Vec<(&'static str, String)> = Vec::new();

                let mut sp = cx.target_tx.begin().await?;
                let res: anyhow::Result<UpsertOutcome> = async {
                    if let Some(id) = existing_uuid {
                        let current = sqlx::query(
                            "SELECT feed_account_id, created_by, csv_blob_key, filename, sha256,
                                    byte_size, status, column_mapping, row_count, imported_count,
                                    duplicate_count, error_count, min_date, max_date, confirm_digest,
                                    normalized_sha256, normalized_blob_key
                             FROM feed_csv_uploads WHERE id = $1",
                        )
                        .bind(id)
                        .fetch_optional(&mut *sp)
                        .await?;

                        if let Some(cur) = current {
                            let cur_feed_account_id: Uuid = cur.get("feed_account_id");
                            let cur_creator: Option<Uuid> = cur.get("created_by");
                            let cur_csv_key: Option<String> = cur.get("csv_blob_key");
                            let cur_filename: String = cur.get("filename");
                            let cur_sha256: String = cur.get("sha256");
                            let cur_byte_size: i64 = cur.get("byte_size");
                            let cur_status: String = cur.get("status");
                            let cur_mapping: Value = cur.get("column_mapping");
                            let cur_rows: i32 = cur.get("row_count");
                            let cur_imported: i32 = cur.get("imported_count");
                            let cur_dup: i32 = cur.get("duplicate_count");
                            let cur_err: i32 = cur.get("error_count");
                            let cur_min_date: Option<NaiveDate> = cur.get("min_date");
                            let cur_max_date: Option<NaiveDate> = cur.get("max_date");
                            let cur_digest: Option<String> = cur.get("confirm_digest");
                            let cur_norm_sha: Option<String> = cur.get("normalized_sha256");
                            let cur_norm_key: Option<String> = cur.get("normalized_blob_key");

                            let (next_csv_key, next_byte_size) = if cur_csv_key.is_none() && !cx.dry_run {
                                copy_csv_blob(
                                    self.copier.as_ref(),
                                    cx.company_id,
                                    rails_id,
                                    source_csv_key,
                                    &sha256,
                                    archived_at.is_some(),
                                    &copied_keys_in_run,
                                    &mut newly_copied_this_row,
                                    &mut pending_flags,
                                )
                                .await?
                            } else {
                                (cur_csv_key.clone(), cur_byte_size)
                            };

                            let next_norm_key = if cur_norm_key.is_none() && !cx.dry_run {
                                copy_normalized_blob(
                                    self.copier.as_ref(),
                                    cx.company_id,
                                    rails_id,
                                    source_norm_key,
                                    normalized_sha256.as_deref(),
                                    archived_at.is_some(),
                                    &copied_keys_in_run,
                                    &mut newly_copied_this_row,
                                    &mut pending_flags,
                                )
                                .await
                            } else {
                                cur_norm_key.clone()
                            };

                            let unchanged = cur_feed_account_id == feed_account_id
                                && cur_creator == created_by
                                && cur_csv_key == next_csv_key
                                && cur_filename == filename
                                && cur_sha256 == sha256
                                && cur_byte_size == next_byte_size
                                && cur_status == status.as_str()
                                && cur_mapping == column_mapping
                                && cur_rows == row_count
                                && cur_imported == imported_count
                                && cur_dup == duplicate_count
                                && cur_err == error_count
                                && cur_min_date == min_date
                                && cur_max_date == max_date
                                && cur_digest == confirm_digest
                                && cur_norm_sha == normalized_sha256
                                && cur_norm_key == next_norm_key;

                            if unchanged {
                                return Ok(UpsertOutcome::Unchanged);
                            }

                            sqlx::query(
                                "UPDATE feed_csv_uploads
                                 SET feed_account_id = $2, created_by = $3, csv_blob_key = $4,
                                     filename = $5, sha256 = $6, byte_size = $7, status = $8,
                                     column_mapping = $9, row_count = $10, imported_count = $11,
                                     duplicate_count = $12, error_count = $13, min_date = $14,
                                     max_date = $15, confirm_digest = $16, normalized_sha256 = $17,
                                     normalized_blob_key = $18, updated_at = $19
                                 WHERE id = $1",
                            )
                            .bind(id)
                            .bind(feed_account_id)
                            .bind(created_by)
                            .bind(next_csv_key.as_deref())
                            .bind(&filename)
                            .bind(&sha256)
                            .bind(next_byte_size)
                            .bind(status.as_str())
                            .bind(&column_mapping)
                            .bind(row_count)
                            .bind(imported_count)
                            .bind(duplicate_count)
                            .bind(error_count)
                            .bind(min_date)
                            .bind(max_date)
                            .bind(confirm_digest.as_deref())
                            .bind(normalized_sha256.as_deref())
                            .bind(next_norm_key.as_deref())
                            .bind(updated_at)
                            .execute(&mut *sp)
                            .await?;

                            return Ok(UpsertOutcome::Updated);
                        }
                    }

                    let id = existing_uuid.unwrap_or_else(new_id);
                    let (csv_blob_key, byte_size) = if !cx.dry_run {
                        copy_csv_blob(
                            self.copier.as_ref(),
                            cx.company_id,
                            rails_id,
                            source_csv_key,
                            &sha256,
                            archived_at.is_some(),
                            &copied_keys_in_run,
                            &mut newly_copied_this_row,
                            &mut pending_flags,
                        )
                        .await?
                    } else {
                        (None, 0)
                    };

                    let normalized_blob_key = if !cx.dry_run {
                        copy_normalized_blob(
                            self.copier.as_ref(),
                            cx.company_id,
                            rails_id,
                            source_norm_key,
                            normalized_sha256.as_deref(),
                            archived_at.is_some(),
                            &copied_keys_in_run,
                            &mut newly_copied_this_row,
                            &mut pending_flags,
                        )
                        .await
                    } else {
                        None
                    };

                    sqlx::query(
                        "INSERT INTO feed_csv_uploads (
                             id, company_id, feed_account_id, created_by, prior_upload_id,
                             csv_blob_key, filename, sha256, byte_size, status, column_mapping,
                             row_count, imported_count, duplicate_count, error_count,
                             min_date, max_date, confirm_digest, normalized_sha256,
                             normalized_blob_key, created_at, updated_at
                         ) VALUES (
                             $1, $2, $3, $4, NULL, $5, $6, $7, $8, $9, $10,
                             $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21
                         )",
                    )
                    .bind(id)
                    .bind(cx.company_id)
                    .bind(feed_account_id)
                    .bind(created_by)
                    .bind(csv_blob_key.as_deref())
                    .bind(&filename)
                    .bind(&sha256)
                    .bind(byte_size)
                    .bind(status.as_str())
                    .bind(&column_mapping)
                    .bind(row_count)
                    .bind(imported_count)
                    .bind(duplicate_count)
                    .bind(error_count)
                    .bind(min_date)
                    .bind(max_date)
                    .bind(confirm_digest.as_deref())
                    .bind(normalized_sha256.as_deref())
                    .bind(normalized_blob_key.as_deref())
                    .bind(created_at)
                    .bind(updated_at)
                    .execute(&mut *sp)
                    .await?;

                    sqlx::query(
                        "INSERT INTO import_id_map (company_id, rails_table, rails_id, new_id, imported_at)
                         VALUES ($1, $2, $3, $4, $5)
                         ON CONFLICT (company_id, rails_table, rails_id) DO NOTHING",
                    )
                    .bind(cx.company_id)
                    .bind(RAILS_TABLE_FEED_CSV_UPLOADS)
                    .bind(rails_id)
                    .bind(id)
                    .bind(cx.now)
                    .execute(&mut *sp)
                    .await?;

                    Ok(UpsertOutcome::Inserted)
                }
                .await;

                for (code, msg) in pending_flags {
                    outcome.flag(rails_id, code, msg);
                }

                match res {
                    Ok(upsert) => {
                        sp.commit().await?;
                        for (copier, key) in newly_copied_this_row {
                            copied_keys_in_run.insert(key.clone());
                            cx.defer_blob_delete_on_rollback(copier, key);
                        }
                        outcome.record_upsert(upsert);
                    }
                    Err(e) => {
                        sp.rollback().await?;
                        for (copier, key) in newly_copied_this_row {
                            let _ = copier.delete_blob(&key).await;
                        }
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "upsert_failed",
                            format!("failed to import Rails feed_csv_upload {rails_id}: {e}"),
                        );
                    }
                }
            }

            Ok(outcome)
        })
    }
}

#[allow(clippy::too_many_arguments)]
async fn copy_csv_blob(
    copier: Option<&Arc<dyn BlobCopier>>,
    company_id: Uuid,
    rails_id: i64,
    source_key: Option<&str>,
    sha256: &str,
    archived: bool,
    already_copied: &HashSet<String>,
    newly_copied: &mut Vec<(Arc<dyn BlobCopier>, String)>,
    flags: &mut Vec<(&'static str, String)>,
) -> anyhow::Result<(Option<String>, i64)> {
    let Some(copier) = copier else {
        return Ok((None, 0));
    };
    let Some(src) = source_key else {
        flags.push((
            "empty_source_blob_key",
            format!("Rails feed_csv_upload {rails_id} has a blank csv_blob_key; imported metadata only"),
        ));
        return Ok((None, 0));
    };
    let dest_key = feed_csv::raw_blob_key(company_id, sha256);
    let req = CopyBlobRequest {
        source_key: src,
        archived,
        dest_key: &dest_key,
        content_type: "text/csv",
        expected_sha256: sha256,
        expected_byte_size: None,
        max_bytes: Some(MAX_FEED_CSV_BYTES),
    };
    match copier.copy_blob(req).await {
        Ok(copied) => {
            let sz = i64::try_from(copied.byte_size)?;
            if !already_copied.contains(&dest_key) {
                newly_copied.push((copier.clone(), dest_key.clone()));
            }
            Ok((Some(dest_key), sz))
        }
        Err(err) => {
            flags.push((
                "blob_copy_failed",
                format!(
                    "Rails feed_csv_upload {rails_id} failed to copy csv blob {src:?}: {err}; imported metadata only"
                ),
            ));
            Ok((None, 0))
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn copy_normalized_blob(
    copier: Option<&Arc<dyn BlobCopier>>,
    company_id: Uuid,
    rails_id: i64,
    source_key: Option<&str>,
    normalized_sha256: Option<&str>,
    archived: bool,
    already_copied: &HashSet<String>,
    newly_copied: &mut Vec<(Arc<dyn BlobCopier>, String)>,
    flags: &mut Vec<(&'static str, String)>,
) -> Option<String> {
    let copier = copier?;
    let src = source_key?;
    let Some(norm_sha) = normalized_sha256 else {
        flags.push((
            "missing_normalized_sha256",
            format!(
                "Rails feed_csv_upload {rails_id} has normalized_blob_key {src:?} without a valid normalized_sha256; artifact not copied"
            ),
        ));
        return None;
    };
    let dest_key = feed_csv::normalized_blob_key(company_id, norm_sha);
    let req = CopyBlobRequest {
        source_key: src,
        archived,
        dest_key: &dest_key,
        content_type: "application/json",
        expected_sha256: norm_sha,
        expected_byte_size: None,
        max_bytes: None,
    };
    match copier.copy_blob(req).await {
        Ok(_) => {
            if !already_copied.contains(&dest_key) {
                newly_copied.push((copier.clone(), dest_key.clone()));
            }
            Some(dest_key)
        }
        Err(err) => {
            flags.push((
                "normalized_blob_copy_failed",
                format!(
                    "Rails feed_csv_upload {rails_id} failed to copy normalized artifact {src:?}: {err}; imported metadata only"
                ),
            ));
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_rails_statuses() {
        assert_eq!(translate_status(0), Some(FeedCsvUploadStatus::Previewed));
        assert_eq!(translate_status(1), Some(FeedCsvUploadStatus::Imported));
        assert_eq!(translate_status(2), Some(FeedCsvUploadStatus::Cancelled));
        assert_eq!(translate_status(3), None);
    }
}

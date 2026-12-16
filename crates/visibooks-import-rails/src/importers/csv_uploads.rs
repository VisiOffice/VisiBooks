//! Imports Rails `books_csv_uploads` into VisiBooks `csv_uploads`.
//!
//! Runs before [`crate::importers::journal_entries::JournalEntriesImporter`] so
//! imported journal entries can map their `csv_upload_id` foreign keys through
//! `import_id_map`. When a [`BlobCopier`] is configured, each upload's raw CSV
//! file is copied from legacy Rails object storage (`csv_blob_key`) into the
//! target VisiBooks blob store (verified against `sha256` and `MAX_CSV_BYTES`)
//! and stored under `blob_key` with `raw_csv = NULL`. If no copier is
//! configured, or if a source file is missing or mismatched, the metadata row
//! is still imported with `blob_key = NULL` and `byte_size = 0` so linked
//! journal entries preserve their provenance (missing/mismatched files are
//! flagged without aborting).

use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{Acquire, Row};
use uuid::Uuid;
use visibooks_domain::csv_import::{self, CsvUploadStatus, GroupingMode, MAX_CSV_BYTES};
use visibooks_store::import::UpsertOutcome;
use visibooks_store::new_id;

use crate::ImportContext;
use crate::blobs::{BlobCopier, CopyBlobRequest};
use crate::importers::people::RAILS_TABLE_USERS;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_CSV_UPLOADS: &str = "books_csv_uploads";

fn translate_status(raw: i32) -> Option<CsvUploadStatus> {
    Some(match raw {
        0 => CsvUploadStatus::Pending,   // Rails `previewed`
        1 => CsvUploadStatus::Imported,  // Rails `imported`
        2 => CsvUploadStatus::Cancelled, // Rails `cancelled`
        _ => return None,
    })
}

fn infer_grouping_mode(column_mapping: &Value) -> GroupingMode {
    if column_mapping
        .as_object()
        .is_some_and(|m| m.get("entry_id").is_some_and(|v| !v.is_null()))
    {
        GroupingMode::EntryId
    } else {
        GroupingMode::SequentialBalance
    }
}

#[derive(Default)]
pub struct CsvUploadsImporter {
    copier: Option<Arc<dyn BlobCopier>>,
}

impl CsvUploadsImporter {
    /// Creates an importer that imports metadata rows without copying CSV blobs.
    pub fn new() -> Self {
        Self { copier: None }
    }

    /// Creates an importer that copies each CSV upload's raw file through
    /// `copier` (skipped during `--dry-run`).
    pub fn with_copier(copier: Arc<dyn BlobCopier>) -> Self {
        Self { copier: Some(copier) }
    }
}

impl TableImporter for CsvUploadsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_CSV_UPLOADS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_CSV_UPLOADS);

            if !cx.rails_table_exists(RAILS_TABLE_CSV_UPLOADS).await? {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT id, created_by_user_id, csv_blob_key, filename, sha256, status,
                        column_mapping, row_count, entry_count, imported_count, skipped_count,
                        archived_at::timestamptz AS archived_at,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_csv_uploads
                 WHERE owner_type = $1 AND owner_id = $2
                 ORDER BY id",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            if rows.is_empty() {
                return Ok(outcome);
            }

            let user_map = cx.load_id_map(RAILS_TABLE_USERS).await?;
            let existing_map = cx.load_id_map(RAILS_TABLE_CSV_UPLOADS).await?;

            for row in &rows {
                let rails_id: i64 = row.get("id");
                let rails_creator_id: Option<i64> = row.get("created_by_user_id");
                let raw_csv_blob_key: Option<String> = row.get("csv_blob_key");
                let filename: String = row.get("filename");
                let sha256: String = row.get("sha256");
                let raw_status: i32 = row.get("status");
                let column_mapping: Value = row
                    .get::<Option<Value>, _>("column_mapping")
                    .unwrap_or_else(|| json!({}));
                let row_count: i32 = row.get::<Option<i32>, _>("row_count").unwrap_or(0);
                let entry_count: i32 = row.get::<Option<i32>, _>("entry_count").unwrap_or(0);
                let imported_count: i32 = row.get::<Option<i32>, _>("imported_count").unwrap_or(0);
                let skipped_count: i32 = row.get::<Option<i32>, _>("skipped_count").unwrap_or(0);
                let archived_at: Option<DateTime<Utc>> = row.get("archived_at");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let Some(status) = translate_status(raw_status) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_status",
                        format!("Rails csv_upload {rails_id} has unknown status {raw_status}; skipped"),
                    );
                    continue;
                };

                if filename.trim().is_empty() || sha256.trim().is_empty() {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_upload",
                        format!("Rails csv_upload {rails_id} has blank filename or sha256; skipped"),
                    );
                    continue;
                }

                if row_count < 0 || entry_count < 0 || imported_count < 0 || skipped_count < 0 {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "negative_count",
                        format!("Rails csv_upload {rails_id} has negative counts; skipped"),
                    );
                    continue;
                }

                let created_by = match rails_creator_id {
                    Some(uid) => match user_map.get(&uid).copied() {
                        Some(pid) => Some(pid),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_creator",
                                format!(
                                    "Rails csv_upload {rails_id} references user {uid} \
                                     which was not found in imported users; created_by set to null"
                                ),
                            );
                            None
                        }
                    },
                    None => None,
                };

                let grouping_mode = infer_grouping_mode(&column_mapping);
                let existing_uuid = existing_map.get(&rails_id).copied();
                let source_key = raw_csv_blob_key.as_deref().map(str::trim).filter(|s| !s.is_empty());

                // Track any blob written during this row's savepoint so we can
                // delete it immediately on savepoint rollback or register it
                // for transaction-level rollback cleanup on commit.
                let mut copied_this_row: Option<(Arc<dyn BlobCopier>, String)> = None;
                let mut pending_flag: Option<(&'static str, String)> = None;

                let mut sp = cx.target_tx.begin().await?;
                let res: anyhow::Result<UpsertOutcome> = async {
                    if let Some(id) = existing_uuid {
                        let current = sqlx::query(
                            "SELECT created_by, filename, sha256, byte_size, blob_key,
                                    row_count, entry_count, imported_count, skipped_count,
                                    status, column_mapping, grouping_mode
                             FROM csv_uploads WHERE id = $1",
                        )
                        .bind(id)
                        .fetch_optional(&mut *sp)
                        .await?;

                        if let Some(cur) = current {
                            let cur_creator: Option<Uuid> = cur.get("created_by");
                            let cur_filename: String = cur.get("filename");
                            let cur_sha256: String = cur.get("sha256");
                            let cur_byte_size: i64 = cur.get("byte_size");
                            let cur_blob_key: Option<String> = cur.get("blob_key");
                            let cur_rows: i32 = cur.get("row_count");
                            let cur_entries: i32 = cur.get("entry_count");
                            let cur_imported: i32 = cur.get("imported_count");
                            let cur_skipped: i32 = cur.get("skipped_count");
                            let cur_status: String = cur.get("status");
                            let cur_mapping: Value = cur.get("column_mapping");
                            let cur_mode: String = cur.get("grouping_mode");

                            let (next_blob_key, next_byte_size) = if cur_blob_key.is_none() && !cx.dry_run {
                                if let Some(copier) = &self.copier {
                                    if let Some(src) = source_key {
                                        let dest_key = csv_import::blob_key(cx.company_id, id);
                                        let req = CopyBlobRequest {
                                            source_key: src,
                                            archived: archived_at.is_some(),
                                            dest_key: &dest_key,
                                            content_type: "text/csv",
                                            expected_sha256: &sha256,
                                            expected_byte_size: None,
                                            max_bytes: Some(MAX_CSV_BYTES),
                                        };
                                        match copier.copy_blob(req).await {
                                            Ok(copied) => {
                                                let sz = i64::try_from(copied.byte_size)?;
                                                copied_this_row = Some((copier.clone(), dest_key.clone()));
                                                (Some(dest_key), sz)
                                            }
                                            Err(err) => {
                                                pending_flag = Some((
                                                    "blob_copy_failed",
                                                    format!(
                                                        "Rails csv_upload {rails_id} failed to copy blob {src:?}: {err}"
                                                    ),
                                                ));
                                                (None, cur_byte_size)
                                            }
                                        }
                                    } else {
                                        pending_flag = Some((
                                            "empty_source_blob_key",
                                            format!("Rails csv_upload {rails_id} has a blank csv_blob_key"),
                                        ));
                                        (None, cur_byte_size)
                                    }
                                } else {
                                    (cur_blob_key.clone(), cur_byte_size)
                                }
                            } else {
                                (cur_blob_key.clone(), cur_byte_size)
                            };

                            let unchanged = cur_creator == created_by
                                && cur_filename == filename
                                && cur_sha256 == sha256
                                && cur_byte_size == next_byte_size
                                && cur_blob_key == next_blob_key
                                && cur_rows == row_count
                                && cur_entries == entry_count
                                && cur_imported == imported_count
                                && cur_skipped == skipped_count
                                && cur_status == status.as_str()
                                && cur_mapping == column_mapping
                                && cur_mode == grouping_mode.as_str();

                            if unchanged {
                                return Ok(UpsertOutcome::Unchanged);
                            }

                            sqlx::query(
                                "UPDATE csv_uploads
                                 SET created_by = $2, filename = $3, sha256 = $4,
                                     byte_size = $5, blob_key = $6,
                                     row_count = $7, entry_count = $8, imported_count = $9,
                                     skipped_count = $10, status = $11, column_mapping = $12,
                                     grouping_mode = $13, updated_at = $14
                                 WHERE id = $1",
                            )
                            .bind(id)
                            .bind(created_by)
                            .bind(&filename)
                            .bind(&sha256)
                            .bind(next_byte_size)
                            .bind(next_blob_key.as_deref())
                            .bind(row_count)
                            .bind(entry_count)
                            .bind(imported_count)
                            .bind(skipped_count)
                            .bind(status.as_str())
                            .bind(&column_mapping)
                            .bind(grouping_mode.as_str())
                            .bind(updated_at)
                            .execute(&mut *sp)
                            .await?;

                            return Ok(UpsertOutcome::Updated);
                        }
                    }

                    let id = existing_uuid.unwrap_or_else(new_id);
                    let (blob_key, byte_size) = if !cx.dry_run {
                        if let Some(copier) = &self.copier {
                            if let Some(src) = source_key {
                                let dest_key = csv_import::blob_key(cx.company_id, id);
                                let req = CopyBlobRequest {
                                    source_key: src,
                                    archived: archived_at.is_some(),
                                    dest_key: &dest_key,
                                    content_type: "text/csv",
                                    expected_sha256: &sha256,
                                    expected_byte_size: None,
                                    max_bytes: Some(MAX_CSV_BYTES),
                                };
                                match copier.copy_blob(req).await {
                                    Ok(copied) => {
                                        let sz = i64::try_from(copied.byte_size)?;
                                        copied_this_row = Some((copier.clone(), dest_key.clone()));
                                        (Some(dest_key), sz)
                                    }
                                    Err(err) => {
                                        pending_flag = Some((
                                            "blob_copy_failed",
                                            format!(
                                                "Rails csv_upload {rails_id} failed to copy blob {src:?}: {err}; \
                                                 imported metadata only"
                                            ),
                                        ));
                                        (None, 0)
                                    }
                                }
                            } else {
                                pending_flag = Some((
                                    "empty_source_blob_key",
                                    format!(
                                        "Rails csv_upload {rails_id} has a blank csv_blob_key; imported metadata only"
                                    ),
                                ));
                                (None, 0)
                            }
                        } else {
                            (None, 0)
                        }
                    } else {
                        (None, 0)
                    };

                    sqlx::query(
                        "INSERT INTO csv_uploads (
                             id, company_id, created_by, filename, sha256, byte_size, blob_key, raw_csv,
                             row_count, entry_count, imported_count, skipped_count, status,
                             column_mapping, grouping_mode, created_at, updated_at
                         ) VALUES ($1, $2, $3, $4, $5, $6, $7, NULL, $8, $9, $10, $11, $12, $13, $14, $15, $16)",
                    )
                    .bind(id)
                    .bind(cx.company_id)
                    .bind(created_by)
                    .bind(&filename)
                    .bind(&sha256)
                    .bind(byte_size)
                    .bind(blob_key.as_deref())
                    .bind(row_count)
                    .bind(entry_count)
                    .bind(imported_count)
                    .bind(skipped_count)
                    .bind(status.as_str())
                    .bind(&column_mapping)
                    .bind(grouping_mode.as_str())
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
                    .bind(RAILS_TABLE_CSV_UPLOADS)
                    .bind(rails_id)
                    .bind(id)
                    .bind(cx.now)
                    .execute(&mut *sp)
                    .await?;

                    Ok(UpsertOutcome::Inserted)
                }
                .await;

                if let Some((code, msg)) = pending_flag {
                    outcome.flag(rails_id, code, msg);
                }

                match res {
                    Ok(upsert) => {
                        sp.commit().await?;
                        if let Some((copier, key)) = copied_this_row {
                            cx.defer_blob_delete_on_rollback(copier, key);
                        }
                        outcome.record_upsert(upsert);
                    }
                    Err(e) => {
                        sp.rollback().await?;
                        if let Some((copier, key)) = copied_this_row {
                            let _ = copier.delete_blob(&key).await;
                        }
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "upsert_failed",
                            format!("failed to import Rails csv_upload {rails_id}: {e}"),
                        );
                    }
                }
            }

            Ok(outcome)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_rails_statuses_and_infers_grouping_mode() {
        assert_eq!(translate_status(0), Some(CsvUploadStatus::Pending));
        assert_eq!(translate_status(1), Some(CsvUploadStatus::Imported));
        assert_eq!(translate_status(2), Some(CsvUploadStatus::Cancelled));
        assert_eq!(translate_status(3), None);

        assert_eq!(
            infer_grouping_mode(&json!({ "entry_id": 0, "date": 1 })),
            GroupingMode::EntryId
        );
        assert_eq!(
            infer_grouping_mode(&json!({ "date": 0, "account": 1 })),
            GroupingMode::SequentialBalance
        );
        assert_eq!(infer_grouping_mode(&json!({})), GroupingMode::SequentialBalance);
    }
}

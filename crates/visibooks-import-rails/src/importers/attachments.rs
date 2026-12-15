//! Imports Rails `books_attachments` rows for a company into VisiBooks
//! `attachments` and copies blobs through [`AttachmentBlobCopier`].
//!
//! Legacy Rails keys were derived from content hashes per record, so each
//! imported row receives a fresh UUIDv7 `id` and an attachment-id-keyed
//! destination `blob_key`. Copying blobs from the legacy Rails bucket (R2/B2)
//! requires bucket credentials, so blob copying is abstracted behind
//! [`AttachmentBlobCopier`]: callers with credentials pass
//! [`AttachmentsImporter::with_copier`], while [`AttachmentsImporter::new`]
//! (used by [`crate::default_importers`]) imports metadata rows and flags them
//! with `blob_copy_unconfigured`.

use std::fmt;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use sqlx::Row;
use visibooks_domain::attachment::{self, AllowedContentType, MAX_ATTACHMENT_BYTES, RecordType};
use visibooks_store::attachments::{self as store_attachments, NewAttachment};
use visibooks_store::new_id;

use crate::ImportContext;
use crate::importers::journal_entries::RAILS_TABLE_JOURNAL_ENTRIES;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_BOOKS_ATTACHMENTS: &str = "books_attachments";

/// Parameters passed to [`AttachmentBlobCopier::copy_blob`].
#[derive(Debug, Clone, Copy)]
pub struct CopyBlobRequest<'a> {
    /// Original Rails `books_attachments.blob_key`.
    pub source_key: &'a str,
    /// `true` when Rails `books_attachments.archived_at` was set (may reside in
    /// cold storage such as B2 rather than hot R2).
    pub archived: bool,
    /// Target VisiBooks attachment-id-keyed blob key.
    pub dest_key: &'a str,
    /// Validated MIME type for the destination object.
    pub content_type: &'a str,
    /// Expected lowercase 64-char hex SHA-256 of the blob bytes.
    pub expected_sha256: &'a str,
}

/// Errors returned when copying one legacy attachment blob.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlobCopyError {
    NotFound(String),
    ChecksumMismatch { expected: String, actual: String },
    Storage(String),
}

impl fmt::Display for BlobCopyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BlobCopyError::NotFound(key) => write!(f, "source blob not found: {key}"),
            BlobCopyError::ChecksumMismatch { expected, actual } => {
                write!(f, "checksum mismatch (expected {expected}, got {actual})")
            }
            BlobCopyError::Storage(msg) => write!(f, "blob storage error: {msg}"),
        }
    }
}

impl std::error::Error for BlobCopyError {}

/// Copies an attachment blob from the legacy Rails object store to the target
/// VisiBooks object store.
pub trait AttachmentBlobCopier: Send + Sync {
    fn copy_blob<'a>(&'a self, req: CopyBlobRequest<'a>) -> BoxFuture<'a, Result<(), BlobCopyError>>;
}

pub struct AttachmentsImporter {
    copier: Option<Arc<dyn AttachmentBlobCopier>>,
}

impl Default for AttachmentsImporter {
    fn default() -> Self {
        Self::new()
    }
}

impl AttachmentsImporter {
    /// Creates an importer that imports metadata rows and flags each row with
    /// `blob_copy_unconfigured` because no Rails bucket copier is attached.
    pub fn new() -> Self {
        Self { copier: None }
    }

    /// Creates an importer that copies every imported attachment's blob through
    /// `copier` (skipped during `--dry-run`).
    pub fn with_copier(copier: Arc<dyn AttachmentBlobCopier>) -> Self {
        Self { copier: Some(copier) }
    }
}

fn translate_attachable_type(raw: &str) -> Option<(RecordType, &'static str)> {
    match raw.trim() {
        "Books::JournalEntry" => Some((RecordType::JournalEntry, RAILS_TABLE_JOURNAL_ENTRIES)),
        _ => None,
    }
}

impl TableImporter for AttachmentsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_BOOKS_ATTACHMENTS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_BOOKS_ATTACHMENTS);
            if !cx.rails_table_exists(RAILS_TABLE_BOOKS_ATTACHMENTS).await? {
                return Ok(outcome);
            }

            let imported_attachments = cx.load_id_map(RAILS_TABLE_BOOKS_ATTACHMENTS).await?;
            let journal_entry_map = cx.load_id_map(RAILS_TABLE_JOURNAL_ENTRIES).await?;

            let rows = sqlx::query(
                "SELECT id, attachable_type, attachable_id, blob_key, sha256, filename,
                        content_type, file_size_bytes,
                        archived_at::timestamptz AS archived_at,
                        created_at::timestamptz AS created_at
                 FROM books_attachments
                 WHERE owner_type = $1 AND owner_id = $2
                 ORDER BY created_at ASC, id ASC",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            for row in rows {
                let rails_id: i64 = row.get("id");
                if imported_attachments.contains_key(&rails_id) {
                    outcome.record_skipped();
                    continue;
                }

                let raw_attachable_type: String = row.get("attachable_type");
                let rails_attachable_id: i64 = row.get("attachable_id");
                let raw_blob_key: String = row.get("blob_key");
                let raw_sha256: String = row.get("sha256");
                let raw_filename: String = row.get("filename");
                let raw_content_type: String = row.get("content_type");
                let file_size_bytes: i64 = row.get("file_size_bytes");
                let archived_at: Option<DateTime<Utc>> = row.get("archived_at");
                let created_at: DateTime<Utc> = row.get("created_at");

                let Some((record_type, parent_table)) = translate_attachable_type(&raw_attachable_type) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unsupported_attachable_type",
                        format!(
                            "Rails attachment {rails_id} targets unsupported attachable_type {raw_attachable_type:?}; skipped"
                        ),
                    );
                    continue;
                };

                let record_id = match record_type {
                    RecordType::JournalEntry => journal_entry_map.get(&rails_attachable_id).copied(),
                };
                let Some(record_id) = record_id else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unmapped_attachable",
                        format!(
                            "Rails attachment {rails_id} references {parent_table} id {rails_attachable_id} \
                             which is not in import_id_map; skipped"
                        ),
                    );
                    continue;
                };

                let Some(content_type) = AllowedContentType::parse(raw_content_type.trim()) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unsupported_content_type",
                        format!(
                            "Rails attachment {rails_id} has unsupported content_type {raw_content_type:?}; skipped"
                        ),
                    );
                    continue;
                };

                if file_size_bytes <= 0 || file_size_bytes > MAX_ATTACHMENT_BYTES as i64 {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_file_size",
                        format!("Rails attachment {rails_id} has invalid file_size_bytes {file_size_bytes}; skipped"),
                    );
                    continue;
                }

                let Some(sha256) = attachment::normalize_sha256(&raw_sha256) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_sha256",
                        format!("Rails attachment {rails_id} has invalid sha256 {raw_sha256:?}; skipped"),
                    );
                    continue;
                };

                let Ok(filename) = attachment::validate_filename(&raw_filename) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_filename",
                        format!("Rails attachment {rails_id} has invalid filename {raw_filename:?}; skipped"),
                    );
                    continue;
                };

                let source_key = raw_blob_key.trim();
                if source_key.is_empty() {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "empty_source_blob_key",
                        format!("Rails attachment {rails_id} has a blank blob_key; skipped"),
                    );
                    continue;
                }

                let attachment_id = new_id();
                let dest_key = attachment::blob_key(cx.company_id, record_type, record_id, attachment_id, content_type);

                match &self.copier {
                    Some(copier) => {
                        if !cx.dry_run {
                            let req = CopyBlobRequest {
                                source_key,
                                archived: archived_at.is_some(),
                                dest_key: &dest_key,
                                content_type: content_type.as_str(),
                                expected_sha256: &sha256,
                            };
                            if let Err(err) = copier.copy_blob(req).await {
                                outcome.record_skipped();
                                outcome.flag(
                                    rails_id,
                                    "blob_copy_failed",
                                    format!(
                                        "Rails attachment {rails_id} failed to copy blob {source_key:?}: {err}; skipped"
                                    ),
                                );
                                continue;
                            }
                        }
                    }
                    None => {
                        outcome.flag(
                            rails_id,
                            "blob_copy_unconfigured",
                            format!(
                                "Rails attachment {rails_id} metadata imported without copying blob {source_key:?} \
                                 (configure an AttachmentBlobCopier with Rails bucket credentials to copy blobs)"
                            ),
                        );
                    }
                }

                store_attachments::create(
                    &mut cx.target_tx,
                    cx.company_id,
                    NewAttachment {
                        id: attachment_id,
                        record_type,
                        record_id,
                        filename: &filename,
                        content_type,
                        file_size_bytes,
                        sha256: &sha256,
                        blob_key: &dest_key,
                        uploaded_by: None,
                    },
                    created_at,
                )
                .await?;

                cx.record_id(RAILS_TABLE_BOOKS_ATTACHMENTS, rails_id, attachment_id)
                    .await?;
                outcome.record_imported();
            }

            Ok(outcome)
        })
    }
}

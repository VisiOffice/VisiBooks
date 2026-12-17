//! Imports Rails `books_tax_documents` rows for a company into VisiBooks
//! `tax_documents` and copies blobs through [`BlobCopier`].
//!
//! Legacy Rails keys used `books/tax-documents/<owner_class>/<owner_id>/<year>/<sha256><ext>`
//! (or `.../w9/<sha256>.pdf` for VisiSign W-9s), so each imported row receives
//! a fresh UUIDv7 `id` and a company/year/SHA-256 destination `blob_key`
//! (`companies/<company_id>/tax_documents/<year>/<sha256>.<ext>`).
//!
//! Copying blobs from the legacy Rails buckets (R2 hot / B2 cold archive)
//! requires bucket credentials, so blob copying is abstracted behind
//! [`BlobCopier`]: callers with credentials pass
//! [`TaxDocumentsImporter::with_copier`], while [`TaxDocumentsImporter::new`]
//! (used by [`crate::default_importers`]) imports metadata rows and flags them
//! with `blob_copy_unconfigured`.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use sqlx::Row;
use visibooks_domain::attachment;
use visibooks_domain::tax_document::{self, MAX_TAX_DOCUMENT_BYTES, TaxDocumentContentType, TaxDocumentKind};
use visibooks_store::new_id;
use visibooks_store::tax_documents::{self as store_tax_documents, NewTaxDocument};

use crate::ImportContext;
pub use crate::blobs::{BlobCopier, BlobCopyError, CopiedBlob, CopyBlobRequest};
use crate::importers::people::RAILS_TABLE_USERS;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_BOOKS_TAX_DOCUMENTS: &str = "books_tax_documents";

pub struct TaxDocumentsImporter {
    copier: Option<Arc<dyn BlobCopier>>,
}

impl Default for TaxDocumentsImporter {
    fn default() -> Self {
        Self::new()
    }
}

impl TaxDocumentsImporter {
    /// Creates an importer that imports metadata rows and flags each row with
    /// `blob_copy_unconfigured` because no Rails bucket copier is attached.
    pub fn new() -> Self {
        Self { copier: None }
    }

    /// Creates an importer that copies every imported tax document's blob
    /// through `copier` (skipped during `--dry-run`).
    pub fn with_copier(copier: Arc<dyn BlobCopier>) -> Self {
        Self { copier: Some(copier) }
    }
}

fn normalize_optional_text(raw: Option<String>) -> Option<String> {
    raw.and_then(|s| {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        }
    })
}

impl TableImporter for TaxDocumentsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_BOOKS_TAX_DOCUMENTS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_BOOKS_TAX_DOCUMENTS);
            if !cx.rails_table_exists(RAILS_TABLE_BOOKS_TAX_DOCUMENTS).await? {
                return Ok(outcome);
            }

            let imported_docs = cx.load_id_map(RAILS_TABLE_BOOKS_TAX_DOCUMENTS).await?;
            let user_map = cx.load_id_map(RAILS_TABLE_USERS).await?;

            let rows = sqlx::query(
                "SELECT id, year, kind, counterparty, description, blob_key, sha256,
                        filename, content_type, file_size_bytes, uploaded_by_id,
                        archived_at::timestamptz AS archived_at,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_tax_documents
                 WHERE owner_type = $1 AND owner_id = $2
                 ORDER BY created_at ASC, id ASC",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            for row in rows {
                let rails_id: i64 = row.get("id");
                if imported_docs.contains_key(&rails_id) {
                    outcome.record_skipped();
                    continue;
                }

                let raw_year: i32 = row.get("year");
                let raw_kind: i32 = row.get("kind");
                let raw_counterparty: Option<String> = row.get("counterparty");
                let raw_description: Option<String> = row.get("description");
                let raw_blob_key: String = row.get("blob_key");
                let raw_sha256: String = row.get("sha256");
                let raw_filename: String = row.get("filename");
                let raw_content_type: String = row.get("content_type");
                let file_size_bytes: i64 = row.get("file_size_bytes");
                let rails_uploaded_by_id: Option<i64> = row.get("uploaded_by_id");
                let archived_at: Option<DateTime<Utc>> = row.get("archived_at");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let Ok(year) = tax_document::validate_year(raw_year) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_year",
                        format!("Rails tax_document {rails_id} has out-of-range year {raw_year}; skipped"),
                    );
                    continue;
                };

                let Some(kind) = TaxDocumentKind::from_rails_enum(raw_kind) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_kind",
                        format!("Rails tax_document {rails_id} has unknown kind {raw_kind}; skipped"),
                    );
                    continue;
                };

                let Some(content_type) = TaxDocumentContentType::parse(raw_content_type.trim()) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unsupported_content_type",
                        format!(
                            "Rails tax_document {rails_id} has unsupported content_type {raw_content_type:?}; skipped"
                        ),
                    );
                    continue;
                };

                if file_size_bytes <= 0 || file_size_bytes > MAX_TAX_DOCUMENT_BYTES as i64 {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_file_size",
                        format!("Rails tax_document {rails_id} has invalid file_size_bytes {file_size_bytes}; skipped"),
                    );
                    continue;
                }

                let Some(sha256) = attachment::normalize_sha256(&raw_sha256) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_sha256",
                        format!("Rails tax_document {rails_id} has invalid sha256 {raw_sha256:?}; skipped"),
                    );
                    continue;
                };

                let Ok(filename) = tax_document::validate_filename(&raw_filename) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_filename",
                        format!("Rails tax_document {rails_id} has invalid filename {raw_filename:?}; skipped"),
                    );
                    continue;
                };

                let source_key = raw_blob_key.trim();
                if source_key.is_empty() {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "empty_source_blob_key",
                        format!("Rails tax_document {rails_id} has a blank blob_key; skipped"),
                    );
                    continue;
                }

                let uploaded_by = match rails_uploaded_by_id {
                    Some(uid) => match user_map.get(&uid).copied() {
                        Some(pid) => Some(pid),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_uploader",
                                format!(
                                    "Rails tax_document {rails_id} references user {uid} \
                                     which was not found in imported users; uploaded_by set to null"
                                ),
                            );
                            None
                        }
                    },
                    None => None,
                };

                let counterparty = normalize_optional_text(raw_counterparty);
                let description = normalize_optional_text(raw_description);

                let doc_id = new_id();
                let dest_key = tax_document::blob_key(cx.company_id, year, &sha256, content_type);
                let had_existing_blob = store_tax_documents::count_by_blob_key(&mut cx.target_tx, &dest_key).await? > 0;

                match &self.copier {
                    Some(copier) => {
                        if !cx.dry_run {
                            let req = CopyBlobRequest {
                                source_key,
                                archived: archived_at.is_some(),
                                dest_key: &dest_key,
                                content_type: content_type.as_str(),
                                expected_sha256: &sha256,
                                expected_byte_size: Some(file_size_bytes as u64),
                                max_bytes: Some(MAX_TAX_DOCUMENT_BYTES),
                            };
                            if let Err(err) = copier.copy_blob(req).await {
                                outcome.record_skipped();
                                outcome.flag(
                                    rails_id,
                                    "blob_copy_failed",
                                    format!(
                                        "Rails tax_document {rails_id} failed to copy blob {source_key:?}: {err}; skipped"
                                    ),
                                );
                                continue;
                            }
                            if !had_existing_blob {
                                cx.defer_blob_delete_on_rollback(copier.clone(), dest_key.clone());
                            }
                        }
                    }
                    None => {
                        outcome.flag(
                            rails_id,
                            "blob_copy_unconfigured",
                            format!(
                                "Rails tax_document {rails_id} metadata imported without copying blob {source_key:?} \
                                 (configure a BlobCopier with Rails bucket credentials to copy blobs)"
                            ),
                        );
                    }
                }

                store_tax_documents::create_with_timestamps(
                    &mut cx.target_tx,
                    cx.company_id,
                    NewTaxDocument {
                        id: doc_id,
                        year,
                        kind,
                        contact_id: None,
                        counterparty: counterparty.as_deref(),
                        description: description.as_deref(),
                        filename: &filename,
                        content_type,
                        file_size_bytes,
                        sha256: &sha256,
                        blob_key: &dest_key,
                        uploaded_by,
                        archived_at,
                    },
                    created_at,
                    updated_at,
                )
                .await?;

                cx.record_id(RAILS_TABLE_BOOKS_TAX_DOCUMENTS, rails_id, doc_id).await?;
                outcome.record_imported();
            }

            Ok(outcome)
        })
    }
}

//! Imports Rails `books_receipt_documents` rows for a company into VisiBooks
//! `receipt_documents` and copies blobs through [`BlobCopier`].
//!
//! Legacy Rails keys used `books/receipts/<owner_class>/<owner_id>/<sha256><ext>`,
//! so each imported row receives a fresh UUIDv7 `id` and a company/SHA-256
//! destination `blob_key` (`companies/<company_id>/receipts/<sha256>.<ext>`).
//!
//! Copying blobs from the legacy Rails buckets (R2 hot / B2 cold archive)
//! requires bucket credentials, so blob copying is abstracted behind
//! [`BlobCopier`]: callers with credentials pass
//! [`ReceiptDocumentsImporter::with_copier`], while [`ReceiptDocumentsImporter::new`]
//! (used by [`crate::default_importers`]) imports metadata rows and flags them
//! with `blob_copy_unconfigured`.

use std::sync::Arc;

use chrono::{DateTime, NaiveDate, Utc};
use serde_json::{Value, json};
use sqlx::Row;
use visibooks_domain::attachment::{self, AllowedContentType};
use visibooks_domain::receipt::{
    self, MAX_RECEIPT_BYTES, ReceiptDocumentType, ReceiptSource, ReceiptStatus, StatusInput,
};
use visibooks_store::new_id;
use visibooks_store::receipts::{self as store_receipts, NewReceiptDocument};

use crate::ImportContext;
pub use crate::blobs::{BlobCopier, BlobCopyError, CopiedBlob, CopyBlobRequest};
use crate::importers::contacts::RAILS_TABLE_CONTACTS;
use crate::importers::imported_transactions::RAILS_TABLE_IMPORTED_TRANSACTIONS;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_BOOKS_RECEIPT_DOCUMENTS: &str = "books_receipt_documents";

pub struct ReceiptDocumentsImporter {
    copier: Option<Arc<dyn BlobCopier>>,
}

impl Default for ReceiptDocumentsImporter {
    fn default() -> Self {
        Self::new()
    }
}

impl ReceiptDocumentsImporter {
    /// Creates an importer that imports metadata rows and flags each row with
    /// `blob_copy_unconfigured` because no Rails bucket copier is attached.
    pub fn new() -> Self {
        Self { copier: None }
    }

    /// Creates an importer that copies every imported receipt document's blob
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

impl TableImporter for ReceiptDocumentsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_BOOKS_RECEIPT_DOCUMENTS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_BOOKS_RECEIPT_DOCUMENTS);
            if !cx.rails_table_exists(RAILS_TABLE_BOOKS_RECEIPT_DOCUMENTS).await? {
                return Ok(outcome);
            }

            let imported_docs = cx.load_id_map(RAILS_TABLE_BOOKS_RECEIPT_DOCUMENTS).await?;
            let contact_map = cx.load_id_map(RAILS_TABLE_CONTACTS).await?;
            let txn_map = cx.load_id_map(RAILS_TABLE_IMPORTED_TRANSACTIONS).await?;

            let rows = sqlx::query(
                "SELECT id, source_type, status, document_type, blob_key, sha256,
                        filename, content_type, file_size_bytes,
                        email_from, email_subject,
                        email_received_at::timestamptz AS email_received_at,
                        generated_from, classification_signals,
                        extracted_merchant_name, extracted_transaction_date,
                        extracted_total_cents, extracted_tax_cents,
                        extracted_currency, extracted_card_last4,
                        extraction_result, extraction_method, extraction_version,
                        extraction_success, extraction_duration_ms, page_count,
                        missing_required_fields, contact_id, imported_transaction_id,
                        attached_at::timestamptz AS attached_at,
                        archived_at::timestamptz AS archived_at,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_receipt_documents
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

                let raw_source_type: i32 = row.get("source_type");
                let raw_status: i32 = row.get("status");
                let raw_document_type: String = row.get("document_type");
                let raw_blob_key: String = row.get("blob_key");
                let raw_sha256: String = row.get("sha256");
                let raw_filename: Option<String> = row.get("filename");
                let raw_content_type: Option<String> = row.get("content_type");
                let raw_file_size_bytes: Option<i64> = row.get("file_size_bytes");
                let raw_email_from: Option<String> = row.get("email_from");
                let raw_email_subject: Option<String> = row.get("email_subject");
                let email_received_at: Option<DateTime<Utc>> = row.get("email_received_at");
                let raw_generated_from: Option<String> = row.get("generated_from");
                let classification_signals: Option<Value> = row.get("classification_signals");
                let raw_merchant: Option<String> = row.get("extracted_merchant_name");
                let extracted_transaction_date: Option<NaiveDate> = row.get("extracted_transaction_date");
                let extracted_total_cents: Option<i64> = row.get("extracted_total_cents");
                let extracted_tax_cents: Option<i64> = row.get("extracted_tax_cents");
                let raw_currency: Option<String> = row.get("extracted_currency");
                let raw_card_last4: Option<String> = row.get("extracted_card_last4");
                let extraction_result: Option<Value> = row.get("extraction_result");
                let raw_extraction_method: Option<String> = row.get("extraction_method");
                let extraction_version: Option<i32> = row.get("extraction_version");
                let extraction_success: Option<bool> = row.get("extraction_success");
                let extraction_duration_ms: Option<i32> = row.get("extraction_duration_ms");
                let page_count: Option<i32> = row.get("page_count");
                let missing_required_fields: Option<Value> = row.get("missing_required_fields");
                let rails_contact_id: Option<i64> = row.get("contact_id");
                let rails_txn_id: Option<i64> = row.get("imported_transaction_id");
                let raw_attached_at: Option<DateTime<Utc>> = row.get("attached_at");
                let archived_at: Option<DateTime<Utc>> = row.get("archived_at");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let Some(source_type) = ReceiptSource::from_rails_enum(raw_source_type) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_source_type",
                        format!("Rails receipt_document {rails_id} has unknown source_type {raw_source_type}; skipped"),
                    );
                    continue;
                };

                let Some(mut status) = ReceiptStatus::from_rails_enum(raw_status) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_status",
                        format!("Rails receipt_document {rails_id} has unknown status {raw_status}; skipped"),
                    );
                    continue;
                };

                let Some(document_type) = ReceiptDocumentType::parse(raw_document_type.trim()) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_document_type",
                        format!(
                            "Rails receipt_document {rails_id} has unknown document_type {raw_document_type:?}; skipped"
                        ),
                    );
                    continue;
                };

                let Some(content_type) = raw_content_type
                    .as_deref()
                    .and_then(|s| AllowedContentType::parse(s.trim()))
                else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unsupported_content_type",
                        format!(
                            "Rails receipt_document {rails_id} has unsupported content_type {raw_content_type:?}; skipped"
                        ),
                    );
                    continue;
                };

                let Some(file_size_bytes) = raw_file_size_bytes.filter(|&sz| sz > 0 && sz <= MAX_RECEIPT_BYTES as i64)
                else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_file_size",
                        format!(
                            "Rails receipt_document {rails_id} has invalid file_size_bytes {raw_file_size_bytes:?}; skipped"
                        ),
                    );
                    continue;
                };

                let Some(sha256) = attachment::normalize_sha256(&raw_sha256) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_sha256",
                        format!("Rails receipt_document {rails_id} has invalid sha256 {raw_sha256:?}; skipped"),
                    );
                    continue;
                };

                if store_receipts::find_by_sha256(&mut cx.target_tx, &sha256)
                    .await?
                    .is_some()
                {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "duplicate_sha256",
                        format!(
                            "Rails receipt_document {rails_id} shares sha256 {sha256} with an already-imported receipt; skipped"
                        ),
                    );
                    continue;
                }

                let filename = match normalize_optional_text(raw_filename) {
                    Some(raw) => match receipt::validate_filename(&raw) {
                        Ok(valid) => valid,
                        Err(_) => {
                            outcome.record_skipped();
                            outcome.flag(
                                rails_id,
                                "invalid_filename",
                                format!("Rails receipt_document {rails_id} has invalid filename {raw:?}; skipped"),
                            );
                            continue;
                        }
                    },
                    None => {
                        let fallback = format!("receipt.{}", content_type.extension());
                        outcome.flag(
                            rails_id,
                            "missing_filename",
                            format!(
                                "Rails receipt_document {rails_id} had a blank filename; defaulted to {fallback:?}"
                            ),
                        );
                        fallback
                    }
                };

                let source_key = raw_blob_key.trim();
                if source_key.is_empty() {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "empty_source_blob_key",
                        format!("Rails receipt_document {rails_id} has a blank blob_key; skipped"),
                    );
                    continue;
                }

                let contact_id = match rails_contact_id {
                    Some(cid) => match contact_map.get(&cid).copied() {
                        Some(mapped) => Some(mapped),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_contact",
                                format!(
                                    "Rails receipt_document {rails_id} references contact {cid} \
                                     which was not found in imported contacts; contact_id set to null"
                                ),
                            );
                            None
                        }
                    },
                    None => None,
                };

                let imported_transaction_id = match rails_txn_id {
                    Some(tid) => match txn_map.get(&tid).copied() {
                        Some(mapped) => Some(mapped),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_imported_transaction",
                                format!(
                                    "Rails receipt_document {rails_id} references imported_transaction {tid} \
                                     which was not found in imported transactions; link cleared"
                                ),
                            );
                            None
                        }
                    },
                    None => None,
                };

                let extracted_merchant_name = normalize_optional_text(raw_merchant);
                let extracted_currency = match normalize_optional_text(raw_currency) {
                    Some(raw) => match receipt::validate_currency(&raw) {
                        Ok(valid) => valid,
                        Err(_) => {
                            outcome.flag(
                                rails_id,
                                "invalid_currency",
                                format!(
                                    "Rails receipt_document {rails_id} has invalid extracted_currency {raw:?}; defaulted to USD"
                                ),
                            );
                            "USD".to_owned()
                        }
                    },
                    None => "USD".to_owned(),
                };

                let extracted_card_last4 = match normalize_optional_text(raw_card_last4) {
                    Some(raw) => match receipt::validate_card_last4(Some(&raw)) {
                        Ok(valid) => valid,
                        Err(_) => {
                            outcome.flag(
                                rails_id,
                                "invalid_card_last4",
                                format!(
                                    "Rails receipt_document {rails_id} has invalid extracted_card_last4 {raw:?}; cleared"
                                ),
                            );
                            None
                        }
                    },
                    None => None,
                };

                let attached_at = if imported_transaction_id.is_some() {
                    if status != ReceiptStatus::Attached {
                        outcome.flag(
                            rails_id,
                            "status_normalized",
                            format!(
                                "Rails receipt_document {rails_id} had status {:?} with imported_transaction_id set; normalized to attached",
                                status.as_str()
                            ),
                        );
                        status = ReceiptStatus::Attached;
                    }
                    Some(raw_attached_at.unwrap_or(updated_at))
                } else {
                    if status == ReceiptStatus::Attached {
                        status = receipt::compute_status(StatusInput {
                            imported_transaction_id: None,
                            document_type,
                            extraction_success,
                            extracted_total_cents,
                            extracted_merchant_name: extracted_merchant_name.as_deref(),
                            extracted_transaction_date,
                        });
                        outcome.flag(
                            rails_id,
                            "status_recomputed",
                            format!(
                                "Rails receipt_document {rails_id} had status attached without a mapped transaction; recomputed to {:?}",
                                status.as_str()
                            ),
                        );
                    }
                    None
                };

                let email_from = normalize_optional_text(raw_email_from);
                let email_subject = normalize_optional_text(raw_email_subject);
                let generated_from = normalize_optional_text(raw_generated_from);
                let extraction_method = normalize_optional_text(raw_extraction_method);

                let doc_id = new_id();
                let dest_key = receipt::blob_key(cx.company_id, &sha256, content_type);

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
                                max_bytes: Some(MAX_RECEIPT_BYTES),
                            };
                            if let Err(err) = copier.copy_blob(req).await {
                                outcome.record_skipped();
                                outcome.flag(
                                    rails_id,
                                    "blob_copy_failed",
                                    format!(
                                        "Rails receipt_document {rails_id} failed to copy blob {source_key:?}: {err}; skipped"
                                    ),
                                );
                                continue;
                            }
                            cx.defer_blob_delete_on_rollback(copier.clone(), dest_key.clone());
                        }
                    }
                    None => {
                        outcome.flag(
                            rails_id,
                            "blob_copy_unconfigured",
                            format!(
                                "Rails receipt_document {rails_id} metadata imported without copying blob {source_key:?} \
                                 (configure a BlobCopier with Rails bucket credentials to copy blobs)"
                            ),
                        );
                    }
                }

                store_receipts::create_with_timestamps(
                    &mut cx.target_tx,
                    cx.company_id,
                    NewReceiptDocument {
                        id: doc_id,
                        source_type,
                        status,
                        document_type,
                        blob_key: &dest_key,
                        sha256: &sha256,
                        filename: &filename,
                        content_type,
                        file_size_bytes,
                        email_from: email_from.as_deref(),
                        email_subject: email_subject.as_deref(),
                        email_received_at,
                        generated_from: generated_from.as_deref(),
                        classification_signals: classification_signals.unwrap_or_else(|| json!({})),
                        email_headers: json!({}),
                        dropped_attachments: json!([]),
                        extracted_merchant_name: extracted_merchant_name.as_deref(),
                        extracted_transaction_date,
                        extracted_total_cents,
                        extracted_tax_cents,
                        extracted_currency: &extracted_currency,
                        extracted_card_last4: extracted_card_last4.as_deref(),
                        extraction_result: extraction_result.unwrap_or_else(|| json!({})),
                        extraction_method: extraction_method.as_deref(),
                        extraction_version: extraction_version.unwrap_or(1),
                        extraction_success,
                        extraction_error: None,
                        extraction_duration_ms,
                        page_count,
                        missing_required_fields: missing_required_fields.unwrap_or_else(|| json!([])),
                        contact_id,
                        imported_transaction_id,
                        attached_at,
                        uploaded_by: None,
                        archived_at,
                    },
                    created_at,
                    updated_at,
                )
                .await?;

                cx.record_id(RAILS_TABLE_BOOKS_RECEIPT_DOCUMENTS, rails_id, doc_id)
                    .await?;
                outcome.record_imported();
            }

            Ok(outcome)
        })
    }
}

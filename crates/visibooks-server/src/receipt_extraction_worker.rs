//! Crash-safe receipt extraction queue processor and background worker
//! (issue #105).
//!
//! Copies the claim-before-work protocol from [`crate::push_outbox`]:
//! 1. Inside the originating command's transaction (`receipt.upload`,
//!    `receipt.reextract`), a `pending` row is inserted into
//!    `receipt_extraction_jobs`. Rolled-back commands and previews never enqueue.
//! 2. [`process_extraction_job`] atomically claims `pending -> processing`
//!    (`attempts += 1`), transitions the unattached receipt to `extracting`
//!    (skipping if already attached or deleted), and COMMITS before downloading
//!    the blob or calling PDF/image OCR. A crash mid-run leaves the row in
//!    `'processing'`; after `EXTRACTION_PROCESSING_LEASE_SECS` it is reclaimed,
//!    and a reclaim past `max_attempts` fails the job and marks the unattached
//!    receipt `error`.
//! 3. Outside any DB transaction, the blob is downloaded and
//!    [`crate::receipt_extractor::extract_receipt`] runs.
//! 4. A short final transaction stores fields, method, extraction version (3),
//!    page count, success, duration, missing required fields, copies values to
//!    the extracted columns, recomputes status (forcing `error` when extraction
//!    failed and neither total nor merchant was found), and marks the job
//!    `completed` (or reschedules with exponential backoff up to 3 attempts,
//!    marking the unattached receipt `error` after the final failure).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::json;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use uuid::Uuid;
use visibooks_domain::receipt::ReceiptStatus;
use visibooks_domain::receipt_extract::{extraction_retry_backoff_seconds, post_extraction_status};
use visibooks_store::Store;
use visibooks_store::events::{self, ActorKind, NewEvent};
use visibooks_store::receipts::{self as store_receipts, ApplyReceiptExtraction};

use crate::AppState;
use crate::receipt_extractor::{ImagePreprocessor, Ocr, PdfText, ReceiptExtractInput, extract_receipt};
use crate::storage::BlobStore;

const EXTRACTION_POLL_INTERVAL: Duration = Duration::from_secs(15);
pub const DEFAULT_EXTRACTION_BATCH_LIMIT: i64 = 50;

/// Outcome of processing one `receipt_extraction_jobs` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtractionJobOutcome {
    Completed {
        job_id: Uuid,
        receipt_document_id: Uuid,
        status: ReceiptStatus,
        method: String,
    },
    QueuedRetry {
        job_id: Uuid,
        receipt_document_id: Uuid,
        attempts: i32,
        next_attempt_at: DateTime<Utc>,
        error: String,
    },
    Skipped {
        job_id: Uuid,
        receipt_document_id: Uuid,
        reason: String,
    },
    Failed {
        job_id: Uuid,
        receipt_document_id: Uuid,
        error: String,
    },
    AlreadyHandled,
}

/// Summary of one extraction queue pass.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ExtractionBatchReport {
    pub examined: usize,
    pub completed: usize,
    pub retried: usize,
    pub skipped: usize,
    pub failed: usize,
    pub already_handled: usize,
}

/// Processes one persisted `receipt_extraction_jobs` row using the crash-safe
/// claim-before-extract protocol.
#[allow(clippy::too_many_arguments)]
pub async fn process_extraction_job(
    store: &Store,
    blobs: &Arc<dyn BlobStore>,
    pdf_text: &Arc<dyn PdfText>,
    ocr: &Arc<dyn Ocr>,
    preprocessor: &Arc<dyn ImagePreprocessor>,
    company_id: Uuid,
    job_id: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<ExtractionJobOutcome> {
    // Step 1: Claim the job and mark the unattached receipt `extracting`, then
    // COMMIT before performing any blob I/O or OCR.
    let mut claim_tx = store.begin(company_id).await?;
    let Some(claimed) = store_receipts::claim_extraction_job(&mut claim_tx, job_id, now).await? else {
        claim_tx.rollback().await.ok();
        return Ok(ExtractionJobOutcome::AlreadyHandled);
    };
    let receipt_id = claimed.receipt_document_id;

    if claimed.attempts > claimed.max_attempts {
        // Reclaimed after an expired lease with no attempts left.
        let reason = "attempts_exhausted_after_interrupted_extraction";
        store_receipts::mark_extraction_job_failed(&mut claim_tx, job_id, reason, now).await?;
        let marked = store_receipts::mark_extraction_error(&mut claim_tx, receipt_id, reason, now).await?;
        if marked.is_some() {
            events::append(
                &mut claim_tx,
                NewEvent {
                    company_id,
                    kind: "receipt.extraction_failed",
                    entity_id: Some(receipt_id),
                    actor_kind: ActorKind::System,
                    actor_id: None,
                    command: None,
                    mutation_decision_id: None,
                    run_id: None,
                    payload: &json!({
                        "job_id": job_id,
                        "attempts": claimed.attempts,
                        "error": reason,
                    }),
                    at: now,
                },
            )
            .await?;
        }
        claim_tx.commit().await?;
        return Ok(ExtractionJobOutcome::Failed {
            job_id,
            receipt_document_id: receipt_id,
            error: reason.to_owned(),
        });
    }

    let Some(doc) = store_receipts::get_for_update(&mut claim_tx, receipt_id).await? else {
        store_receipts::mark_extraction_job_skipped(&mut claim_tx, job_id, "receipt_not_found", now).await?;
        claim_tx.commit().await?;
        return Ok(ExtractionJobOutcome::Skipped {
            job_id,
            receipt_document_id: receipt_id,
            reason: "receipt_not_found".to_owned(),
        });
    };

    if doc.imported_transaction_id.is_some() || doc.status == ReceiptStatus::Attached {
        store_receipts::mark_extraction_job_skipped(&mut claim_tx, job_id, "receipt_already_attached", now).await?;
        claim_tx.commit().await?;
        return Ok(ExtractionJobOutcome::Skipped {
            job_id,
            receipt_document_id: receipt_id,
            reason: "receipt_already_attached".to_owned(),
        });
    }

    store_receipts::mark_extracting(&mut claim_tx, receipt_id, now).await?;
    claim_tx.commit().await?;

    // Step 2: Download blob and run extraction OUTSIDE any DB transaction.
    let blob_result = match blobs.get(&doc.blob_key).await {
        Ok(Some(bytes)) => Ok(bytes),
        Ok(None) => Err(format!("receipt blob missing from storage: {}", doc.blob_key)),
        Err(err) => Err(format!("failed downloading receipt blob: {err}")),
    };

    match blob_result {
        Ok(bytes) => {
            let outcome = extract_receipt(
                ReceiptExtractInput {
                    bytes: &bytes,
                    content_type: doc.content_type,
                    filename: Some(&doc.filename),
                    email_subject: doc.email_subject.as_deref(),
                },
                pdf_text,
                ocr,
                preprocessor,
            )
            .await;

            // Step 3: Persist extraction results inside a short transaction.
            let mut tx = store.begin(company_id).await?;
            let Some(latest) = store_receipts::get_for_update(&mut tx, receipt_id).await? else {
                store_receipts::mark_extraction_job_skipped(&mut tx, job_id, "receipt_not_found", now).await?;
                tx.commit().await?;
                return Ok(ExtractionJobOutcome::Skipped {
                    job_id,
                    receipt_document_id: receipt_id,
                    reason: "receipt_not_found".to_owned(),
                });
            };
            if latest.imported_transaction_id.is_some() || latest.status == ReceiptStatus::Attached {
                store_receipts::mark_extraction_job_skipped(&mut tx, job_id, "receipt_already_attached", now).await?;
                tx.commit().await?;
                return Ok(ExtractionJobOutcome::Skipped {
                    job_id,
                    receipt_document_id: receipt_id,
                    reason: "receipt_already_attached".to_owned(),
                });
            }

            let next_merchant = outcome
                .fields
                .merchant_name
                .as_ref()
                .map(|f| f.value.clone())
                .or_else(|| latest.extracted_merchant_name.clone());
            let next_date = outcome
                .fields
                .transaction_date
                .as_ref()
                .map(|f| f.value)
                .or(latest.extracted_transaction_date);
            let next_total = outcome
                .fields
                .total
                .as_ref()
                .map(|f| f.value.0)
                .or(latest.extracted_total_cents);
            let next_tax = outcome
                .fields
                .tax
                .as_ref()
                .map(|f| f.value.0)
                .or(latest.extracted_tax_cents);
            let next_card_last4 = outcome
                .fields
                .card_last4
                .as_ref()
                .map(|f| f.value.clone())
                .or_else(|| latest.extracted_card_last4.clone());

            let next_status = post_extraction_status(
                latest.imported_transaction_id,
                latest.document_type,
                outcome.success,
                next_total,
                next_merchant.as_deref(),
                next_date,
            );

            let missing_json = json!(outcome.missing_required_fields);
            let page_count_i32 = i32::try_from(outcome.page_count).unwrap_or(i32::MAX);

            let updated = store_receipts::apply_extraction(
                &mut tx,
                receipt_id,
                ApplyReceiptExtraction {
                    status: next_status,
                    extracted_merchant_name: next_merchant.as_deref(),
                    extracted_transaction_date: next_date,
                    extracted_total_cents: next_total,
                    extracted_tax_cents: next_tax,
                    extracted_card_last4: next_card_last4.as_deref(),
                    extraction_result: &outcome.extraction_result,
                    extraction_method: &outcome.method,
                    extraction_version: outcome.extraction_version,
                    extraction_success: outcome.success,
                    extraction_error: None,
                    extraction_duration_ms: outcome.duration_ms,
                    page_count: page_count_i32,
                    missing_required_fields: &missing_json,
                },
                now,
            )
            .await?;

            let possible_duplicate_id = if let Some(updated_doc) = updated {
                let checked = store_receipts::refresh_possible_duplicate(&mut tx, updated_doc, now).await?;
                visibooks_domain::receipt::possible_duplicate_summary(&checked.extraction_result).0
            } else {
                None
            };

            store_receipts::mark_extraction_job_completed(&mut tx, job_id, now).await?;
            events::append(
                &mut tx,
                NewEvent {
                    company_id,
                    kind: "receipt.extracted",
                    entity_id: Some(receipt_id),
                    actor_kind: ActorKind::System,
                    actor_id: None,
                    command: None,
                    mutation_decision_id: None,
                    run_id: None,
                    payload: &json!({
                        "job_id": job_id,
                        "status": next_status,
                        "extraction_method": outcome.method,
                        "extraction_version": outcome.extraction_version,
                        "extraction_success": outcome.success,
                        "confidence_score": outcome.confidence_score,
                        "confidence_level": outcome.confidence_level,
                        "page_count": page_count_i32,
                        "missing_required_fields": outcome.missing_required_fields,
                        "possible_duplicate_receipt_document_id": possible_duplicate_id,
                    }),
                    at: now,
                },
            )
            .await?;
            tx.commit().await?;

            Ok(ExtractionJobOutcome::Completed {
                job_id,
                receipt_document_id: receipt_id,
                status: next_status,
                method: outcome.method,
            })
        }
        Err(err_msg) if claimed.attempts < claimed.max_attempts => {
            let backoff_secs = extraction_retry_backoff_seconds(claimed.attempts);
            let next_attempt_at = now + chrono::Duration::seconds(backoff_secs);
            let mut tx = store.begin(company_id).await?;
            store_receipts::reschedule_extraction_job_retry(&mut tx, job_id, &err_msg, next_attempt_at, now).await?;
            tx.commit().await?;
            Ok(ExtractionJobOutcome::QueuedRetry {
                job_id,
                receipt_document_id: receipt_id,
                attempts: claimed.attempts,
                next_attempt_at,
                error: err_msg,
            })
        }
        Err(err_msg) => {
            let mut tx = store.begin(company_id).await?;
            store_receipts::mark_extraction_job_failed(&mut tx, job_id, &err_msg, now).await?;
            let marked = store_receipts::mark_extraction_error(&mut tx, receipt_id, &err_msg, now).await?;
            if marked.is_some() {
                events::append(
                    &mut tx,
                    NewEvent {
                        company_id,
                        kind: "receipt.extraction_failed",
                        entity_id: Some(receipt_id),
                        actor_kind: ActorKind::System,
                        actor_id: None,
                        command: None,
                        mutation_decision_id: None,
                        run_id: None,
                        payload: &json!({
                            "job_id": job_id,
                            "attempts": claimed.attempts,
                            "error": err_msg,
                        }),
                        at: now,
                    },
                )
                .await?;
            }
            tx.commit().await?;
            Ok(ExtractionJobOutcome::Failed {
                job_id,
                receipt_document_id: receipt_id,
                error: err_msg,
            })
        }
    }
}

/// Processes all due `pending` (and lease-expired `processing`) receipt
/// extraction jobs for a single company.
#[allow(clippy::too_many_arguments)]
pub async fn process_due_extractions_for_company(
    store: &Store,
    blobs: &Arc<dyn BlobStore>,
    pdf_text: &Arc<dyn PdfText>,
    ocr: &Arc<dyn Ocr>,
    preprocessor: &Arc<dyn ImagePreprocessor>,
    company_id: Uuid,
    now: DateTime<Utc>,
    limit: i64,
) -> anyhow::Result<ExtractionBatchReport> {
    let mut tx = store.begin(company_id).await?;
    let due_ids = store_receipts::list_due_extraction_job_ids_for_company(&mut tx, now, limit).await?;
    tx.rollback().await.ok();

    let mut report = ExtractionBatchReport {
        examined: due_ids.len(),
        ..Default::default()
    };
    for job_id in due_ids {
        match process_extraction_job(store, blobs, pdf_text, ocr, preprocessor, company_id, job_id, now).await? {
            ExtractionJobOutcome::Completed { .. } => report.completed += 1,
            ExtractionJobOutcome::QueuedRetry { .. } => report.retried += 1,
            ExtractionJobOutcome::Skipped { .. } => report.skipped += 1,
            ExtractionJobOutcome::Failed { .. } => report.failed += 1,
            ExtractionJobOutcome::AlreadyHandled => report.already_handled += 1,
        }
    }
    Ok(report)
}

/// Processes up to `limit` due receipt extraction jobs across all companies
/// (called by [`ReceiptExtractionWorker`] and tests). Errors on one job never
/// abort other companies or jobs.
pub async fn process_due_extractions(
    state: &AppState,
    now: DateTime<Utc>,
    limit: i64,
) -> anyhow::Result<ExtractionBatchReport> {
    let mut tx = state.store.begin_unscoped().await?;
    let due = store_receipts::list_due_extraction_jobs(&mut tx, now, limit).await?;
    tx.rollback().await.ok();

    let mut report = ExtractionBatchReport {
        examined: due.len(),
        ..Default::default()
    };
    for item in due {
        match process_extraction_job(
            &state.store,
            &state.blobs,
            &state.receipt_pdf_text,
            &state.receipt_ocr,
            &state.receipt_image_preprocessor,
            item.company_id,
            item.id,
            now,
        )
        .await
        {
            Ok(ExtractionJobOutcome::Completed { .. }) => report.completed += 1,
            Ok(ExtractionJobOutcome::QueuedRetry { .. }) => report.retried += 1,
            Ok(ExtractionJobOutcome::Skipped { .. }) => report.skipped += 1,
            Ok(ExtractionJobOutcome::Failed { .. }) => report.failed += 1,
            Ok(ExtractionJobOutcome::AlreadyHandled) => report.already_handled += 1,
            Err(err) => {
                report.failed += 1;
                tracing::warn!(
                    company_id = %item.company_id,
                    job_id = %item.id,
                    error = ?err,
                    "receipt extraction job errored"
                );
            }
        }
    }
    Ok(report)
}

/// Background worker that periodically drains due rows in
/// `receipt_extraction_jobs`.
pub struct ReceiptExtractionWorker {
    stop_tx: watch::Sender<bool>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl ReceiptExtractionWorker {
    pub fn start(state: AppState) -> Self {
        Self::start_with_interval(state, EXTRACTION_POLL_INTERVAL)
    }

    pub fn start_with_interval(state: AppState, interval: Duration) -> Self {
        let (stop_tx, mut stop_rx) = watch::channel(false);
        let handle = tokio::spawn(async move {
            let start = tokio::time::Instant::now() + interval;
            let mut ticker = tokio::time::interval_at(start, interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = stop_rx.changed() => {
                        if *stop_rx.borrow() {
                            return;
                        }
                    }
                    _ = ticker.tick() => {
                        let now = (state.clock)();
                        match process_due_extractions(&state, now, DEFAULT_EXTRACTION_BATCH_LIMIT).await {
                            Ok(report) => {
                                if report.completed > 0 || report.retried > 0 || report.failed > 0 || report.skipped > 0 {
                                    tracing::info!(
                                        examined = report.examined,
                                        completed = report.completed,
                                        retried = report.retried,
                                        skipped = report.skipped,
                                        failed = report.failed,
                                        "receipt extraction worker pass completed"
                                    );
                                }
                            }
                            Err(err) => {
                                tracing::warn!(error = ?err, "receipt extraction worker pass failed");
                            }
                        }
                    }
                }
            }
        });
        Self {
            stop_tx,
            handle: Mutex::new(Some(handle)),
        }
    }

    pub async fn close(self) {
        let _ = self.stop_tx.send(true);
        let handle = self.handle.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(h) = handle {
            let _ = h.await;
        }
    }
}

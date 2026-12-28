//! System-actor command `inbox.ingest` executing steps 4–9 of the inbound email
//! ingest pipeline inside a company-scoped RLS transaction.
//!
//! Invoked by `POST /webhooks/books/email_ingest/{token}` so every write
//! (persisted routing decisions, receipt documents, Payvy bill-review
//! hand-offs, blob uploads, and audit events) flows through the command
//! dispatcher.

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use visibooks_domain::attachment::{AllowedContentType, MAX_ATTACHMENT_BASE64_LEN, normalize_sha256};
use visibooks_domain::document_classifier::{self, ClassificationResult, ClassifyInput, DocumentType};
use visibooks_domain::email_ingest::{
    IngestFileType, IngestRoute, RouteResolution, evaluate_route_decision, extract_message_id, is_own_sending_domain,
    sanitize_dropped_attachments, sanitize_email_filename, sanitize_email_headers, truncate_chars,
    validate_ingest_file,
};
use visibooks_domain::receipt::{
    self as domain_receipt, HandoffDestination, HandoffStatus, ReceiptDocumentType, ReceiptSource, ReceiptStatus,
};
use visibooks_domain::sender_resolution::SenderResolution;
use visibooks_store::email_ingest as store_email_ingest;
use visibooks_store::events::ActorKind;
use visibooks_store::receipts::{self, NewBillReviewHandoff, NewReceiptDocument};
use visibooks_store::{contacts, new_id, sender_resolution, settings};

use super::{CommandError, Cx, parse};
use crate::Actor;
use crate::inbox_render::{self, RenderedDocument};

const MAX_PDF_PREVIEW_CHARS: usize = 4000;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "inbox.ingest" => ingest(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IngestFileInput {
    filename: Option<String>,
    content_type: Option<String>,
    content_base64: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InboxIngestInput {
    #[serde(default)]
    route_only: bool,
    email_from: Option<String>,
    email_subject: Option<String>,
    email_received_at: Option<DateTime<Utc>>,
    #[serde(default = "empty_json_object")]
    email_headers: Value,
    filename: Option<String>,
    html_body: Option<String>,
    text_body: Option<String>,
    #[serde(default = "empty_json_array")]
    dropped_attachments: Value,
    file: Option<IngestFileInput>,
}

fn empty_json_object() -> Value {
    json!({})
}

fn empty_json_array() -> Value {
    json!([])
}

/// Envelope metadata carried into receipt / bill-review hand-off creation.
pub(crate) struct EmailEnvelopeMeta {
    pub email_from: Option<String>,
    pub email_subject: Option<String>,
    pub email_received_at: Option<DateTime<Utc>>,
    pub email_headers: Value,
    pub dropped_attachments: Value,
}

async fn ingest(cx: &mut Cx<'_>, input: InboxIngestInput) -> Result<Value, CommandError> {
    if !matches!(cx.actor, Actor::System) {
        return Err(CommandError::Forbidden(
            "inbox.ingest may only be run by the email ingest webhook".into(),
        ));
    }

    let email_headers = sanitize_email_headers(&input.email_headers);
    let dropped_attachments = sanitize_dropped_attachments(&input.dropped_attachments);
    let message_id = extract_message_id(&email_headers);
    let email_from = input.email_from.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let email_subject = input.email_subject.as_deref().filter(|s| !s.is_empty());

    // ── Step 4: Payvy routing preflight & persisted per-message decision ─────
    if let Some(ref mid) = message_id {
        store_email_ingest::lock_message_route(&mut cx.tx, cx.company_id, mid).await?;
    }
    let existing_route = match message_id.as_deref() {
        Some(mid) => store_email_ingest::find_route_for_update(&mut cx.tx, mid).await?,
        None => None,
    };

    let resolution = match email_from {
        Some(from) => sender_resolution::resolve(&mut cx.tx, from).await?,
        None => SenderResolution::Unknown,
    };
    let (resolved_contact_id, resolved_ap_owner) = match resolution.contact_id() {
        Some(cid) => {
            let locked = contacts::get_many_for_update(&mut cx.tx, &[cid]).await?;
            match locked.into_iter().next() {
                Some(contact) => (Some(contact.id), Some(contact.ap_owner)),
                None => (None, None),
            }
        }
        None => (None, None),
    };

    let company_settings = settings::get_or_default(&mut cx.tx, cx.company_id).await?;
    let stored_decision = existing_route.as_ref().map(|r| r.as_stored_decision());

    match evaluate_route_decision(
        stored_decision.as_ref(),
        resolved_ap_owner,
        company_settings.payvy_inbound_address.as_deref(),
    ) {
        RouteResolution::MissingPayvyInboundAddress => {
            // Routing errors NEVER fall back to local intake and NEVER persist
            // a partial routing decision.
            return Err(CommandError::refused(
                "payvy_inbound_address_missing",
                "Payvy inbound address is missing",
            ));
        }
        RouteResolution::OwnershipChangedConflict {
            stored_route,
            stored_forward_to,
        } => {
            let mut body = json!({
                "route": stored_route.as_str(),
                "error": "AP ownership changed after routing decision",
            });
            if let Some(ref addr) = stored_forward_to {
                body["forward_to"] = json!(addr);
            }
            cx.emit(
                "inbox.route_ownership_conflict",
                existing_route.as_ref().map(|r| r.id),
                json!({
                    "message_id": message_id,
                    "stored_route": stored_route.as_str(),
                    "forward_to": stored_forward_to,
                    "contact_id": resolved_contact_id,
                }),
            )
            .await?;
            return Ok(json!({
                "http_status": 409,
                "response": body,
            }));
        }
        RouteResolution::DecidedPayvy {
            forward_to,
            newly_decided,
        } => {
            let route_id = if newly_decided {
                if let Some(mid) = message_id.as_deref() {
                    let inserted = store_email_ingest::insert_route(
                        &mut cx.tx,
                        cx.company_id,
                        mid,
                        IngestRoute::Payvy,
                        Some(&forward_to),
                        resolved_contact_id,
                        email_from,
                        cx.now,
                    )
                    .await?;
                    Some(inserted.id)
                } else {
                    None
                }
            } else {
                existing_route.as_ref().map(|r| r.id)
            };

            let event_kind = if newly_decided {
                "inbox.route_decided"
            } else {
                "inbox.route_reused"
            };
            cx.emit(
                event_kind,
                route_id,
                json!({
                    "message_id": message_id,
                    "route": "payvy",
                    "forward_to": forward_to,
                    "contact_id": resolved_contact_id,
                    "route_only": input.route_only,
                }),
            )
            .await?;

            let status = if input.route_only { 200 } else { 409 };
            return Ok(json!({
                "http_status": status,
                "response": {
                    "route": "payvy",
                    "forward_to": forward_to,
                }
            }));
        }
        RouteResolution::DecidedVisibooks { newly_decided } => {
            let route_id = if newly_decided {
                if let Some(mid) = message_id.as_deref() {
                    let inserted = store_email_ingest::insert_route(
                        &mut cx.tx,
                        cx.company_id,
                        mid,
                        IngestRoute::Visibooks,
                        None,
                        resolved_contact_id,
                        email_from,
                        cx.now,
                    )
                    .await?;
                    Some(inserted.id)
                } else {
                    None
                }
            } else {
                existing_route.as_ref().map(|r| r.id)
            };

            if input.route_only {
                let event_kind = if newly_decided {
                    "inbox.route_decided"
                } else {
                    "inbox.route_reused"
                };
                cx.emit(
                    event_kind,
                    route_id,
                    json!({
                        "message_id": message_id,
                        "route": "visibooks",
                        "contact_id": resolved_contact_id,
                        "route_only": true,
                    }),
                )
                .await?;
                return Ok(json!({
                    "http_status": 200,
                    "response": {
                        "route": "visibooks",
                    }
                }));
            }
        }
    }

    // ── Step 5: Ignore messages from VisiBooks' own sending domains ──────────
    if is_own_sending_domain(email_from, cx.email_ingest_own_domains) {
        cx.emit(
            "inbox.message_ignored",
            None,
            json!({
                "reason": "own_message",
                "email_from": email_from,
                "message_id": message_id,
            }),
        )
        .await?;
        return Ok(json!({
            "http_status": 200,
            "response": {
                "status": "ignored",
                "reason": "own_message",
            }
        }));
    }

    // ── Step 6: SEAM(inbox_asks) — replies to inbox asks ─────────────────────
    // Missing piece: `inbox_asks` table and `inbox_ask::apply_reply` are not in
    // the rebuild yet. Once implemented, match subject `[VB-<token>]` or
    // `email_headers["in_reply_to"]` / `email_headers["references"]` here; when
    // `input.file.is_none()` and `!is_auto_submitted(&email_headers)`, apply the
    // reply as an answer and return 200 `{ status: "accepted", kind: "ask_reply", ... }`.

    // ── Step 7: SEAM(insurance_requests) — COI certificate filing ────────────
    // Missing piece: `insurance_requests` (COI request tracking awaiting
    // certificate) is not in the rebuild yet. Once implemented, check for a
    // unique non-forwarder contact with exactly one open insurance request and,
    // when `file` is `application/pdf`, file it as that vendor's certificate.

    let meta = EmailEnvelopeMeta {
        email_from: email_from.map(str::to_owned),
        email_subject: email_subject.map(str::to_owned),
        email_received_at: input.email_received_at,
        email_headers,
        dropped_attachments,
    };

    // ── Step 8: File present ─────────────────────────────────────────────────
    if let Some(file) = input.file {
        // Check disallowed declared content type before rejecting by base64 length
        // so unsupported types always report "File type not allowed".
        if let Some(ref ct) = file.content_type {
            let media = ct.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
            if !media.is_empty()
                && media != visibooks_domain::email_ingest::DOCX_CONTENT_TYPE
                && AllowedContentType::parse(&media).is_none()
            {
                return Err(CommandError::refused("unsupported_file_type", "File type not allowed"));
            }
        }
        if file.content_base64.len() > MAX_ATTACHMENT_BASE64_LEN {
            return Err(CommandError::refused("file_too_large", "File must be under 20 MB"));
        }
        let bytes = BASE64_STANDARD
            .decode(&file.content_base64)
            .map_err(|_| CommandError::Invalid("file.content_base64 is not valid standard base64".into()))?;

        let file_type = validate_ingest_file(file.content_type.as_deref(), &bytes)
            .map_err(|e| CommandError::refused(e.code(), e.to_string()))?;

        match file_type {
            IngestFileType::Docx => {
                // Render the Word `.docx` attachment to PDF (#103).
                let docx_filename = input
                    .filename
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .or(file.filename.as_deref())
                    .map(str::to_owned);
                let Some(rendered) = inbox_render::docx_document_async(
                    bytes,
                    docx_filename,
                    meta.email_subject.clone(),
                    meta.email_from.clone(),
                    meta.email_received_at,
                )
                .await
                else {
                    return Err(CommandError::refused(
                        "docx_render_failed",
                        "Could not read the Word document",
                    ));
                };
                return ingest_rendered_document_in_cx(cx, rendered, &meta).await;
            }
            IngestFileType::Attachment(content_type) => {
                let raw_name = input
                    .filename
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .or(file.filename.as_deref());
                let filename = sanitize_email_filename(raw_name, content_type.extension());
                let sha256 = hex::encode(Sha256::digest(&bytes));
                let first_page_text = if content_type == AllowedContentType::Pdf {
                    extract_pdf_first_page_text_async(bytes.clone()).await
                } else {
                    None
                };

                let classification = document_classifier::classify(&ClassifyInput {
                    filename: &filename,
                    content_type: content_type.as_str(),
                    subject: meta.email_subject.as_deref(),
                    sender: meta.email_from.as_deref(),
                    body_text: None,
                    first_page_text: first_page_text.as_deref(),
                });

                if classification.document_type == DocumentType::Bill {
                    // An image classified as a bill is handed to Payvy as a one-page
                    // PDF (#103); if it cannot be converted the original is kept.
                    if content_type != AllowedContentType::Pdf
                        && let Some(pdf) =
                            inbox_render::image_pdf_async(bytes.clone(), content_type.as_str().to_owned()).await
                    {
                        let pdf_sha256 = hex::encode(Sha256::digest(&pdf));
                        let pdf_filename = match filename.rsplit_once('.') {
                            Some((stem, _)) if !stem.is_empty() => format!("{stem}.pdf"),
                            _ => format!("{filename}.pdf"),
                        };
                        return ingest_bill_handoff(
                            cx,
                            &pdf,
                            &pdf_sha256,
                            &pdf_filename,
                            AllowedContentType::Pdf,
                            &classification,
                            &meta,
                            "attachment",
                            false,
                        )
                        .await;
                    }
                    return ingest_bill_handoff(
                        cx,
                        &bytes,
                        &sha256,
                        &filename,
                        content_type,
                        &classification,
                        &meta,
                        "attachment",
                        false,
                    )
                    .await;
                }

                return ingest_receipt(
                    cx,
                    &bytes,
                    &sha256,
                    &filename,
                    content_type,
                    &classification,
                    &meta,
                    "attachment",
                    false,
                )
                .await;
            }
        }
    }

    // ── Step 9: No file — render email body to PDF (#103) ────────────────────
    let Some(rendered) = inbox_render::email_body_document_async(
        input.html_body,
        input.text_body,
        meta.email_subject.clone(),
        meta.email_from.clone(),
        meta.email_received_at,
    )
    .await
    else {
        return Err(CommandError::refused(
            "missing_file_or_body",
            "Missing file or email body",
        ));
    };

    ingest_rendered_document_in_cx(cx, rendered, &meta).await
}

/// Shared post-render classification and persistence pipeline for `#103`
/// rendered documents (`email_body` and `docx_attachment`).
pub(crate) async fn ingest_rendered_document_in_cx(
    cx: &mut Cx<'_>,
    rendered: RenderedDocument,
    meta: &EmailEnvelopeMeta,
) -> Result<Value, CommandError> {
    let filename = sanitize_email_filename(Some(&rendered.filename), "pdf");
    let sha256 =
        normalize_sha256(&rendered.sha256_of_text).unwrap_or_else(|| hex::encode(Sha256::digest(&rendered.pdf)));
    let generated_from = if rendered.generated_from.trim().is_empty() {
        "email_body"
    } else {
        rendered.generated_from.trim()
    };

    let classification = document_classifier::classify(&ClassifyInput {
        filename: &filename,
        content_type: AllowedContentType::Pdf.as_str(),
        subject: meta.email_subject.as_deref(),
        sender: meta.email_from.as_deref(),
        body_text: Some(&rendered.source_text),
        first_page_text: None,
    });

    if classification.document_type == DocumentType::Bill {
        ingest_bill_handoff(
            cx,
            &rendered.pdf,
            &sha256,
            &filename,
            AllowedContentType::Pdf,
            &classification,
            meta,
            generated_from,
            true,
        )
        .await
    } else {
        ingest_receipt(
            cx,
            &rendered.pdf,
            &sha256,
            &filename,
            AllowedContentType::Pdf,
            &classification,
            meta,
            generated_from,
            true,
        )
        .await
    }
}

#[allow(clippy::too_many_arguments)]
async fn ingest_bill_handoff(
    cx: &mut Cx<'_>,
    bytes: &[u8],
    sha256: &str,
    filename: &str,
    content_type: AllowedContentType,
    classification: &ClassificationResult,
    meta: &EmailEnvelopeMeta,
    generated_from: &str,
    include_generated_from_in_response: bool,
) -> Result<Value, CommandError> {
    if let Some(existing) = receipts::find_handoff_by_sha256(&mut cx.tx, sha256).await? {
        cx.emit(
            "inbox.bill_deduplicated",
            Some(existing.id),
            json!({
                "handoff_id": existing.id,
                "sha256": existing.sha256,
                "filename": filename,
                "duplicate": true,
            }),
        )
        .await?;
        return Ok(json!({
            "http_status": 200,
            "response": {
                "status": "accepted",
                "kind": "bill",
                "id": existing.id,
                "duplicate": true,
            }
        }));
    }

    let id = new_id();
    let blob_key = domain_receipt::blob_key(cx.company_id, sha256, content_type);
    let file_size_bytes = i64::try_from(bytes.len()).map_err(|_| CommandError::Invalid("file size overflow".into()))?;
    let had_receipt_blob = receipts::find_by_sha256(&mut cx.tx, sha256).await?.is_some();

    let mut signals = classification.signals.clone();
    if include_generated_from_in_response && !signals.iter().any(|s| s == generated_from) {
        signals.push(generated_from.to_owned());
    }
    let classification_signals = json!({
        "method": classification.method,
        "bill_score": classification.bill_score,
        "receipt_score": classification.receipt_score,
        "signals": signals,
    });

    let handoff = receipts::create_handoff(
        &mut cx.tx,
        cx.company_id,
        NewBillReviewHandoff {
            id,
            receipt_document_id: None,
            destination: HandoffDestination::Payvy,
            status: HandoffStatus::Pending,
            source_type: ReceiptSource::Email,
            document_type: DocumentType::Bill,
            blob_key: &blob_key,
            sha256,
            filename,
            content_type,
            file_size_bytes,
            email_from: meta.email_from.as_deref(),
            email_subject: meta.email_subject.as_deref(),
            email_received_at: meta.email_received_at,
            generated_from: Some(generated_from),
            email_headers: meta.email_headers.clone(),
            dropped_attachments: meta.dropped_attachments.clone(),
            classification_signals,
            handed_off_by_kind: Some(ActorKind::System),
            handed_off_by_id: None,
            external_reference: None,
        },
        cx.now,
    )
    .await?;

    cx.emit(
        "inbox.bill_handed_off",
        Some(handoff.id),
        json!({
            "handoff_id": handoff.id,
            "destination": handoff.destination,
            "status": handoff.status,
            "source_type": handoff.source_type,
            "document_type": handoff.document_type,
            "filename": handoff.filename,
            "content_type": handoff.content_type,
            "file_size_bytes": handoff.file_size_bytes,
            "sha256": handoff.sha256,
            "generated_from": handoff.generated_from,
        }),
    )
    .await?;

    if !cx.preview {
        cx.blobs
            .put(&handoff.blob_key, bytes, handoff.content_type.as_str())
            .await
            .map_err(|e| CommandError::Internal(e.into()))?;
        if !had_receipt_blob {
            cx.defer_blob_delete_on_rollback(handoff.blob_key.clone());
        }
        // SEAM(#130): dispatch outbound bill-review hand-off to Payvy once the
        // Payvy bill-review boundary delivery (#130) is finalized.
        // SEAM(inbox_asks): link resend document to matching inbox ask once
        // `inbox_asks` lands.
    }

    let mut response = json!({
        "status": "accepted",
        "kind": "bill",
        "id": handoff.id,
    });
    if include_generated_from_in_response {
        response["generated_from"] = json!(generated_from);
    }
    Ok(json!({
        "http_status": 202,
        "response": response,
    }))
}

#[allow(clippy::too_many_arguments)]
async fn ingest_receipt(
    cx: &mut Cx<'_>,
    bytes: &[u8],
    sha256: &str,
    filename: &str,
    content_type: AllowedContentType,
    classification: &ClassificationResult,
    meta: &EmailEnvelopeMeta,
    generated_from: &str,
    include_generated_from_in_response: bool,
) -> Result<Value, CommandError> {
    if let Some(existing) = receipts::find_by_sha256(&mut cx.tx, sha256).await? {
        cx.emit(
            "inbox.receipt_deduplicated",
            Some(existing.id),
            json!({
                "receipt_document_id": existing.id,
                "sha256": existing.sha256,
                "filename": filename,
                "duplicate": true,
            }),
        )
        .await?;
        return Ok(json!({
            "http_status": 200,
            "response": {
                "status": "accepted",
                "kind": "receipt",
                "id": existing.id,
                "duplicate": true,
            }
        }));
    }

    let id = new_id();
    let blob_key = domain_receipt::blob_key(cx.company_id, sha256, content_type);
    let file_size_bytes = i64::try_from(bytes.len()).map_err(|_| CommandError::Invalid("file size overflow".into()))?;
    let had_handoff_blob = receipts::count_handoffs_by_blob_key(&mut cx.tx, &blob_key).await? > 0;

    let doc_type = match classification.document_type {
        DocumentType::Receipt => ReceiptDocumentType::Receipt,
        DocumentType::Unknown | DocumentType::Bill => ReceiptDocumentType::Unknown,
    };

    let mut signals = classification.signals.clone();
    if include_generated_from_in_response && !signals.iter().any(|s| s == generated_from) {
        signals.push(generated_from.to_owned());
    }
    let classification_signals = json!({
        "method": classification.method,
        "bill_score": classification.bill_score,
        "receipt_score": classification.receipt_score,
        "signals": signals,
    });

    let row = receipts::create(
        &mut cx.tx,
        cx.company_id,
        NewReceiptDocument {
            id,
            source_type: ReceiptSource::Email,
            status: ReceiptStatus::Received,
            document_type: doc_type,
            blob_key: &blob_key,
            sha256,
            filename,
            content_type,
            file_size_bytes,
            email_from: meta.email_from.as_deref(),
            email_subject: meta.email_subject.as_deref(),
            email_received_at: meta.email_received_at,
            generated_from: Some(generated_from),
            classification_signals,
            email_headers: meta.email_headers.clone(),
            dropped_attachments: meta.dropped_attachments.clone(),
            extracted_merchant_name: None,
            extracted_transaction_date: None,
            extracted_total_cents: None,
            extracted_tax_cents: None,
            extracted_currency: "USD",
            extracted_card_last4: None,
            extraction_result: json!({}),
            extraction_method: None,
            extraction_version: 1,
            extraction_success: None,
            extraction_error: None,
            extraction_duration_ms: None,
            page_count: None,
            missing_required_fields: json!([]),
            contact_id: None,
            imported_transaction_id: None,
            attached_at: None,
            uploaded_by: None,
            archived_at: None,
        },
        cx.now,
    )
    .await?;

    cx.emit(
        "inbox.receipt_ingested",
        Some(row.id),
        json!({
            "receipt_document_id": row.id,
            "source_type": row.source_type,
            "status": row.status,
            "document_type": row.document_type,
            "filename": row.filename,
            "content_type": row.content_type,
            "file_size_bytes": row.file_size_bytes,
            "sha256": row.sha256,
            "generated_from": row.generated_from,
        }),
    )
    .await?;

    if !cx.preview {
        cx.blobs
            .put(&row.blob_key, bytes, row.content_type.as_str())
            .await
            .map_err(|e| CommandError::Internal(e.into()))?;
        if !had_handoff_blob {
            cx.defer_blob_delete_on_rollback(row.blob_key.clone());
        }
    }
    // Queue extraction/OCR (#105) inside this transaction, as `receipt.upload` does.
    receipts::enqueue_extraction_job(&mut cx.tx, cx.company_id, row.id, None, cx.now).await?;

    let mut response = json!({
        "status": "accepted",
        "kind": "receipt",
        "id": row.id,
    });
    if include_generated_from_in_response {
        response["generated_from"] = json!(generated_from);
    }
    Ok(json!({
        "http_status": 202,
        "response": response,
    }))
}

/// Best-effort extraction of page 1 text from a PDF using `lopdf` for
/// classification preview (capped at 4000 characters, NUL bytes stripped).
///
/// The bytes come from an untrusted sender, and a PDF parser can panic on
/// malformed input; a panic here would abort the request instead of simply
/// classifying without page text, so it is caught and treated as "no text".
async fn extract_pdf_first_page_text_async(bytes: Vec<u8>) -> Option<String> {
    tokio::task::spawn_blocking(move || extract_pdf_first_page_text(&bytes))
        .await
        .ok()
        .flatten()
}

fn extract_pdf_first_page_text(bytes: &[u8]) -> Option<String> {
    let raw = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let doc = lopdf::Document::load_mem(bytes).ok()?;
        let first_page = doc.get_pages().keys().copied().min()?;
        doc.extract_text(&[first_page]).ok()
    }))
    .ok()
    .flatten()?;
    let cleaned = raw.replace('\0', "");
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(truncate_chars(trimmed, MAX_PDF_PREVIEW_CHARS))
    }
}

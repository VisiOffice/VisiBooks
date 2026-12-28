mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use chrono::{Duration, NaiveDate, TimeZone, Utc};
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde_json::json;
use sha2::{Digest, Sha256};
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::attachment::AllowedContentType;
use visibooks_domain::permissions::{Permission, Role};
use visibooks_domain::receipt::{MAX_RECEIPT_BYTES, ReceiptDocumentType, ReceiptSource, ReceiptStatus};
use visibooks_store::bank_transactions::{self, NewImportedTransaction};
use visibooks_store::receipts::{self, NewReceiptDocument};

fn pdf_bytes(body: &[u8]) -> Vec<u8> {
    let mut out = b"%PDF-1.7\n".to_vec();
    out.extend_from_slice(body);
    out
}

fn png_bytes(tag: &[u8]) -> Vec<u8> {
    let mut out = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D];
    out.extend_from_slice(tag);
    out
}

fn jpeg_bytes(tag: &[u8]) -> Vec<u8> {
    let mut out = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00];
    out.extend_from_slice(tag);
    out
}

fn gif_bytes() -> Vec<u8> {
    b"GIF89a\x01\x00\x01\x00\x00\x00\x00;".to_vec()
}

fn webp_bytes() -> Vec<u8> {
    b"RIFF\x10\x00\x00\x00WEBPVP8 \x04\x00\x00\x00".to_vec()
}

async fn get_http(app: &TestApp, uri: &str) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let req = Request::get(uri).body(Body::empty()).unwrap();
    let res = visibooks_server::router(app.state.clone()).oneshot(req).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let body = res.into_body().collect().await.unwrap().to_bytes().to_vec();
    (status, headers, body)
}

async fn setup_imported_transaction(
    app: &TestApp,
    actor: &visibooks_server::Actor,
    company: Uuid,
    description: &str,
    amount_cents: i64,
    posted_on: NaiveDate,
) -> Uuid {
    let gl = TestApp::ok(
        app.run(
            actor,
            company,
            "account.create",
            json!({
                "name": format!("Checking {}", visibooks_store::new_id()),
                "account_type": "asset",
                "sub_type": "cash",
            }),
        )
        .await,
    );
    let gl_id = Uuid::parse_str(gl["account"]["id"].as_str().unwrap()).unwrap();
    let conn = TestApp::ok(
        app.run(
            actor,
            company,
            "connection.create",
            json!({
                "provider": "csv",
                "name": "Business Checking",
                "account_ids": [gl_id],
            }),
        )
        .await,
    );
    let conn_id = Uuid::parse_str(conn["connection"]["id"].as_str().unwrap()).unwrap();
    let feed_account_id = Uuid::parse_str(
        conn["connection"]["feed_accounts"].as_array().unwrap()[0]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();

    let mut tx = app.store.begin(company).await.unwrap();
    let now = Utc.with_ymd_and_hms(2026, 3, 15, 12, 0, 0).unwrap();
    let ext_id = format!("ext-{}", visibooks_store::new_id());
    let raw_payload = json!({});
    let outcome = bank_transactions::insert_imported(
        &mut tx,
        company,
        &NewImportedTransaction {
            connection_id: conn_id,
            feed_account_id,
            external_id: &ext_id,
            posted_on,
            description: Some(description),
            amount: Cents(amount_cents),
            currency: "USD",
            raw_payload: &raw_payload,
            memo: None,
            contact_id: None,
            batch_ref: None,
        },
        now,
    )
    .await
    .unwrap();
    let txn_id = outcome.transaction().id;
    tx.commit().await.unwrap();
    txn_id
}

/// Ports `spec/requests/api/books/receipt_documents_spec.rb` (`POST /api/books/receipt_documents`):
/// accepts all 5 allowed attachment types, stores under content-hash blob keys,
/// deduplicates by SHA-256 per company returning `existing: true`, and rejects
/// disallowed, spoofed, empty, and oversized uploads.
#[tokio::test]
async fn upload_all_allowed_types_dedupe_and_rejects_invalid_and_oversized() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let alice = app.person("Alice").await;
    let company = app.company(&alice).await;
    let other_company = app.company(&alice).await;

    struct Sample<'a> {
        filename: &'a str,
        declared_ct: Option<&'a str>,
        bytes: Vec<u8>,
        expected_ct: &'a str,
        expected_ext: &'a str,
    }
    let samples = [
        Sample {
            filename: "receipt.pdf",
            declared_ct: Some("application/pdf"),
            bytes: pdf_bytes(b"coffee-receipt"),
            expected_ct: "application/pdf",
            expected_ext: ".pdf",
        },
        Sample {
            filename: "receipt.png",
            declared_ct: None,
            bytes: png_bytes(b"png-receipt"),
            expected_ct: "image/png",
            expected_ext: ".png",
        },
        Sample {
            filename: "photo.jpg",
            declared_ct: Some("image/jpeg"),
            bytes: jpeg_bytes(b"jpg-receipt"),
            expected_ct: "image/jpeg",
            expected_ext: ".jpg",
        },
        Sample {
            filename: "scan.gif",
            declared_ct: None,
            bytes: gif_bytes(),
            expected_ct: "image/gif",
            expected_ext: ".gif",
        },
        Sample {
            filename: "mobile.webp",
            declared_ct: Some("image/webp"),
            bytes: webp_bytes(),
            expected_ct: "image/webp",
            expected_ext: ".webp",
        },
    ];

    let mut png_id = Uuid::nil();
    for Sample {
        filename,
        declared_ct,
        bytes,
        expected_ct,
        expected_ext,
    } in &samples
    {
        let mut payload = json!({
            "filename": filename,
            "content_base64": BASE64_STANDARD.encode(bytes),
        });
        if let Some(ct) = declared_ct {
            payload["content_type"] = json!(ct);
        }

        let res = TestApp::ok(app.run(&alice, company, "receipt.upload", payload).await);
        assert_eq!(res["existing"], false);
        assert!(res["document_url"].as_str().unwrap().contains("token="));

        let doc = &res["receipt_document"];
        let id = Uuid::parse_str(doc["id"].as_str().unwrap()).unwrap();
        if *expected_ct == "image/png" {
            png_id = id;
        }
        let expected_sha = hex::encode(Sha256::digest(bytes));
        assert_eq!(doc["source_type"], "upload");
        assert_eq!(doc["status"], "received");
        assert_eq!(doc["document_type"], "receipt");
        assert_eq!(doc["filename"], *filename);
        assert_eq!(doc["content_type"], *expected_ct);
        assert_eq!(doc["file_size_bytes"], bytes.len() as i64);
        assert_eq!(doc["sha256"], expected_sha);
        assert!(doc.get("blob_key").is_none(), "internal blob_key must not leak");

        let stored = {
            let mut tx = app.store.begin(company).await.unwrap();
            receipts::get(&mut tx, id).await.unwrap().unwrap()
        };
        assert_eq!(
            stored.blob_key,
            format!("companies/{company}/receipts/{expected_sha}{expected_ext}")
        );
        assert_eq!(
            stored.classification_signals,
            json!({ "method": "manual_upload", "signals": ["manual_receipt_upload"] })
        );
        assert_eq!(
            app.state.blobs.get(&stored.blob_key).await.unwrap(),
            Some(bytes.clone())
        );
    }

    // Duplicate upload in the same company returns the existing record with existing: true.
    let dup = TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.upload",
            json!({
                "filename": "renamed-copy.png",
                "content_base64": BASE64_STANDARD.encode(png_bytes(b"png-receipt")),
            }),
        )
        .await,
    );
    assert_eq!(dup["existing"], true);
    assert_eq!(dup["receipt_document"]["id"], png_id.to_string());
    assert_eq!(dup["receipt_document"]["filename"], "receipt.png");
    assert!(dup["document_url"].as_str().unwrap().contains("token="));

    // Same file in a different company creates an independent receipt (SHA-256 is unique per company).
    let other_res = TestApp::ok(
        app.run(
            &alice,
            other_company,
            "receipt.upload",
            json!({
                "filename": "receipt.png",
                "content_base64": BASE64_STANDARD.encode(png_bytes(b"png-receipt")),
            }),
        )
        .await,
    );
    assert_eq!(other_res["existing"], false);
    assert_ne!(other_res["receipt_document"]["id"], png_id.to_string());

    // Preview upload rolls back DB row and does not persist blob.
    let preview_bytes = pdf_bytes(b"preview-only-receipt");
    let preview_sha = hex::encode(Sha256::digest(&preview_bytes));
    let preview_res = TestApp::ok(
        app.preview(
            &alice,
            company,
            "receipt.upload",
            json!({
                "filename": "preview.pdf",
                "content_base64": BASE64_STANDARD.encode(&preview_bytes),
            }),
        )
        .await,
    );
    assert_eq!(preview_res["preview"], true);
    assert_eq!(preview_res["existing"], false);
    let preview_key = format!("companies/{company}/receipts/{preview_sha}.pdf");
    assert_eq!(app.state.blobs.get(&preview_key).await.unwrap(), None);

    // Rejects unsupported MIME type, spoofed bytes, empty payload, and > 20 MB.
    let err_txt = app
        .run(
            &alice,
            company,
            "receipt.upload",
            json!({
                "filename": "notes.txt",
                "content_type": "text/plain",
                "content_base64": BASE64_STANDARD.encode(b"plain text"),
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(err_txt.code(), "unsupported_file_type");
    assert_eq!(err_txt.to_string(), "File type not allowed");

    let err_spoof = app
        .run(
            &alice,
            company,
            "receipt.upload",
            json!({
                "filename": "fake.pdf",
                "content_type": "application/pdf",
                "content_base64": BASE64_STANDARD.encode(png_bytes(b"actually-png")),
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(err_spoof.code(), "unsupported_file_type");

    let err_empty = app
        .run(
            &alice,
            company,
            "receipt.upload",
            json!({
                "filename": "empty.pdf",
                "content_base64": "",
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(err_empty.code(), "empty_file");
    assert_eq!(err_empty.to_string(), "File is required");

    let mut over_limit = vec![b'x'; MAX_RECEIPT_BYTES + 1];
    over_limit[..5].copy_from_slice(b"%PDF-");
    let err_big = app
        .run(
            &alice,
            company,
            "receipt.upload",
            json!({
                "filename": "huge.pdf",
                "content_base64": BASE64_STANDARD.encode(&over_limit),
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(err_big.code(), "file_too_large");
    assert_eq!(err_big.to_string(), "File must be under 20 MB");
}

/// Ports `spec/requests/api/books/receipt_documents_spec.rb` (`GET /api/books/receipt_documents`):
/// filters by status and document_type, computes unfiltered 30-day stats including
/// `unknown`, excludes documents older than 30 days from stats, and serializes
/// possible duplicate warnings.
#[tokio::test]
async fn list_filters_30_day_stats_unknown_and_possible_duplicate_serialization() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let alice = app.person("Alice").await;
    let company = app.company(&alice).await;

    let now = Utc.with_ymd_and_hms(2026, 4, 15, 12, 0, 0).unwrap();
    let old_time = now - Duration::days(35);

    // Insert an old receipt (> 30 days ago) so we can assert 30-day stats exclude it.
    app.set_now(old_time);
    let old_upload = TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.upload",
            json!({
                "filename": "old.png",
                "content_base64": BASE64_STANDARD.encode(png_bytes(b"old-receipt")),
            }),
        )
        .await,
    );
    let old_id = Uuid::parse_str(old_upload["receipt_document"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.update",
            json!({
                "id": old_id,
                "extracted_merchant_name": "Old Vendor",
                "extracted_total_cents": 500,
            }),
        )
        .await,
    );

    // Now move clock to `now` and create recent receipts of different statuses/types.
    app.set_now(now);

    // 1. Ready receipt (with possible_duplicate populated in extraction_result).
    let orig_id = visibooks_store::new_id();
    let dup_id = visibooks_store::new_id();
    let err_id = visibooks_store::new_id();
    let unknown_id = visibooks_store::new_id();
    {
        let mut tx = app.store.begin(company).await.unwrap();

        receipts::create(
            &mut tx,
            company,
            NewReceiptDocument {
                id: orig_id,
                source_type: ReceiptSource::Upload,
                status: ReceiptStatus::Ready,
                document_type: ReceiptDocumentType::Receipt,
                blob_key: &format!("companies/{company}/receipts/{}.png", "1".repeat(64)),
                sha256: &"1".repeat(64),
                filename: "orig.png",
                content_type: AllowedContentType::Png,
                file_size_bytes: 128,
                email_from: None,
                email_subject: None,
                email_received_at: None,
                generated_from: None,
                classification_signals: json!({}),
                email_headers: json!({}),
                dropped_attachments: json!([]),
                extracted_merchant_name: Some("HOME DEPOT"),
                extracted_transaction_date: Some(NaiveDate::from_ymd_opt(2026, 3, 10).unwrap()),
                extracted_total_cents: Some(41_721),
                extracted_tax_cents: None,
                extracted_currency: "USD",
                extracted_card_last4: None,
                extraction_result: json!({}),
                extraction_method: Some("ocr"),
                extraction_version: 3,
                extraction_success: Some(true),
                extraction_error: None,
                extraction_duration_ms: Some(120),
                page_count: Some(1),
                missing_required_fields: json!([]),
                contact_id: None,
                imported_transaction_id: None,
                attached_at: None,
                uploaded_by: None,
                archived_at: None,
            },
            now - Duration::hours(4),
        )
        .await
        .unwrap();

        receipts::create(
            &mut tx,
            company,
            NewReceiptDocument {
                id: dup_id,
                source_type: ReceiptSource::Upload,
                status: ReceiptStatus::Ready,
                document_type: ReceiptDocumentType::Receipt,
                blob_key: &format!("companies/{company}/receipts/{}.png", "2".repeat(64)),
                sha256: &"2".repeat(64),
                filename: "dup.png",
                content_type: AllowedContentType::Png,
                file_size_bytes: 128,
                email_from: None,
                email_subject: None,
                email_received_at: None,
                generated_from: None,
                classification_signals: json!({}),
                email_headers: json!({}),
                dropped_attachments: json!([]),
                extracted_merchant_name: Some("Home Depot #2211"),
                extracted_transaction_date: Some(NaiveDate::from_ymd_opt(2026, 3, 10).unwrap()),
                extracted_total_cents: Some(41_721),
                extracted_tax_cents: None,
                extracted_currency: "USD",
                extracted_card_last4: None,
                extraction_result: json!({
                    "possible_duplicate": {
                        "receipt_document_id": orig_id,
                        "confidence": 0.9,
                        "reasons": ["exact amount", "same date", "merchant match"],
                        "message": format!("Possible duplicate of receipt #{orig_id} (exact amount + same date + merchant match)")
                    }
                }),
                extraction_method: Some("ocr"),
                extraction_version: 3,
                extraction_success: Some(true),
                extraction_error: None,
                extraction_duration_ms: Some(150),
                page_count: Some(1),
                missing_required_fields: json!([]),
                contact_id: None,
                imported_transaction_id: None,
                attached_at: None,
                uploaded_by: None,
                archived_at: None,
            },
            now - Duration::hours(3),
        )
        .await
        .unwrap();

        receipts::create(
            &mut tx,
            company,
            NewReceiptDocument {
                id: err_id,
                source_type: ReceiptSource::Email,
                status: ReceiptStatus::Error,
                document_type: ReceiptDocumentType::Receipt,
                blob_key: &format!("companies/{company}/receipts/{}.pdf", "3".repeat(64)),
                sha256: &"3".repeat(64),
                filename: "corrupt.pdf",
                content_type: AllowedContentType::Pdf,
                file_size_bytes: 512,
                email_from: Some("billing@vendor.test"),
                email_subject: Some("Receipt"),
                email_received_at: Some(now - Duration::hours(2)),
                generated_from: None,
                classification_signals: json!({}),
                email_headers: json!({}),
                dropped_attachments: json!([]),
                extracted_merchant_name: None,
                extracted_transaction_date: None,
                extracted_total_cents: None,
                extracted_tax_cents: None,
                extracted_currency: "USD",
                extracted_card_last4: None,
                extraction_result: json!({}),
                extraction_method: Some("pdftotext"),
                extraction_version: 3,
                extraction_success: Some(false),
                extraction_error: Some("OCR timed out"),
                extraction_duration_ms: Some(3000),
                page_count: Some(1),
                missing_required_fields: json!(["total", "merchant"]),
                contact_id: None,
                imported_transaction_id: None,
                attached_at: None,
                uploaded_by: None,
                archived_at: None,
            },
            now - Duration::hours(2),
        )
        .await
        .unwrap();

        receipts::create(
            &mut tx,
            company,
            NewReceiptDocument {
                id: unknown_id,
                source_type: ReceiptSource::Email,
                status: ReceiptStatus::NeedsReview,
                document_type: ReceiptDocumentType::Unknown,
                blob_key: &format!("companies/{company}/receipts/{}.pdf", "4".repeat(64)),
                sha256: &"4".repeat(64),
                filename: "unknown.pdf",
                content_type: AllowedContentType::Pdf,
                file_size_bytes: 456,
                email_from: Some("vendor@example.test"),
                email_subject: Some("Attachment"),
                email_received_at: Some(now - Duration::hours(1)),
                generated_from: None,
                classification_signals: json!({}),
                email_headers: json!({}),
                dropped_attachments: json!([]),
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
            now - Duration::hours(1),
        )
        .await
        .unwrap();

        tx.commit().await.unwrap();
    }

    // Unfiltered list returns all 5 receipts newest first, while 30-day stats count only the 4 recent ones.
    let listed = TestApp::ok(app.run(&alice, company, "receipt.list", empty()).await);
    let docs = listed["receipt_documents"].as_array().unwrap();
    assert_eq!(docs.len(), 5);
    assert_eq!(docs[0]["id"], unknown_id.to_string());
    assert_eq!(docs[4]["id"], old_id.to_string());

    let stats = &listed["stats"];
    assert_eq!(stats["total"], 4);
    assert_eq!(stats["ready"], 2);
    assert_eq!(stats["needs_review"], 1);
    assert_eq!(stats["error"], 1);
    assert_eq!(stats["attached"], 0);
    assert_eq!(stats["unknown"], 1);
    assert_eq!(
        stats["coverage"],
        json!({
            "window_days": 30,
            "candidate_transaction_count": 0,
            "covered_transaction_count": 0,
            "missing_transaction_count": 0,
            "covered_spend_cents": 0,
            "missing_spend_cents": 0,
            "high_risk_missing_count": 0,
            "coverage_pct": 100.0,
        })
    );

    // Filtering by document_type narrows the returned list but keeps 30-day stats company-wide.
    let unknown_only = TestApp::ok(
        app.run(&alice, company, "receipt.list", json!({ "document_type": "unknown" }))
            .await,
    );
    assert_eq!(unknown_only["receipt_documents"].as_array().unwrap().len(), 1);
    assert_eq!(unknown_only["receipt_documents"][0]["id"], unknown_id.to_string());
    assert_eq!(unknown_only["stats"]["total"], 4);
    assert_eq!(unknown_only["stats"]["unknown"], 1);

    // Filtering by status=error returns only the error receipt.
    let errors_only = TestApp::ok(
        app.run(&alice, company, "receipt.list", json!({ "status": "error" }))
            .await,
    );
    assert_eq!(errors_only["receipt_documents"].as_array().unwrap().len(), 1);
    assert_eq!(errors_only["receipt_documents"][0]["id"], err_id.to_string());
    assert_eq!(errors_only["receipt_documents"][0]["extraction_error"], "OCR timed out");

    // Get serializes possible duplicate warnings (ports Rails spec).
    let dup_detail = TestApp::ok(app.run(&alice, company, "receipt.get", json!({ "id": dup_id })).await);
    assert_eq!(
        dup_detail["receipt_document"]["possible_duplicate_receipt_document_id"],
        orig_id.to_string()
    );
    assert!(
        dup_detail["receipt_document"]["possible_duplicate_match_reason"]
            .as_str()
            .unwrap()
            .contains("Possible duplicate of receipt")
    );
}

#[tokio::test]
async fn get_returns_signed_download_url_that_serves_bytes_and_expires_after_one_hour() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let alice = app.person("Alice").await;
    let company = app.company(&alice).await;
    let t0 = Utc.with_ymd_and_hms(2026, 5, 1, 10, 0, 0).unwrap();
    app.set_now(t0);

    let bytes = pdf_bytes(b"downloadable-receipt-body");
    let uploaded = TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.upload",
            json!({
                "filename": "lunch-receipt.pdf",
                "content_base64": BASE64_STANDARD.encode(&bytes),
            }),
        )
        .await,
    );
    let id = Uuid::parse_str(uploaded["receipt_document"]["id"].as_str().unwrap()).unwrap();

    let fetched = TestApp::ok(app.run(&alice, company, "receipt.get", json!({ "id": id })).await);
    let url = fetched["document_url"].as_str().unwrap();
    assert_eq!(fetched["receipt_document"]["filename"], "lunch-receipt.pdf");
    assert_eq!(fetched["receipt_document"]["extraction_version"], 1);
    assert_eq!(
        fetched["receipt_document"]["classification_signals"]["signals"][0],
        "manual_receipt_upload"
    );

    let (status, headers, body) = get_http(&app, url).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, bytes);
    assert_eq!(headers.get(header::CONTENT_TYPE).unwrap(), "application/pdf");
    assert!(
        headers
            .get(header::CONTENT_DISPOSITION)
            .unwrap()
            .to_str()
            .unwrap()
            .contains("lunch-receipt.pdf")
    );

    // Advance clock past 1 hour: signed URL must expire.
    app.set_now(t0 + Duration::seconds(3601));
    let (expired_status, _, _) = get_http(&app, url).await;
    assert_eq!(expired_status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn update_recomputes_status_validates_fields_and_participates_in_contact_merge() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let alice = app.person("Alice").await;
    let company = app.company(&alice).await;
    let other_company = app.company(&alice).await;

    let vendor_a = TestApp::ok(
        app.run(
            &alice,
            company,
            "contact.create",
            json!({ "name": "Blue Bottle Coffee", "contact_type": "vendor" }),
        )
        .await,
    )["contact"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let vendor_b = TestApp::ok(
        app.run(
            &alice,
            company,
            "contact.create",
            json!({ "name": "Blue Bottle Inc", "contact_type": "vendor" }),
        )
        .await,
    )["contact"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let other_vendor = TestApp::ok(
        app.run(
            &alice,
            other_company,
            "contact.create",
            json!({ "name": "Foreign Vendor", "contact_type": "vendor" }),
        )
        .await,
    )["contact"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let uploaded = TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.upload",
            json!({
                "filename": "coffee.png",
                "content_base64": BASE64_STANDARD.encode(png_bytes(b"coffee-update")),
            }),
        )
        .await,
    );
    let id = Uuid::parse_str(uploaded["receipt_document"]["id"].as_str().unwrap()).unwrap();
    assert_eq!(uploaded["receipt_document"]["status"], "received");

    // 1. Total only (no merchant/date) -> needs_review.
    let step1 = TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.update",
            json!({ "id": id, "extracted_total_cents": 1875 }),
        )
        .await,
    );
    assert_eq!(step1["receipt_document"]["status"], "needs_review");

    // 2. Adding merchant -> ready; also set tax, currency (lowercased -> uppercased), card_last4, contact_id.
    let step2 = TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.update",
            json!({
                "id": id,
                "extracted_merchant_name": "Blue Bottle Coffee",
                "extracted_tax_cents": 150,
                "extracted_currency": "cad",
                "extracted_card_last4": "4242",
                "contact_id": vendor_b,
            }),
        )
        .await,
    );
    assert_eq!(step2["receipt_document"]["status"], "ready");
    assert_eq!(step2["receipt_document"]["extracted_currency"], "CAD");
    assert_eq!(step2["receipt_document"]["extracted_card_last4"], "4242");
    assert_eq!(step2["receipt_document"]["contact_id"], vendor_b);

    // 3. Clearing merchant while setting date -> stays ready.
    let step3 = TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.update",
            json!({
                "id": id,
                "extracted_merchant_name": null,
                "extracted_transaction_date": "2026-03-13",
            }),
        )
        .await,
    );
    assert_eq!(step3["receipt_document"]["status"], "ready");
    assert!(step3["receipt_document"]["extracted_merchant_name"].is_null());
    assert_eq!(step3["receipt_document"]["extracted_transaction_date"], "2026-03-13");

    // 4. Marking document_type = unknown forces needs_review even with total + date.
    let step4 = TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.update",
            json!({ "id": id, "document_type": "unknown" }),
        )
        .await,
    );
    assert_eq!(step4["receipt_document"]["status"], "needs_review");
    assert_eq!(step4["receipt_document"]["document_type"], "unknown");

    // 5. Restoring document_type = receipt recomputes back to ready.
    let step5 = TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.update",
            json!({ "id": id, "document_type": "receipt" }),
        )
        .await,
    );
    assert_eq!(step5["receipt_document"]["status"], "ready");

    // 6. No-op update fails with no_change.
    assert_eq!(
        code(
            app.run(
                &alice,
                company,
                "receipt.update",
                json!({ "id": id, "document_type": "receipt" }),
            )
            .await
        ),
        "no_change"
    );

    // 7. Cross-company contact_id is refused as not_found; bad card_last4/currency refused as invalid_input.
    assert_eq!(
        code(
            app.run(
                &alice,
                company,
                "receipt.update",
                json!({ "id": id, "contact_id": other_vendor }),
            )
            .await
        ),
        "not_found"
    );
    assert_eq!(
        code(
            app.run(
                &alice,
                company,
                "receipt.update",
                json!({ "id": id, "extracted_card_last4": "12ab" }),
            )
            .await
        ),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(
                &alice,
                company,
                "receipt.update",
                json!({ "id": id, "extracted_currency": "US" }),
            )
            .await
        ),
        "invalid_input"
    );

    // 8. Merging vendor_b into vendor_a reassigns receipt_documents.contact_id!
    let merge_input = json!({ "survivor_contact_id": vendor_a, "merged_contact_id": vendor_b });
    TestApp::ok(app.confirm(&alice, company, "contact.merge", merge_input).await);

    let after_merge = TestApp::ok(app.run(&alice, company, "receipt.get", json!({ "id": id })).await);
    assert_eq!(after_merge["receipt_document"]["contact_id"], vendor_a);
}

/// Ports `spec/requests/api/books/receipt_documents_spec.rb` (`POST /api/books/receipt_documents/:id/attach`):
/// attaches the receipt to an imported transaction in the same company, creates the
/// transaction attachment exactly once, reuses any existing attachment with the same
/// SHA-256, and enforces company isolation.
#[tokio::test]
async fn attach_links_receipt_to_transaction_and_dedupes_attachment_by_sha256() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let alice = app.person("Alice").await;
    let company = app.company(&alice).await;
    let other_company = app.company(&alice).await;

    let txn_id = setup_imported_transaction(
        &app,
        &alice,
        company,
        "BLUE BOTTLE COFFEE",
        -1875,
        NaiveDate::from_ymd_opt(2026, 3, 13).unwrap(),
    )
    .await;
    let other_txn_id = setup_imported_transaction(
        &app,
        &alice,
        other_company,
        "OTHER CO COFFEE",
        -1875,
        NaiveDate::from_ymd_opt(2026, 3, 13).unwrap(),
    )
    .await;

    let bytes = png_bytes(b"attachable-receipt-1");
    let expected_sha = hex::encode(Sha256::digest(&bytes));
    let uploaded = TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.upload",
            json!({
                "filename": "attach.png",
                "content_base64": BASE64_STANDARD.encode(&bytes),
            }),
        )
        .await,
    );
    let receipt_id = Uuid::parse_str(uploaded["receipt_document"]["id"].as_str().unwrap()).unwrap();

    // Cross-company transaction is invisible (not_found via RLS).
    assert_eq!(
        code(
            app.run(
                &alice,
                company,
                "receipt.attach",
                json!({ "id": receipt_id, "imported_transaction_id": other_txn_id }),
            )
            .await
        ),
        "not_found"
    );

    // First attach creates one attachment on the imported transaction and marks receipt attached.
    let attached = TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.attach",
            json!({ "id": receipt_id, "imported_transaction_id": txn_id }),
        )
        .await,
    );
    assert_eq!(attached["reused_attachment"], false);
    assert_eq!(attached["imported_transaction_id"], txn_id.to_string());
    assert_eq!(attached["receipt_document"]["status"], "attached");
    assert_eq!(
        attached["receipt_document"]["imported_transaction_id"],
        txn_id.to_string()
    );
    assert!(attached["receipt_document"]["attached_at"].is_string());
    let first_att_id = attached["attachment_id"].as_str().unwrap().to_owned();

    // Transaction has exactly 1 attachment, and its bytes are downloadable via attachment.get.
    let txn_atts = TestApp::ok(
        app.run(
            &alice,
            company,
            "attachment.list",
            json!({ "record_type": "imported_transaction", "record_id": txn_id }),
        )
        .await,
    );
    assert_eq!(txn_atts["attachments"].as_array().unwrap().len(), 1);
    assert_eq!(txn_atts["attachments"][0]["id"], first_att_id);
    assert_eq!(txn_atts["attachments"][0]["sha256"], expected_sha);

    let att_detail = TestApp::ok(
        app.run(&alice, company, "attachment.get", json!({ "id": first_att_id }))
            .await,
    );
    let (dl_status, _, dl_bytes) = get_http(&app, att_detail["download_url"].as_str().unwrap()).await;
    assert_eq!(dl_status, StatusCode::OK);
    assert_eq!(dl_bytes, bytes);

    // Re-attaching the receipt reuses the existing attachment with the same SHA-256 (still only 1!).
    let reattached = TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.attach",
            json!({ "id": receipt_id, "imported_transaction_id": txn_id }),
        )
        .await,
    );
    assert_eq!(reattached["reused_attachment"], true);
    assert_eq!(reattached["attachment_id"], first_att_id);

    let txn_atts_after = TestApp::ok(
        app.run(
            &alice,
            company,
            "attachment.list",
            json!({ "record_type": "imported_transaction", "record_id": txn_id }),
        )
        .await,
    );
    assert_eq!(txn_atts_after["attachments"].as_array().unwrap().len(), 1);

    // An attached receipt cannot be moved to a different transaction.
    let second_txn_id = setup_imported_transaction(
        &app,
        &alice,
        company,
        "BLUE BOTTLE COFFEE 2",
        -1875,
        NaiveDate::from_ymd_opt(2026, 3, 14).unwrap(),
    )
    .await;
    assert_eq!(
        code(
            app.run(
                &alice,
                company,
                "receipt.attach",
                json!({ "id": receipt_id, "imported_transaction_id": second_txn_id }),
            )
            .await
        ),
        "receipt_already_attached"
    );
    let second_txn_atts = TestApp::ok(
        app.run(
            &alice,
            company,
            "attachment.list",
            json!({ "record_type": "imported_transaction", "record_id": second_txn_id }),
        )
        .await,
    );
    assert_eq!(second_txn_atts["attachments"].as_array().unwrap().len(), 0);

    // Pre-existing attachment uploaded directly to the transaction is also reused by receipt.attach.
    let bytes2 = pdf_bytes(b"preexisting-txn-attachment");
    let direct_att = TestApp::ok(
        app.run(
            &alice,
            company,
            "attachment.create",
            json!({
                "record_type": "imported_transaction",
                "record_id": txn_id,
                "filename": "manual.pdf",
                "content_base64": BASE64_STANDARD.encode(&bytes2),
            }),
        )
        .await,
    );
    let direct_att_id = direct_att["attachment"]["id"].as_str().unwrap().to_owned();

    let receipt2 = TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.upload",
            json!({
                "filename": "email-copy.pdf",
                "content_base64": BASE64_STANDARD.encode(&bytes2),
            }),
        )
        .await,
    );
    let receipt2_id = receipt2["receipt_document"]["id"].as_str().unwrap().to_owned();

    let attached2 = TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.attach",
            json!({ "id": receipt2_id, "imported_transaction_id": txn_id }),
        )
        .await,
    );
    assert_eq!(attached2["reused_attachment"], true);
    assert_eq!(attached2["attachment_id"], direct_att_id);

    // Total attachments on txn is 2 (one for bytes, one for bytes2), never duplicated.
    let txn_atts_final = TestApp::ok(
        app.run(
            &alice,
            company,
            "attachment.list",
            json!({ "record_type": "imported_transaction", "record_id": txn_id }),
        )
        .await,
    );
    assert_eq!(txn_atts_final["attachments"].as_array().unwrap().len(), 2);

    // Updating an attached receipt keeps status == attached.
    let upd_attached = TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.update",
            json!({ "id": receipt_id, "document_type": "unknown" }),
        )
        .await,
    );
    assert_eq!(upd_attached["receipt_document"]["status"], "attached");
}

/// Ports `spec/requests/api/books/receipt_documents_spec.rb` (`POST /api/books/receipt_documents/:id/route_to_bill_review`)
/// plus the rebuild rule: never delete a receipt without recording a durable Payvy hand-off row.
#[tokio::test]
async fn route_to_bill_review_records_payvy_handoff_dedupes_and_enforces_guards() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let alice = app.person("Alice").await;
    let company = app.company(&alice).await;

    // 1. Rejects non-PDF (PNG) documents with Rails wording.
    let png_upload = TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.upload",
            json!({
                "filename": "unknown.png",
                "content_base64": BASE64_STANDARD.encode(png_bytes(b"not-a-pdf")),
            }),
        )
        .await,
    );
    let png_id = png_upload["receipt_document"]["id"].as_str().unwrap().to_owned();
    let err_png = app
        .run(&alice, company, "receipt.route_to_bill_review", json!({ "id": png_id }))
        .await
        .unwrap_err();
    assert_eq!(err_png.code(), "pdf_required");
    assert_eq!(
        err_png.to_string(),
        "Only PDF documents can be routed to bill review right now"
    );
    // Receipt remains untouched.
    TestApp::ok(app.run(&alice, company, "receipt.get", json!({ "id": png_id })).await);

    // 2. Rejects already-attached PDFs.
    let txn_id = setup_imported_transaction(
        &app,
        &alice,
        company,
        "ACME SUPPLIES",
        -9900,
        NaiveDate::from_ymd_opt(2026, 3, 14).unwrap(),
    )
    .await;
    let attached_pdf = TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.upload",
            json!({
                "filename": "attached.pdf",
                "content_base64": BASE64_STANDARD.encode(pdf_bytes(b"already-attached-pdf")),
            }),
        )
        .await,
    );
    let attached_pdf_id = attached_pdf["receipt_document"]["id"].as_str().unwrap().to_owned();
    TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.attach",
            json!({ "id": attached_pdf_id, "imported_transaction_id": txn_id }),
        )
        .await,
    );
    let err_attached = app
        .run(
            &alice,
            company,
            "receipt.route_to_bill_review",
            json!({ "id": attached_pdf_id }),
        )
        .await
        .unwrap_err();
    assert_eq!(err_attached.code(), "already_attached");
    assert_eq!(
        err_attached.to_string(),
        "Attached receipts cannot be moved into bill review"
    );

    // 3. Promotes an unattached PDF into a durable Payvy hand-off row and removes it from receipts.
    let bill_pdf_bytes = pdf_bytes(b"vendor-bill-sent-to-receipts");
    let bill_sha = hex::encode(Sha256::digest(&bill_pdf_bytes));
    let bill_upload = TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.upload",
            json!({
                "filename": "unknown-bill.pdf",
                "content_base64": BASE64_STANDARD.encode(&bill_pdf_bytes),
            }),
        )
        .await,
    );
    let bill_receipt_id = bill_upload["receipt_document"]["id"].as_str().unwrap().to_owned();
    TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.update",
            json!({ "id": bill_receipt_id, "document_type": "unknown" }),
        )
        .await,
    );

    let routed = TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.route_to_bill_review",
            json!({ "id": bill_receipt_id }),
        )
        .await,
    );
    assert_eq!(routed["existing"], false);
    assert_eq!(routed["destination"], "payvy");
    assert_eq!(routed["receipt_document_id"], bill_receipt_id);
    assert_eq!(routed["handoff"]["destination"], "payvy");
    assert_eq!(routed["handoff"]["status"], "pending");
    assert_eq!(routed["handoff"]["sha256"], bill_sha);
    assert_eq!(routed["handoff"]["document_type"], "unknown");
    let handoff_id = routed["handoff_id"].as_str().unwrap().to_owned();

    // Receipt is removed from receipt_documents, hand-off record persists, and blob stays in storage.
    assert_eq!(
        code(
            app.run(&alice, company, "receipt.get", json!({ "id": bill_receipt_id }))
                .await
        ),
        "not_found"
    );
    let handoffs = TestApp::ok(app.run(&alice, company, "receipt.list_handoffs", empty()).await);
    assert_eq!(handoffs["handoffs"].as_array().unwrap().len(), 1);
    assert_eq!(handoffs["handoffs"][0]["id"], handoff_id);

    let blob_key = format!("companies/{company}/receipts/{bill_sha}.pdf");
    assert_eq!(
        app.state.blobs.get(&blob_key).await.unwrap(),
        Some(bill_pdf_bytes.clone())
    );

    // 4. Re-uploading the same PDF and routing again reuses the existing hand-off row (existing: true).
    let reupload = TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.upload",
            json!({
                "filename": "unknown-bill-again.pdf",
                "content_base64": BASE64_STANDARD.encode(&bill_pdf_bytes),
            }),
        )
        .await,
    );
    assert_eq!(reupload["existing"], false);
    let second_receipt_id = reupload["receipt_document"]["id"].as_str().unwrap().to_owned();
    let routed_again = TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.route_to_bill_review",
            json!({ "id": second_receipt_id }),
        )
        .await,
    );
    assert_eq!(routed_again["existing"], true);
    assert_eq!(routed_again["handoff_id"], handoff_id);

    let handoffs_after = TestApp::ok(app.run(&alice, company, "receipt.list_handoffs", empty()).await);
    assert_eq!(handoffs_after["handoffs"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn delete_requires_confirmation_cleans_blob_and_preserves_handoff_and_txn_attachment_blobs() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let alice = app.person("Alice").await;
    let company = app.company(&alice).await;

    let bytes = pdf_bytes(b"deletable-receipt");
    let sha = hex::encode(Sha256::digest(&bytes));
    let uploaded = TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.upload",
            json!({
                "filename": "temp.pdf",
                "content_base64": BASE64_STANDARD.encode(&bytes),
            }),
        )
        .await,
    );
    let id = uploaded["receipt_document"]["id"].as_str().unwrap().to_owned();
    let receipt_blob_key = format!("companies/{company}/receipts/{sha}.pdf");
    assert!(app.state.blobs.get(&receipt_blob_key).await.unwrap().is_some());

    // Direct commit without confirmation is refused.
    assert_eq!(
        code(app.run(&alice, company, "receipt.delete", json!({ "id": id })).await),
        "needs_confirmation"
    );

    // Preview does not delete row or blob.
    let preview = TestApp::ok(
        app.preview(&alice, company, "receipt.delete", json!({ "id": id }))
            .await,
    );
    assert!(preview["confirm_token"].is_string());
    assert!(app.state.blobs.get(&receipt_blob_key).await.unwrap().is_some());

    // Confirm deletes row AND removes blob.
    let deleted = TestApp::ok(
        app.confirm(&alice, company, "receipt.delete", json!({ "id": id }))
            .await,
    );
    assert_eq!(deleted["deleted"], true);
    assert_eq!(
        code(app.run(&alice, company, "receipt.get", json!({ "id": id })).await),
        "not_found"
    );
    assert_eq!(app.state.blobs.get(&receipt_blob_key).await.unwrap(), None);

    // Deleting an attached receipt leaves the transaction's attachment and its blob intact.
    let txn_id = setup_imported_transaction(
        &app,
        &alice,
        company,
        "OFFICE DEPOT",
        -3200,
        NaiveDate::from_ymd_opt(2026, 3, 20).unwrap(),
    )
    .await;
    let bytes2 = png_bytes(b"attached-then-deleted");
    let up2 = TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.upload",
            json!({
                "filename": "office.png",
                "content_base64": BASE64_STANDARD.encode(&bytes2),
            }),
        )
        .await,
    );
    let id2 = up2["receipt_document"]["id"].as_str().unwrap().to_owned();
    let att_res = TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.attach",
            json!({ "id": id2, "imported_transaction_id": txn_id }),
        )
        .await,
    );
    let att_id = att_res["attachment_id"].as_str().unwrap().to_owned();

    TestApp::ok(
        app.confirm(&alice, company, "receipt.delete", json!({ "id": id2 }))
            .await,
    );

    // Transaction attachment still downloads cleanly!
    let att_get = TestApp::ok(
        app.run(&alice, company, "attachment.get", json!({ "id": att_id }))
            .await,
    );
    let (st, _, body) = get_http(&app, att_get["download_url"].as_str().unwrap()).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body, bytes2);
}

#[tokio::test]
async fn permissions_and_cross_company_rls_isolation() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let alice = app.person("Alice").await;
    let viewer = app.person("Viewer").await;
    let bob = app.person("Bob").await;
    let company_a = app.company(&alice).await;
    let company_b = app.company(&bob).await;
    app.grant(company_a, &viewer, Role::Viewer).await;
    let (agent, _) = app
        .agent(company_a, &alice, &[Permission::Read, Permission::Prepare])
        .await;

    let uploaded = TestApp::ok(
        app.run(
            &alice,
            company_a,
            "receipt.upload",
            json!({
                "filename": "secret.pdf",
                "content_base64": BASE64_STANDARD.encode(pdf_bytes(b"company-a-only")),
            }),
        )
        .await,
    );
    let id = uploaded["receipt_document"]["id"].as_str().unwrap().to_owned();

    // Viewer can read but cannot write.
    TestApp::ok(app.run(&viewer, company_a, "receipt.list", empty()).await);
    TestApp::ok(app.run(&viewer, company_a, "receipt.get", json!({ "id": id })).await);
    TestApp::ok(app.run(&viewer, company_a, "receipt.list_handoffs", empty()).await);
    assert_eq!(
        code(
            app.run(
                &viewer,
                company_a,
                "receipt.upload",
                json!({
                    "filename": "denied.pdf",
                    "content_base64": BASE64_STANDARD.encode(pdf_bytes(b"denied")),
                }),
            )
            .await
        ),
        "forbidden"
    );
    assert_eq!(
        code(
            app.run(
                &viewer,
                company_a,
                "receipt.update",
                json!({ "id": id, "extracted_total_cents": 100 }),
            )
            .await
        ),
        "forbidden"
    );
    assert_eq!(
        code(
            app.run(&viewer, company_a, "receipt.route_to_bill_review", json!({ "id": id }))
                .await
        ),
        "forbidden"
    );

    // Agent with prepare scope can upload and update, but cannot delete (person_only).
    TestApp::ok(
        app.run(
            &agent,
            company_a,
            "receipt.update",
            json!({ "id": id, "extracted_merchant_name": "Prepared By Agent", "extracted_total_cents": 2500 }),
        )
        .await,
    );
    assert_eq!(
        code(
            app.preview(&agent, company_a, "receipt.delete", json!({ "id": id }))
                .await
        ),
        "person_only"
    );

    // Company B cannot see or mutate Company A's receipt.
    let list_b = TestApp::ok(app.run(&bob, company_b, "receipt.list", empty()).await);
    assert!(list_b["receipt_documents"].as_array().unwrap().is_empty());
    assert_eq!(
        code(app.run(&bob, company_b, "receipt.get", json!({ "id": id })).await),
        "not_found"
    );
    assert_eq!(
        code(
            app.run(
                &bob,
                company_b,
                "receipt.update",
                json!({ "id": id, "extracted_total_cents": 1 }),
            )
            .await
        ),
        "not_found"
    );
    assert_eq!(
        code(
            app.run(&bob, company_b, "receipt.route_to_bill_review", json!({ "id": id }))
                .await
        ),
        "not_found"
    );
}

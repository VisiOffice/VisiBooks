mod common;

use std::sync::Arc;

use axum::Json;
use axum::routing::post;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use chrono::{Duration, NaiveDate, TimeZone, Utc};
use common::{TestApp, code, empty};
use serde_json::json;
use sha2::{Digest, Sha256};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::attachment::AllowedContentType;
use visibooks_domain::permissions::{Permission, Role};
use visibooks_domain::receipt::{ReceiptDocumentType, ReceiptSource, ReceiptStatus};
use visibooks_domain::receipt_extract::{EXTRACTION_PROCESSING_LEASE_SECS, EXTRACTION_VERSION, ExtractionJobStatus};
use visibooks_server::receipt_extraction_worker::process_extraction_job;
use visibooks_server::receipt_extractor::{
    DocumentAiConfig, DocumentAiOcr, FakeImagePreprocessor, FakeOcr, FakePdfText, NoopImagePreprocessor, Ocr,
    OcrOutput, OcrRequest, PdfTextOutput, UnconfiguredOcr,
};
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

/// Generates a minimal multi-page PDF with real text streams readable by `lopdf`.
fn build_real_pdf(pages: &[&[&str]]) -> Vec<u8> {
    use pdf_writer::{Content, Finish, Name, Pdf, Rect, Ref, Str};

    let mut pdf = Pdf::new();
    let catalog_id = Ref::new(1);
    let pages_id = Ref::new(2);
    let font_id = Ref::new(3);

    pdf.catalog(catalog_id).pages(pages_id);
    pdf.type1_font(font_id).base_font(Name(b"Helvetica"));

    let mut next_id = 4;
    let mut page_refs = Vec::with_capacity(pages.len());
    let mut content_refs = Vec::with_capacity(pages.len());
    for _ in pages {
        page_refs.push(Ref::new(next_id));
        next_id += 1;
        content_refs.push(Ref::new(next_id));
        next_id += 1;
    }

    pdf.pages(pages_id)
        .kids(page_refs.iter().copied())
        .count(pages.len() as i32);

    for (idx, lines) in pages.iter().enumerate() {
        let mut page = pdf.page(page_refs[idx]);
        page.parent(pages_id);
        page.media_box(Rect::new(0.0, 0.0, 612.0, 792.0));
        page.contents(content_refs[idx]);
        page.resources().fonts().pair(Name(b"F1"), font_id);
        page.finish();

        let mut content = Content::new();
        content.begin_text();
        content.set_font(Name(b"F1"), 12.0);
        for (line_idx, line) in lines.iter().enumerate() {
            if line_idx == 0 {
                content.next_line(48.0, 740.0);
            } else {
                content.next_line(0.0, -18.0);
            }
            content.show(Str(line.as_bytes()));
        }
        content.end_text();
        pdf.stream(content_refs[idx], &content.finish());
    }

    pdf.finish()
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
                "name": "Operating Checking",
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
    let now = app.now();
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

#[tokio::test]
async fn upload_enqueues_job_and_pure_rust_lopdf_extracts_text_pdf_without_ocr() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let ocr = Arc::new(FakeOcr::new());
    app.state.receipt_ocr = ocr.clone();

    let alice = app.person("Alice").await;
    let company = app.company(&alice).await;

    let pdf = build_real_pdf(&[&[
        "NORTHWIND HARDWARE SUPPLY",
        "06/28/2026",
        "SUBTOTAL $69.40",
        "SALES TAX $7.00",
        "TOTAL $76.40",
        "CARD ENDING 4821",
    ]]);

    let uploaded = TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.upload",
            json!({
                "filename": "hardware.pdf",
                "content_base64": BASE64_STANDARD.encode(&pdf),
            }),
        )
        .await,
    );
    let receipt_id = Uuid::parse_str(uploaded["receipt_document"]["id"].as_str().unwrap()).unwrap();
    assert_eq!(uploaded["receipt_document"]["status"], "received");

    // Preview does not run extraction or mutate the document.
    let preview = TestApp::ok(
        app.preview(&alice, company, "receipt.process_extractions", empty())
            .await,
    );
    assert_eq!(preview["preview"], true);
    assert_eq!(preview["examined"], 1);
    assert_eq!(preview["completed"], 0);

    // Commit runs extraction for this company.
    let processed = TestApp::ok(app.run(&alice, company, "receipt.process_extractions", empty()).await);
    assert_eq!(processed["examined"], 1);
    assert_eq!(processed["completed"], 1);
    assert_eq!(processed["failed"], 0);
    assert_eq!(ocr.call_count(), 0, "strong text PDF must not call OCR");

    let detail = TestApp::ok(
        app.run(&alice, company, "receipt.get", json!({ "id": receipt_id }))
            .await,
    );
    let doc = &detail["receipt_document"];
    assert_eq!(doc["status"], "ready");
    assert_eq!(doc["extraction_version"], EXTRACTION_VERSION);
    assert_eq!(doc["extraction_method"], "lopdf");
    assert_eq!(doc["extraction_success"], true);
    assert_eq!(doc["page_count"], 1);
    assert_eq!(doc["missing_required_fields"], json!([]));
    assert_eq!(doc["extracted_merchant_name"], "NORTHWIND HARDWARE SUPPLY");
    assert_eq!(doc["extracted_transaction_date"], "2026-06-28");
    assert_eq!(doc["extracted_total_cents"], 7_640);
    assert_eq!(doc["extracted_tax_cents"], 700);
    assert_eq!(doc["extracted_card_last4"], "4821");
    assert_eq!(doc["extraction_result"]["_meta"]["confidence_level"], "high");
    assert_eq!(doc["extraction_result"]["_meta"]["confidence_score"], 11);
}

#[tokio::test]
async fn image_ocr_preprocessed_fallback_and_weak_pdf_ocr_with_3_page_cap() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let alice = app.person("Alice").await;
    let company = app.company(&alice).await;

    // 1. Weak original image OCR -> preprocessed OCR wins.
    let ocr = Arc::new(FakeOcr::new());
    ocr.push_output(OcrOutput::ok("TOTAL $364.18\n", Some(1), "document_ai_ocr"));
    ocr.push_output(OcrOutput::ok(
        "CASCADE TOOLS\n06/26/2026\nTOTAL $364.18\nCARD ENDING 1234\n",
        Some(1),
        "document_ai_ocr",
    ));
    app.state.receipt_ocr = ocr.clone();
    app.state.receipt_image_preprocessor = Arc::new(FakeImagePreprocessor::applied_png(b"preprocessed-png".to_vec()));

    let uploaded = TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.upload",
            json!({
                "filename": "receipt.png",
                "content_base64": BASE64_STANDARD.encode(png_bytes(b"weak-img")),
            }),
        )
        .await,
    );
    let img_id = Uuid::parse_str(uploaded["receipt_document"]["id"].as_str().unwrap()).unwrap();

    TestApp::ok(app.run(&alice, company, "receipt.process_extractions", empty()).await);

    let img_doc = TestApp::ok(app.run(&alice, company, "receipt.get", json!({ "id": img_id })).await);
    assert_eq!(img_doc["receipt_document"]["status"], "ready");
    assert_eq!(
        img_doc["receipt_document"]["extraction_method"],
        "document_ai_ocr_preprocessed"
    );
    assert_eq!(img_doc["receipt_document"]["extracted_merchant_name"], "CASCADE TOOLS");
    assert_eq!(img_doc["receipt_document"]["extracted_total_cents"], 36_418);
    assert_eq!(img_doc["receipt_document"]["extracted_card_last4"], "1234");
    assert_eq!(
        img_doc["receipt_document"]["extraction_result"]["_meta"]["attempts"]
            .as_array()
            .unwrap()
            .len(),
        3
    );

    // 2. Weak-text 5-page PDF falls back to OCR, and PDF bytes sent to OCR are capped to 3 pages.
    let five_page_pdf = build_real_pdf(&[&[""], &[""], &[""], &[""], &[""]]);
    let ocr_pdf = Arc::new(FakeOcr::with_default(OcrOutput::ok(
        "PINE RIDGE LUMBER\n06/27/2026\nTOTAL $123.45\n",
        Some(3),
        "document_ai_ocr",
    )));
    app.state.receipt_ocr = ocr_pdf.clone();
    app.state.receipt_pdf_text = Arc::new(FakePdfText::with_output(PdfTextOutput {
        text: String::new(),
        page_count: Some(5),
        method: "pdftotext".into(),
    }));
    app.state.receipt_image_preprocessor = Arc::new(NoopImagePreprocessor);

    let uploaded_pdf = TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.upload",
            json!({
                "filename": "scan.pdf",
                "content_base64": BASE64_STANDARD.encode(&five_page_pdf),
            }),
        )
        .await,
    );
    let pdf_id = Uuid::parse_str(uploaded_pdf["receipt_document"]["id"].as_str().unwrap()).unwrap();

    TestApp::ok(app.run(&alice, company, "receipt.process_extractions", empty()).await);

    let pdf_doc = TestApp::ok(app.run(&alice, company, "receipt.get", json!({ "id": pdf_id })).await);
    assert_eq!(pdf_doc["receipt_document"]["status"], "ready");
    assert_eq!(pdf_doc["receipt_document"]["extraction_method"], "document_ai_ocr_pdf");
    assert_eq!(pdf_doc["receipt_document"]["page_count"], 5);
    assert_eq!(
        pdf_doc["receipt_document"]["extracted_merchant_name"],
        "PINE RIDGE LUMBER"
    );
    assert_eq!(pdf_doc["receipt_document"]["extracted_total_cents"], 12_345);

    assert_eq!(ocr_pdf.call_count(), 1);
    let sent_req = &ocr_pdf.calls()[0];
    assert_eq!(sent_req.content_type, "application/pdf");
    let trimmed_doc = lopdf::Document::load_mem(&sent_req.bytes).expect("trimmed PDF must be valid");
    assert_eq!(
        trimmed_doc.get_pages().len(),
        3,
        "PDF sent to OCR must be capped at 3 pages"
    );
}

#[tokio::test]
async fn unconfigured_ocr_falls_back_to_metadata_or_forces_error_when_nothing_found() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    app.state.receipt_ocr = Arc::new(UnconfiguredOcr);
    app.state.receipt_image_preprocessor = Arc::new(NoopImagePreprocessor);

    let alice = app.person("Alice").await;
    let company = app.company(&alice).await;

    // 1. Metadata fallback extracts merchant from filename + email_subject -> needs_review (missing total).
    let email_receipt_id = visibooks_store::new_id();
    let img_bytes = png_bytes(b"meta-fallback");
    let sha1 = hex::encode(Sha256::digest(&img_bytes));
    let key1 = format!("companies/{company}/receipts/{sha1}.png");
    app.state.blobs.put(&key1, &img_bytes, "image/png").await.unwrap();
    {
        let mut tx = app.store.begin(company).await.unwrap();
        receipts::create(
            &mut tx,
            company,
            NewReceiptDocument {
                id: email_receipt_id,
                source_type: ReceiptSource::Email,
                status: ReceiptStatus::Received,
                document_type: ReceiptDocumentType::Receipt,
                blob_key: &key1,
                sha256: &sha1,
                filename: "northwind-receipt.png",
                content_type: AllowedContentType::Png,
                file_size_bytes: img_bytes.len() as i64,
                email_from: Some("billing@northwind.test"),
                email_subject: Some("Receipt from Northwind"),
                email_received_at: Some(app.now()),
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
            app.now(),
        )
        .await
        .unwrap();
        receipts::enqueue_extraction_job(&mut tx, company, email_receipt_id, None, app.now())
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }

    // 2. Unknown document with label-only filename ("receipt.png") and no OCR -> extraction_success=false
    //    and neither total nor merchant -> status forced to `error`.
    let blank_unknown_id = visibooks_store::new_id();
    let img_bytes2 = png_bytes(b"blank-unknown");
    let sha2 = hex::encode(Sha256::digest(&img_bytes2));
    let key2 = format!("companies/{company}/receipts/{sha2}.png");
    app.state.blobs.put(&key2, &img_bytes2, "image/png").await.unwrap();
    {
        let mut tx = app.store.begin(company).await.unwrap();
        receipts::create(
            &mut tx,
            company,
            NewReceiptDocument {
                id: blank_unknown_id,
                source_type: ReceiptSource::Email,
                status: ReceiptStatus::Received,
                document_type: ReceiptDocumentType::Unknown,
                blob_key: &key2,
                sha256: &sha2,
                filename: "receipt.png",
                content_type: AllowedContentType::Png,
                file_size_bytes: img_bytes2.len() as i64,
                email_from: Some("billing@unknown.test"),
                email_subject: None,
                email_received_at: Some(app.now()),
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
            app.now(),
        )
        .await
        .unwrap();
        receipts::enqueue_extraction_job(&mut tx, company, blank_unknown_id, None, app.now())
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }

    TestApp::ok(app.run(&alice, company, "receipt.process_extractions", empty()).await);

    let d1 = TestApp::ok(
        app.run(&alice, company, "receipt.get", json!({ "id": email_receipt_id }))
            .await,
    );
    assert_eq!(d1["receipt_document"]["extraction_method"], "metadata");
    assert_eq!(d1["receipt_document"]["extraction_success"], true);
    assert_eq!(d1["receipt_document"]["status"], "needs_review");
    assert_eq!(d1["receipt_document"]["missing_required_fields"], json!(["total"]));
    assert_eq!(
        d1["receipt_document"]["extraction_result"]["merchant_name"]["source"],
        "metadata"
    );

    let d2 = TestApp::ok(
        app.run(&alice, company, "receipt.get", json!({ "id": blank_unknown_id }))
            .await,
    );
    assert_eq!(d2["receipt_document"]["extraction_success"], false);
    assert_eq!(d2["receipt_document"]["status"], "error");
    assert_eq!(
        d2["receipt_document"]["missing_required_fields"],
        json!(["total", "merchant"])
    );
}

#[tokio::test]
async fn retries_with_exponential_backoff_marks_error_on_final_failure_and_recovers_stale_leases() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let alice = app.person("Alice").await;
    let company = app.company(&alice).await;
    let t0 = Utc.with_ymd_and_hms(2026, 7, 1, 10, 0, 0).unwrap();
    app.set_now(t0);

    let bytes = pdf_bytes(b"missing-blob-retry-test");
    let uploaded = TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.upload",
            json!({
                "filename": "flaky.pdf",
                "content_base64": BASE64_STANDARD.encode(&bytes),
            }),
        )
        .await,
    );
    let receipt_id = Uuid::parse_str(uploaded["receipt_document"]["id"].as_str().unwrap()).unwrap();

    // Remove the blob to force download failures across 3 attempts.
    let blob_key = {
        let mut tx = app.store.begin(company).await.unwrap();
        receipts::get(&mut tx, receipt_id).await.unwrap().unwrap().blob_key
    };
    app.state.blobs.delete(&blob_key).await.unwrap();

    // Attempt 1 fails -> queued retry at t0 + 30s, receipt stays `extracting`.
    let r1 = TestApp::ok(app.run(&alice, company, "receipt.process_extractions", empty()).await);
    assert_eq!(r1["retried"], 1);
    assert_eq!(r1["failed"], 0);
    let doc1 = TestApp::ok(
        app.run(&alice, company, "receipt.get", json!({ "id": receipt_id }))
            .await,
    );
    assert_eq!(doc1["receipt_document"]["status"], "extracting");

    // Before backoff elapses, nothing is due.
    app.set_now(t0 + Duration::seconds(29));
    let too_early = TestApp::ok(app.run(&alice, company, "receipt.process_extractions", empty()).await);
    assert_eq!(too_early["examined"], 0);

    // Attempt 2 at t0 + 30s -> fails -> queued retry at +120s.
    let t1 = t0 + Duration::seconds(30);
    app.set_now(t1);
    let r2 = TestApp::ok(app.run(&alice, company, "receipt.process_extractions", empty()).await);
    assert_eq!(r2["retried"], 1);
    let doc2 = TestApp::ok(
        app.run(&alice, company, "receipt.get", json!({ "id": receipt_id }))
            .await,
    );
    assert_eq!(doc2["receipt_document"]["status"], "extracting");

    // Attempt 3 at t1 + 120s -> final failure -> job failed, receipt marked `error`.
    let t2 = t1 + Duration::seconds(120);
    app.set_now(t2);
    let r3 = TestApp::ok(app.run(&alice, company, "receipt.process_extractions", empty()).await);
    assert_eq!(r3["failed"], 1);
    let doc3 = TestApp::ok(
        app.run(&alice, company, "receipt.get", json!({ "id": receipt_id }))
            .await,
    );
    assert_eq!(doc3["receipt_document"]["status"], "error");
    assert_eq!(doc3["receipt_document"]["extraction_success"], false);
    assert!(
        doc3["receipt_document"]["extraction_error"]
            .as_str()
            .unwrap()
            .contains("blob missing")
    );

    // Restore the blob and call `receipt.reextract` -> simulate crash mid-run (claimed lease), then reclaim!
    let good_pdf = build_real_pdf(&[&[
        "HARBOR CAFE ROASTERS",
        "07/01/2026",
        "SUBTOTAL $15.00",
        "TAX $1.25",
        "TOTAL $16.25",
    ]]);
    app.state
        .blobs
        .put(&blob_key, &good_pdf, "application/pdf")
        .await
        .unwrap();

    let t3 = t2 + Duration::seconds(10);
    app.set_now(t3);
    let re = TestApp::ok(
        app.run(&alice, company, "receipt.reextract", json!({ "id": receipt_id }))
            .await,
    );
    assert_eq!(re["ok"], true);
    let job_id = Uuid::parse_str(re["job_id"].as_str().unwrap()).unwrap();

    // Simulate a worker crashing right after claiming the job (`status = processing`).
    {
        let mut tx = app.store.begin(company).await.unwrap();
        let claimed = receipts::claim_extraction_job(&mut tx, job_id, t3)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(claimed.status, ExtractionJobStatus::Processing);
        assert_eq!(claimed.attempts, 1);
        tx.commit().await.unwrap();
    }

    // Before lease expiry, worker does NOT reclaim it.
    app.set_now(t3 + Duration::seconds(60));
    let before_lease = TestApp::ok(app.run(&alice, company, "receipt.process_extractions", empty()).await);
    assert_eq!(before_lease["examined"], 0);

    // After lease expires, worker reclaims and finishes extraction cleanly.
    app.set_now(t3 + Duration::seconds(EXTRACTION_PROCESSING_LEASE_SECS + 1));
    let after_lease = TestApp::ok(app.run(&alice, company, "receipt.process_extractions", empty()).await);
    assert_eq!(after_lease["examined"], 1);
    assert_eq!(after_lease["completed"], 1);

    let final_doc = TestApp::ok(
        app.run(&alice, company, "receipt.get", json!({ "id": receipt_id }))
            .await,
    );
    assert_eq!(final_doc["receipt_document"]["status"], "ready");
    assert_eq!(
        final_doc["receipt_document"]["extracted_merchant_name"],
        "HARBOR CAFE ROASTERS"
    );
    assert_eq!(final_doc["receipt_document"]["extracted_total_cents"], 1_625);
    assert!(final_doc["receipt_document"]["extraction_error"].is_null());
}

#[tokio::test]
async fn skips_attached_receipts_and_never_marks_attached_receipt_error() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let alice = app.person("Alice").await;
    let company = app.company(&alice).await;

    let txn_id = setup_imported_transaction(
        &app,
        &alice,
        company,
        "METRO OFFICE SUPPLY",
        -3200,
        NaiveDate::from_ymd_opt(2026, 3, 20).unwrap(),
    )
    .await;

    let uploaded = TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.upload",
            json!({
                "filename": "office.png",
                "content_base64": BASE64_STANDARD.encode(png_bytes(b"already-attached")),
            }),
        )
        .await,
    );
    let receipt_id = Uuid::parse_str(uploaded["receipt_document"]["id"].as_str().unwrap()).unwrap();

    // Attach BEFORE extraction runs.
    TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.attach",
            json!({ "id": receipt_id, "imported_transaction_id": txn_id }),
        )
        .await,
    );

    let report = TestApp::ok(app.run(&alice, company, "receipt.process_extractions", empty()).await);
    assert_eq!(report["examined"], 1);
    assert_eq!(report["skipped"], 1);
    assert_eq!(report["completed"], 0);

    let doc = TestApp::ok(
        app.run(&alice, company, "receipt.get", json!({ "id": receipt_id }))
            .await,
    );
    assert_eq!(doc["receipt_document"]["status"], "attached");

    // Reclaim past max_attempts on an attached receipt also never marks it error.
    let re = TestApp::ok(
        app.run(&alice, company, "receipt.reextract", json!({ "id": receipt_id }))
            .await,
    );
    let job_id = Uuid::parse_str(re["job_id"].as_str().unwrap()).unwrap();
    {
        let mut tx = app.store.begin(company).await.unwrap();
        sqlx::query(
            "UPDATE receipt_extraction_jobs
             SET status = 'processing', attempts = 3, last_attempt_at = $2
             WHERE id = $1",
        )
        .bind(job_id)
        .bind(app.now() - Duration::seconds(EXTRACTION_PROCESSING_LEASE_SECS + 10))
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }
    let _ = process_extraction_job(
        &app.store,
        &app.state.blobs,
        &app.state.receipt_pdf_text,
        &app.state.receipt_ocr,
        &app.state.receipt_image_preprocessor,
        company,
        job_id,
        app.now(),
    )
    .await
    .unwrap();

    let doc_after = TestApp::ok(
        app.run(&alice, company, "receipt.get", json!({ "id": receipt_id }))
            .await,
    );
    assert_eq!(doc_after["receipt_document"]["status"], "attached");
}

#[tokio::test]
async fn permissions_and_cross_company_rls_for_reextract_and_process_extractions() {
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

    let pdf_a = build_real_pdf(&[&[
        "SUMMIT BAKERY LLC",
        "07/02/2026",
        "SUBTOTAL $19.00",
        "TAX $1.00",
        "TOTAL $20.00",
    ]]);

    let up_a = TestApp::ok(
        app.run(
            &alice,
            company_a,
            "receipt.upload",
            json!({ "filename": "a.pdf", "content_base64": BASE64_STANDARD.encode(&pdf_a) }),
        )
        .await,
    );
    let id_a = Uuid::parse_str(up_a["receipt_document"]["id"].as_str().unwrap()).unwrap();

    // Viewer is forbidden from reextract and process_extractions.
    assert_eq!(
        code(
            app.run(&viewer, company_a, "receipt.reextract", json!({ "id": id_a }))
                .await
        ),
        "forbidden"
    );
    assert_eq!(
        code(
            app.run(&viewer, company_a, "receipt.process_extractions", empty())
                .await
        ),
        "forbidden"
    );

    // Company B cannot reextract Company A's receipt, and processing Company B does not touch Company A.
    assert_eq!(
        code(
            app.run(&bob, company_b, "receipt.reextract", json!({ "id": id_a }))
                .await
        ),
        "not_found"
    );
    let bob_run = TestApp::ok(app.run(&bob, company_b, "receipt.process_extractions", empty()).await);
    assert_eq!(bob_run["examined"], 0);

    // Prepare-scoped agent can process extractions and reextract for its own company.
    let agent_first = TestApp::ok(app.run(&agent, company_a, "receipt.process_extractions", empty()).await);
    assert_eq!(agent_first["completed"], 1);

    let da = TestApp::ok(app.run(&alice, company_a, "receipt.get", json!({ "id": id_a })).await);
    assert_eq!(da["receipt_document"]["extracted_merchant_name"], "SUMMIT BAKERY LLC");
    assert_eq!(da["receipt_document"]["extracted_total_cents"], 2_000);

    TestApp::ok(
        app.run(&agent, company_a, "receipt.reextract", json!({ "id": id_a }))
            .await,
    );
    let agent_second = TestApp::ok(app.run(&agent, company_a, "receipt.process_extractions", empty()).await);
    assert_eq!(agent_second["completed"], 1);
}

#[tokio::test]
async fn document_ai_ocr_adapter_parses_success_and_never_errors_on_failure() {
    // Spin up a local mock Document AI endpoint (no external network).
    let ok_router = axum::Router::new().route(
        "/process",
        post(|| async {
            Json(json!({
                "document": {
                    "text": "NORTHWIND SUPPLY\n06/26/2026\nTOTAL $364.18\n",
                    "pages": [{ "pageNumber": 1 }]
                }
            }))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, ok_router).await.ok();
    });

    let ok_ocr = DocumentAiOcr::new(DocumentAiConfig {
        project_id: "proj".into(),
        processor_id: "proc".into(),
        location: "us".into(),
        credentials_json: None,
        endpoint_override: Some(format!("http://{addr}/process")),
        bearer_token_override: Some("test-token".into()),
    })
    .unwrap();

    let out = ok_ocr
        .recognize(&OcrRequest {
            bytes: b"png-bytes".to_vec(),
            content_type: "image/png".into(),
        })
        .await;
    assert!(out.success);
    assert_eq!(out.page_count, Some(1));
    assert_eq!(out.method.as_deref(), Some("document_ai_ocr"));
    assert!(out.text.as_deref().unwrap().contains("NORTHWIND SUPPLY"));

    // Non-200 HTTP response returns OcrOutput::empty(), never an error.
    let err_ocr = DocumentAiOcr::new(DocumentAiConfig {
        project_id: "proj".into(),
        processor_id: "proc".into(),
        location: "us".into(),
        credentials_json: None,
        endpoint_override: Some(format!("http://{addr}/missing-route")),
        bearer_token_override: Some("test-token".into()),
    })
    .unwrap();
    let failed = err_ocr
        .recognize(&OcrRequest {
            bytes: b"png-bytes".to_vec(),
            content_type: "image/png".into(),
        })
        .await;
    assert_eq!(failed, OcrOutput::empty());

    server.abort();
}

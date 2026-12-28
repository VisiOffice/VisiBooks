mod common;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use chrono::{Duration, NaiveDate, TimeZone, Utc};
use common::{TestApp, code, empty};
use serde_json::json;
use sha2::{Digest, Sha256};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::attachment::{AllowedContentType, RecordType};
use visibooks_domain::permissions::{Permission, Role};
use visibooks_domain::receipt::{ReceiptDocumentType, ReceiptSource, ReceiptStatus};
use visibooks_store::attachments::{self as store_attachments, NewAttachment};
use visibooks_store::bank_transactions::{self, NewImportedTransaction};
use visibooks_store::receipts::{self, NewReceiptDocument};

fn build_real_pdf(lines: &[&str]) -> Vec<u8> {
    use pdf_writer::{Content, Finish, Name, Pdf, Rect, Ref, Str};

    let mut pdf = Pdf::new();
    let catalog_id = Ref::new(1);
    let pages_id = Ref::new(2);
    let font_id = Ref::new(3);
    let page_id = Ref::new(4);
    let content_id = Ref::new(5);

    pdf.catalog(catalog_id).pages(pages_id);
    pdf.type1_font(font_id).base_font(Name(b"Helvetica"));
    pdf.pages(pages_id).kids([page_id]).count(1);

    let mut page = pdf.page(page_id);
    page.parent(pages_id);
    page.media_box(Rect::new(0.0, 0.0, 612.0, 792.0));
    page.contents(content_id);
    page.resources().fonts().pair(Name(b"F1"), font_id);
    page.finish();

    let mut content = Content::new();
    content.begin_text();
    content.set_font(Name(b"F1"), 12.0);
    for (idx, line) in lines.iter().enumerate() {
        if idx == 0 {
            content.next_line(48.0, 740.0);
        } else {
            content.next_line(0.0, -18.0);
        }
        content.show(Str(line.as_bytes()));
    }
    content.end_text();
    pdf.stream(content_id, &content.finish());
    pdf.finish()
}

fn png_bytes(tag: &[u8]) -> Vec<u8> {
    let mut out = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D];
    out.extend_from_slice(tag);
    out
}

async fn setup_feed(app: &TestApp, actor: &visibooks_server::Actor, company: Uuid, feed_name: &str) -> (Uuid, Uuid) {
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
                "name": feed_name,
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
    (conn_id, feed_account_id)
}

#[allow(clippy::too_many_arguments)]
async fn insert_txn(
    app: &TestApp,
    company: Uuid,
    conn_id: Uuid,
    feed_account_id: Uuid,
    posted_on: NaiveDate,
    amount_cents: i64,
    description: Option<&str>,
    memo: Option<&str>,
    contact_id: Option<Uuid>,
) -> Uuid {
    let mut tx = app.store.begin(company).await.unwrap();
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
            description,
            amount: Cents(amount_cents),
            currency: "USD",
            raw_payload: &raw_payload,
            memo,
            contact_id,
            batch_ref: None,
        },
        app.now(),
    )
    .await
    .unwrap();
    let id = outcome.transaction().id;
    tx.commit().await.unwrap();
    id
}

#[allow(clippy::too_many_arguments)]
async fn insert_receipt_row(
    app: &TestApp,
    company: Uuid,
    tag: &str,
    document_type: ReceiptDocumentType,
    merchant: Option<&str>,
    date: Option<NaiveDate>,
    total_cents: Option<i64>,
    card_last4: Option<&str>,
    created_at: chrono::DateTime<Utc>,
) -> Uuid {
    let id = visibooks_store::new_id();
    let sha = hex::encode(Sha256::digest(tag.as_bytes()));
    let blob_key = format!("companies/{company}/receipts/{sha}.png");
    let mut tx = app.store.begin(company).await.unwrap();
    receipts::create(
        &mut tx,
        company,
        NewReceiptDocument {
            id,
            source_type: ReceiptSource::Upload,
            status: ReceiptStatus::Ready,
            document_type,
            blob_key: &blob_key,
            sha256: &sha,
            filename: &format!("{tag}.png"),
            content_type: AllowedContentType::Png,
            file_size_bytes: 128,
            email_from: None,
            email_subject: None,
            email_received_at: None,
            generated_from: None,
            classification_signals: json!({}),
            email_headers: json!({}),
            dropped_attachments: json!([]),
            extracted_merchant_name: merchant,
            extracted_transaction_date: date,
            extracted_total_cents: total_cents,
            extracted_tax_cents: None,
            extracted_currency: "USD",
            extracted_card_last4: card_last4,
            extraction_result: json!({}),
            extraction_method: Some("test"),
            extraction_version: 3,
            extraction_success: Some(true),
            extraction_error: None,
            extraction_duration_ms: Some(10),
            page_count: Some(1),
            missing_required_fields: json!([]),
            contact_id: None,
            imported_transaction_id: None,
            attached_at: None,
            uploaded_by: None,
            archived_at: None,
        },
        created_at,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    id
}

#[tokio::test]
async fn match_candidates_scores_orders_caps_at_top_5_and_isolates_by_company() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let alice = app.person("Alice").await;
    let company = app.company(&alice).await;
    let other_company = app.company(&alice).await;
    app.open_books(&alice, company, "2026-01-01").await;

    let (read_agent, _) = app.agent(company, &alice, &[Permission::Read]).await;
    let viewer = app.person("Viewer").await;
    app.grant(company, &viewer, Role::Viewer).await;

    let (conn_id, feed_account_id) = setup_feed(&app, &alice, company, "Corporate Card").await;
    let (other_conn_id, other_feed_account_id) = setup_feed(&app, &alice, other_company, "Other Card").await;

    // Expense account for categorizing one candidate so we verify `categorized` status is included.
    let exp = TestApp::ok(
        app.run(
            &alice,
            company,
            "account.create",
            json!({
                "name": "Hardware Supplies",
                "account_type": "expense",
            }),
        )
        .await,
    );
    let exp_id = Uuid::parse_str(exp["account"]["id"].as_str().unwrap()).unwrap();

    let contact = TestApp::ok(
        app.run(
            &alice,
            company,
            "contact.create",
            json!({
                "name": "Timberline Hardware",
                "contact_type": "vendor",
            }),
        )
        .await,
    );
    let contact_id = Uuid::parse_str(contact["contact"]["id"].as_str().unwrap()).unwrap();

    let receipt_date = NaiveDate::from_ymd_opt(2026, 4, 10).unwrap();

    // #1 (rank 1): categorized, exact amount (50) + near_date -1d (15) + merchant (25) + card (20) = 110 -> 0.99
    // Ties #2 at 0.99, wins on earlier posted_on (Apr 9 < Apr 10)!
    let txn_cat = insert_txn(
        &app,
        company,
        conn_id,
        feed_account_id,
        NaiveDate::from_ymd_opt(2026, 4, 9).unwrap(),
        -10_000,
        Some("TIMBERLINE HARDWARE CARD 4821"),
        None,
        None,
    )
    .await;
    TestApp::ok(
        app.run(
            &alice,
            company,
            "bank_transaction.categorize",
            json!({
                "id": txn_cat,
                "account_id": exp_id,
                "memo": "Lumber order",
            }),
        )
        .await,
    );

    // #2 (rank 2): pending, exact amount (50) + same_day (20) + merchant (25) + card (20) = 115 -> 0.99
    let txn_same_day_full = insert_txn(
        &app,
        company,
        conn_id,
        feed_account_id,
        receipt_date,
        -10_000,
        Some("TIMBERLINE HARDWARE *4821"),
        None,
        None,
    )
    .await;

    // #3 (rank 3): pending, exact amount (50) + same_day (20) + merchant via contact + memo (25) = 0.95
    // Also attach a file to verify `attachment_count == 1`.
    let txn_with_contact_and_att = insert_txn(
        &app,
        company,
        conn_id,
        feed_account_id,
        receipt_date,
        -10_000,
        Some("POS PURCHASE"),
        Some("Timberline memo"),
        Some(contact_id),
    )
    .await;
    {
        let mut tx = app.store.begin(company).await.unwrap();
        let sha = hex::encode(Sha256::digest(b"existing-att"));
        let att_id = visibooks_store::new_id();
        store_attachments::create(
            &mut tx,
            company,
            NewAttachment {
                id: att_id,
                record_type: RecordType::ImportedTransaction,
                record_id: txn_with_contact_and_att,
                filename: "slip.png",
                content_type: AllowedContentType::Png,
                file_size_bytes: 64,
                sha256: &sha,
                blob_key: &format!("companies/{company}/attachments/{att_id}.png"),
                uploaded_by: None,
            },
            app.now(),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    // #4 (rank 4): pending, exact amount (50) + date_window +7d (5) = 0.55
    let txn_window_7d = insert_txn(
        &app,
        company,
        conn_id,
        feed_account_id,
        NaiveDate::from_ymd_opt(2026, 4, 17).unwrap(),
        -10_000,
        Some("GENERIC DEBIT"),
        None,
        None,
    )
    .await;

    // #5 (rank 5): pending, tolerance 150c (25) + near_date +2d (15) = 0.40
    let txn_tol_near = insert_txn(
        &app,
        company,
        conn_id,
        feed_account_id,
        NaiveDate::from_ymd_opt(2026, 4, 12).unwrap(),
        -10_150,
        Some("GENERIC DEBIT"),
        None,
        None,
    )
    .await;

    // #6 (dropped by top-5 cap): pending, tolerance 150c (25) + date_window +5d (5) = 0.30
    let _txn_sixth = insert_txn(
        &app,
        company,
        conn_id,
        feed_account_id,
        NaiveDate::from_ymd_opt(2026, 4, 15).unwrap(),
        -9_900,
        Some("GENERIC DEBIT"),
        None,
        None,
    )
    .await;

    // Excluded: positive inflow, ignored status, out-of-window (+8d), amount gap > 2500, and other company.
    let _txn_inflow = insert_txn(
        &app,
        company,
        conn_id,
        feed_account_id,
        receipt_date,
        10_000,
        Some("TIMBERLINE HARDWARE 4821"),
        None,
        None,
    )
    .await;
    let txn_ignored = insert_txn(
        &app,
        company,
        conn_id,
        feed_account_id,
        receipt_date,
        -10_000,
        Some("TIMBERLINE HARDWARE 4821"),
        None,
        None,
    )
    .await;
    TestApp::ok(
        app.run(&alice, company, "bank_transaction.ignore", json!({ "id": txn_ignored }))
            .await,
    );
    let _txn_too_old = insert_txn(
        &app,
        company,
        conn_id,
        feed_account_id,
        NaiveDate::from_ymd_opt(2026, 4, 18).unwrap(),
        -10_000,
        Some("TIMBERLINE HARDWARE 4821"),
        None,
        None,
    )
    .await;
    let _txn_gap_exceeded = insert_txn(
        &app,
        company,
        conn_id,
        feed_account_id,
        receipt_date,
        -12_501,
        Some("TIMBERLINE HARDWARE 4821"),
        None,
        None,
    )
    .await;
    let _txn_other_company = insert_txn(
        &app,
        other_company,
        other_conn_id,
        other_feed_account_id,
        receipt_date,
        -10_000,
        Some("TIMBERLINE HARDWARE 4821"),
        None,
        None,
    )
    .await;

    // Upload a receipt and populate extracted fields.
    let uploaded = TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.upload",
            json!({
                "filename": "timberline.png",
                "content_base64": BASE64_STANDARD.encode(png_bytes(b"match-test")),
            }),
        )
        .await,
    );
    let receipt_id = Uuid::parse_str(uploaded["receipt_document"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.update",
            json!({
                "id": receipt_id,
                "extracted_merchant_name": "Timberline Hardware LLC",
                "extracted_transaction_date": "2026-04-10",
                "extracted_total_cents": 10_000,
                "extracted_card_last4": "4821",
            }),
        )
        .await,
    );

    // Both read-only agent and viewer can query `receipt.match_candidates`.
    let res = TestApp::ok(
        app.run(
            &read_agent,
            company,
            "receipt.match_candidates",
            json!({ "id": receipt_id }),
        )
        .await,
    );
    assert_eq!(res["receipt_document_id"], receipt_id.to_string());
    let cands = res["candidates"].as_array().unwrap();
    assert_eq!(cands.len(), 5, "must cap at top 5 candidates");

    let ids: Vec<&str> = cands.iter().map(|c| c["transaction_id"].as_str().unwrap()).collect();
    assert_eq!(
        ids,
        vec![
            txn_cat.to_string(),
            txn_same_day_full.to_string(),
            txn_with_contact_and_att.to_string(),
            txn_window_7d.to_string(),
            txn_tol_near.to_string(),
        ]
    );

    // Check candidate 0 (categorized, capped at 0.99).
    assert_eq!(cands[0]["status"], "categorized");
    assert_eq!(cands[0]["amount_minor"], -10_000);
    assert_eq!(cands[0]["currency"], "USD");
    assert_eq!(cands[0]["posted_on"], "2026-04-09");
    assert_eq!(cands[0]["confidence"], 0.99);
    assert_eq!(cands[0]["attachment_count"], 0);
    assert!(cands[0]["feed_account_name"].as_str().is_some());
    assert_eq!(
        cands[0]["reasons"],
        json!(["exact_amount", "near_date", "merchant_overlap", "card_last4_match"])
    );

    // Check candidate 2 (contact_name, memo, attachment_count == 1).
    assert_eq!(cands[2]["contact_name"], "Timberline Hardware");
    assert_eq!(cands[2]["memo"], "Timberline memo");
    assert_eq!(cands[2]["attachment_count"], 1);
    assert_eq!(cands[2]["confidence"], 0.95);
    assert_eq!(
        cands[2]["reasons"],
        json!(["exact_amount", "same_day", "merchant_overlap"])
    );

    // Check candidate 4 (tolerance + near_date).
    assert_eq!(cands[4]["amount_minor"], -10_150);
    assert_eq!(cands[4]["confidence"], 0.4);
    assert_eq!(cands[4]["reasons"], json!(["amount_within_tolerance", "near_date"]));

    // Viewer can also call it; other company cannot see this receipt (not_found).
    TestApp::ok(
        app.run(
            &viewer,
            company,
            "receipt.match_candidates",
            json!({ "id": receipt_id }),
        )
        .await,
    );
    assert_eq!(
        code(
            app.run(
                &alice,
                other_company,
                "receipt.match_candidates",
                json!({ "id": receipt_id }),
            )
            .await
        ),
        "not_found"
    );

    // Receipt must NOT have been auto-attached.
    let detail = TestApp::ok(
        app.run(&alice, company, "receipt.get", json!({ "id": receipt_id }))
            .await,
    );
    assert_eq!(detail["receipt_document"]["status"], "ready");
    assert!(detail["receipt_document"]["imported_transaction_id"].is_null());
}

#[tokio::test]
async fn match_candidates_without_date_matches_across_dates_within_amount_gap() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let alice = app.person("Alice").await;
    let company = app.company(&alice).await;
    let (conn_id, feed_account_id) = setup_feed(&app, &alice, company, "Operating Card").await;

    // 20% of 15_000 is 3_000 (> 2_500 floor), so -18_000 is kept and -18_001 is dropped.
    let txn_exact = insert_txn(
        &app,
        company,
        conn_id,
        feed_account_id,
        NaiveDate::from_ymd_opt(2026, 2, 1).unwrap(),
        -15_000,
        Some("CASCADE TOOLS"),
        None,
        None,
    )
    .await;
    let txn_at_gap = insert_txn(
        &app,
        company,
        conn_id,
        feed_account_id,
        NaiveDate::from_ymd_opt(2026, 5, 15).unwrap(),
        -18_000,
        Some("CASCADE TOOLS"),
        None,
        None,
    )
    .await;
    let _txn_over_gap = insert_txn(
        &app,
        company,
        conn_id,
        feed_account_id,
        NaiveDate::from_ymd_opt(2026, 5, 15).unwrap(),
        -18_001,
        Some("CASCADE TOOLS"),
        None,
        None,
    )
    .await;

    let receipt_id = insert_receipt_row(
        &app,
        company,
        "no-date-receipt",
        ReceiptDocumentType::Receipt,
        Some("Cascade Tools"),
        None,
        Some(15_000),
        None,
        app.now(),
    )
    .await;

    let res = TestApp::ok(
        app.run(&alice, company, "receipt.match_candidates", json!({ "id": receipt_id }))
            .await,
    );
    let cands = res["candidates"].as_array().unwrap();
    assert_eq!(cands.len(), 2);
    assert_eq!(cands[0]["transaction_id"], txn_exact.to_string());
    assert_eq!(cands[0]["confidence"], 0.75);
    assert_eq!(cands[1]["transaction_id"], txn_at_gap.to_string());
    assert_eq!(cands[1]["confidence"], 0.25);
    assert_eq!(cands[1]["reasons"], json!(["merchant_overlap"]));
}

#[tokio::test]
async fn duplicate_detection_runs_on_extraction_and_ports_rails_spec_cases() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let alice = app.person("Alice").await;
    let company = app.company(&alice).await;
    let t0 = Utc.with_ymd_and_hms(2026, 4, 18, 10, 0, 0).unwrap();
    app.set_now(t0);

    // 1. Original receipt extracted first.
    let orig_pdf = build_real_pdf(&[
        "TIMBERLINE HARDWARE #409",
        "04/14/2026",
        "SUBTOTAL $355.00",
        "TAX $29.50",
        "TOTAL $384.50",
    ]);
    let up_orig = TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.upload",
            json!({
                "filename": "orig.pdf",
                "content_base64": BASE64_STANDARD.encode(&orig_pdf),
            }),
        )
        .await,
    );
    let orig_id = Uuid::parse_str(up_orig["receipt_document"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(app.run(&alice, company, "receipt.process_extractions", empty()).await);

    let orig_detail = TestApp::ok(app.run(&alice, company, "receipt.get", json!({ "id": orig_id })).await);
    assert!(orig_detail["receipt_document"]["possible_duplicate_receipt_document_id"].is_null());

    // 2. Transformed duplicate (normalized merchant matches) extracted later -> flagged in same tx!
    app.set_now(t0 + Duration::minutes(5));
    let dup_pdf = build_real_pdf(&[
        "Timberline Hardware",
        "04/14/2026",
        "SUBTOTAL $355.00",
        "TAX $29.50",
        "TOTAL $384.50",
    ]);
    let up_dup = TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.upload",
            json!({
                "filename": "dup.pdf",
                "content_base64": BASE64_STANDARD.encode(&dup_pdf),
            }),
        )
        .await,
    );
    let dup_id = Uuid::parse_str(up_dup["receipt_document"]["id"].as_str().unwrap()).unwrap();

    // 3. Unrelated card issuer payment with identical amount and date -> NOT flagged!
    let issuer_pdf = build_real_pdf(&["METRO CARD SERVICES", "04/14/2026", "PAYMENT RECEIVED", "TOTAL $384.50"]);
    let up_issuer = TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.upload",
            json!({
                "filename": "issuer.pdf",
                "content_base64": BASE64_STANDARD.encode(&issuer_pdf),
            }),
        )
        .await,
    );
    let issuer_id = Uuid::parse_str(up_issuer["receipt_document"]["id"].as_str().unwrap()).unwrap();

    let report = TestApp::ok(app.run(&alice, company, "receipt.process_extractions", empty()).await);
    assert_eq!(report["completed"], 2);

    let dup_detail = TestApp::ok(app.run(&alice, company, "receipt.get", json!({ "id": dup_id })).await);
    let dup_doc = &dup_detail["receipt_document"];
    assert_eq!(dup_doc["possible_duplicate_receipt_document_id"], orig_id.to_string());
    assert_eq!(
        dup_doc["possible_duplicate_match_reason"],
        format!("Possible duplicate of receipt #{orig_id} (exact amount + same date + merchant match)")
    );
    assert_eq!(dup_doc["extraction_result"]["possible_duplicate"]["confidence"], 0.98);
    assert_eq!(
        dup_doc["extraction_result"]["possible_duplicate"]["reasons"],
        json!(["exact amount", "same date", "merchant match"])
    );
    // Extraction metadata and fields are preserved alongside `possible_duplicate`.
    assert!(dup_doc["extraction_result"]["_meta"]["confidence_score"].is_number());
    assert_eq!(
        dup_doc["extraction_result"]["merchant_name"]["value"],
        "Timberline Hardware"
    );

    let issuer_detail = TestApp::ok(
        app.run(&alice, company, "receipt.get", json!({ "id": issuer_id }))
            .await,
    );
    assert!(issuer_detail["receipt_document"]["possible_duplicate_receipt_document_id"].is_null());
    assert!(issuer_detail["receipt_document"]["possible_duplicate_match_reason"].is_null());
    assert!(
        issuer_detail["receipt_document"]["extraction_result"]
            .get("possible_duplicate")
            .is_none()
    );
}

#[tokio::test]
async fn duplicate_detection_reruns_on_update_and_clears_when_no_longer_matching() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let alice = app.person("Alice").await;
    let company = app.company(&alice).await;
    let t0 = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();
    app.set_now(t0);

    let orig_id = insert_receipt_row(
        &app,
        company,
        "orig-edit-test",
        ReceiptDocumentType::Receipt,
        Some("PINE RIDGE LUMBER"),
        Some(NaiveDate::from_ymd_opt(2026, 5, 30).unwrap()),
        Some(8_500),
        Some("7744"),
        t0 - Duration::hours(2),
    )
    .await;

    // Upload a fresh receipt (initially no extracted fields -> no duplicate).
    let up = TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.upload",
            json!({
                "filename": "edit-me.png",
                "content_base64": BASE64_STANDARD.encode(png_bytes(b"edit-dup-test")),
            }),
        )
        .await,
    );
    let doc_id = Uuid::parse_str(up["receipt_document"]["id"].as_str().unwrap()).unwrap();

    // Update extracted fields to match original -> duplicate detected in the same transaction.
    let flagged = TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.update",
            json!({
                "id": doc_id,
                "extracted_merchant_name": "Pine Ridge Lumber LLC",
                "extracted_transaction_date": "2026-05-30",
                "extracted_total_cents": 8_500,
            }),
        )
        .await,
    );
    assert_eq!(
        flagged["receipt_document"]["possible_duplicate_receipt_document_id"],
        orig_id.to_string()
    );
    assert_eq!(
        flagged["receipt_document"]["extraction_result"]["possible_duplicate"]["confidence"],
        0.98
    );

    // Preview changing merchant to an unrelated one shows cleared duplicate, without persisting!
    let preview = TestApp::ok(
        app.preview(
            &alice,
            company,
            "receipt.update",
            json!({
                "id": doc_id,
                "extracted_merchant_name": "CEDAR CREEK COURIER",
            }),
        )
        .await,
    );
    assert_eq!(preview["preview"], true);
    assert!(preview["receipt_document"]["possible_duplicate_receipt_document_id"].is_null());

    // Stored record is still flagged after preview rolled back.
    let still_flagged = TestApp::ok(app.run(&alice, company, "receipt.get", json!({ "id": doc_id })).await);
    assert_eq!(
        still_flagged["receipt_document"]["possible_duplicate_receipt_document_id"],
        orig_id.to_string()
    );

    // Commit the merchant change -> `possible_duplicate` is cleared in DB.
    let cleared = TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.update",
            json!({
                "id": doc_id,
                "extracted_merchant_name": "CEDAR CREEK COURIER",
            }),
        )
        .await,
    );
    assert!(cleared["receipt_document"]["possible_duplicate_receipt_document_id"].is_null());
    assert!(cleared["receipt_document"]["possible_duplicate_match_reason"].is_null());
    assert!(
        cleared["receipt_document"]["extraction_result"]
            .get("possible_duplicate")
            .is_none()
    );

    // Adding matching card_last4 re-flags via exact amount (4) + same date (3) + card (2) = 0.90.
    let card_flagged = TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.update",
            json!({
                "id": doc_id,
                "extracted_card_last4": "7744",
            }),
        )
        .await,
    );
    assert_eq!(
        card_flagged["receipt_document"]["possible_duplicate_receipt_document_id"],
        orig_id.to_string()
    );
    assert_eq!(
        card_flagged["receipt_document"]["extraction_result"]["possible_duplicate"]["confidence"],
        0.9
    );
    assert_eq!(
        card_flagged["receipt_document"]["extraction_result"]["possible_duplicate"]["reasons"],
        json!(["exact amount", "same date", "card last4 match"])
    );

    // Clearing total makes receipt ineligible and clears `possible_duplicate`.
    let ineligible = TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.update",
            json!({
                "id": doc_id,
                "extracted_total_cents": null,
            }),
        )
        .await,
    );
    assert!(ineligible["receipt_document"]["possible_duplicate_receipt_document_id"].is_null());
    assert!(
        ineligible["receipt_document"]["extraction_result"]
            .get("possible_duplicate")
            .is_none()
    );
}

#[tokio::test]
async fn duplicate_detection_enforces_120_day_window_40_row_cap_doc_type_and_rls() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let alice = app.person("Alice").await;
    let company = app.company(&alice).await;
    let other_company = app.company(&alice).await;
    let now = Utc.with_ymd_and_hms(2026, 8, 1, 12, 0, 0).unwrap();
    app.set_now(now);

    let d0 = NaiveDate::from_ymd_opt(2026, 7, 25).unwrap();

    // Cross-company identical receipt -> must be invisible due to RLS.
    let _other_co = insert_receipt_row(
        &app,
        other_company,
        "other-co-dup",
        ReceiptDocumentType::Receipt,
        Some("SUMMIT BAKERY"),
        Some(d0),
        Some(2_400),
        Some("9102"),
        now - Duration::days(1),
    )
    .await;

    // `unknown` document_type in same company -> must be ignored as a duplicate candidate.
    let _unknown_doc = insert_receipt_row(
        &app,
        company,
        "unknown-doc-dup",
        ReceiptDocumentType::Unknown,
        Some("SUMMIT BAKERY"),
        Some(d0),
        Some(2_400),
        Some("9102"),
        now - Duration::days(1),
    )
    .await;

    // Receipt created 121 days ago -> outside 120-day window -> must NOT match.
    let _too_old = insert_receipt_row(
        &app,
        company,
        "too-old-121d",
        ReceiptDocumentType::Receipt,
        Some("SUMMIT BAKERY"),
        Some(d0),
        Some(2_400),
        Some("9102"),
        now - Duration::days(121),
    )
    .await;

    let subject_up = TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.upload",
            json!({
                "filename": "subject.png",
                "content_base64": BASE64_STANDARD.encode(png_bytes(b"window-cap-subject")),
            }),
        )
        .await,
    );
    let subject_id = Uuid::parse_str(subject_up["receipt_document"]["id"].as_str().unwrap()).unwrap();

    let none_yet = TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.update",
            json!({
                "id": subject_id,
                "extracted_merchant_name": "SUMMIT BAKERY",
                "extracted_transaction_date": "2026-07-25",
                "extracted_total_cents": 2_400,
                "extracted_card_last4": "9102",
            }),
        )
        .await,
    );
    assert!(
        none_yet["receipt_document"]["possible_duplicate_receipt_document_id"].is_null(),
        "RLS, unknown doc_type, and >120d rows must not match"
    );

    // Insert a receipt exactly 120 days ago -> at window boundary -> DOES match!
    let at_boundary_id = insert_receipt_row(
        &app,
        company,
        "at-boundary-120d",
        ReceiptDocumentType::Receipt,
        Some("SUMMIT BAKERY"),
        Some(d0),
        Some(2_400),
        Some("9102"),
        now - Duration::days(120),
    )
    .await;

    let hit = TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.update",
            json!({
                "id": subject_id,
                "extracted_total_cents": 2_401, // within 5c tolerance -> still matches at_boundary_id
            }),
        )
        .await,
    );
    assert_eq!(
        hit["receipt_document"]["possible_duplicate_receipt_document_id"],
        at_boundary_id.to_string()
    );

    // Insert 40 newer non-matching receipts within the 5-cent total band so
    // `at_boundary_id` (120 days old) falls outside the LIMIT 40 newest candidates.
    for i in 0..40 {
        insert_receipt_row(
            &app,
            company,
            &format!("filler-{i}"),
            ReceiptDocumentType::Receipt,
            Some(&format!("OTHER VENDOR {i}")),
            Some(NaiveDate::from_ymd_opt(2026, 7, 1).unwrap()),
            Some(2_400),
            None,
            now - Duration::hours(1 + i as i64),
        )
        .await;
    }

    let capped_out = TestApp::ok(
        app.run(
            &alice,
            company,
            "receipt.update",
            json!({
                "id": subject_id,
                "extracted_total_cents": 2_400,
            }),
        )
        .await,
    );
    assert!(
        capped_out["receipt_document"]["possible_duplicate_receipt_document_id"].is_null(),
        "candidate beyond newest 40 rows must not be loaded or matched"
    );
}

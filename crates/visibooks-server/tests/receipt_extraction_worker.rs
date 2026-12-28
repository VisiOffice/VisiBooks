//! Isolated integration test for the cross-company receipt extraction
//! background worker (`process_due_extractions` and `ReceiptExtractionWorker`,
//! issue #105). Lives in its own test binary so unscoped cross-company polling
//! never races with single-company tests.

mod common;

use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use common::TestApp;
use serde_json::json;
use uuid::Uuid;
use visibooks_server::receipt_extraction_worker::{
    DEFAULT_EXTRACTION_BATCH_LIMIT, ReceiptExtractionWorker, process_due_extractions,
};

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

#[tokio::test]
async fn worker_drains_due_extractions_across_companies_and_shuts_down_cleanly() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let alice = app.person("Alice").await;
    let bob = app.person("Bob").await;
    let company_a = app.company(&alice).await;
    let company_b = app.company(&bob).await;

    let pdf_a = build_real_pdf(&[
        "SUMMIT BAKERY LLC",
        "07/02/2026",
        "SUBTOTAL $19.00",
        "TAX $1.00",
        "TOTAL $20.00",
    ]);
    let pdf_b = build_real_pdf(&[
        "RIVERFRONT PRINT",
        "07/03/2026",
        "SUBTOTAL $45.00",
        "TAX $4.00",
        "TOTAL $49.00",
    ]);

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

    let up_b = TestApp::ok(
        app.run(
            &bob,
            company_b,
            "receipt.upload",
            json!({ "filename": "b.pdf", "content_base64": BASE64_STANDARD.encode(&pdf_b) }),
        )
        .await,
    );
    let id_b = Uuid::parse_str(up_b["receipt_document"]["id"].as_str().unwrap()).unwrap();

    let report = process_due_extractions(&app.state, app.now(), DEFAULT_EXTRACTION_BATCH_LIMIT)
        .await
        .unwrap();
    assert_eq!(report.examined, 2);
    assert_eq!(report.completed, 2);
    assert_eq!(report.failed, 0);

    let da = TestApp::ok(app.run(&alice, company_a, "receipt.get", json!({ "id": id_a })).await);
    assert_eq!(da["receipt_document"]["status"], "ready");
    assert_eq!(da["receipt_document"]["extracted_merchant_name"], "SUMMIT BAKERY LLC");
    assert_eq!(da["receipt_document"]["extracted_total_cents"], 2_000);

    let db = TestApp::ok(app.run(&bob, company_b, "receipt.get", json!({ "id": id_b })).await);
    assert_eq!(db["receipt_document"]["status"], "ready");
    assert_eq!(db["receipt_document"]["extracted_merchant_name"], "RIVERFRONT PRINT");
    assert_eq!(db["receipt_document"]["extracted_total_cents"], 4_900);

    // Second pass is a no-op.
    let second = process_due_extractions(&app.state, app.now(), DEFAULT_EXTRACTION_BATCH_LIMIT)
        .await
        .unwrap();
    assert_eq!(second.examined, 0);

    // Worker ticker starts and shuts down cleanly.
    let worker = ReceiptExtractionWorker::start_with_interval(app.state.clone(), Duration::from_millis(20));
    tokio::time::sleep(Duration::from_millis(50)).await;
    worker.close().await;
}

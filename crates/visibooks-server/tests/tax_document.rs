mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use chrono::{Duration, TimeZone, Utc};
use common::{TestApp, code};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::Row;
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::permissions::{Permission, Role};
use visibooks_domain::tax_document::{self, MAX_TAX_DOCUMENT_BYTES, TaxDocumentContentType};

fn pdf_bytes(body: &[u8]) -> Vec<u8> {
    let mut out = b"%PDF-1.7\n".to_vec();
    out.extend_from_slice(body);
    out
}

fn csv_bytes(body: &[u8]) -> Vec<u8> {
    body.to_vec()
}

fn jpeg_bytes() -> Vec<u8> {
    vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00]
}

fn png_bytes() -> Vec<u8> {
    vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D]
}

async fn get_http(app: &TestApp, uri: &str) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let req = Request::get(uri).body(Body::empty()).unwrap();
    let res = visibooks_server::router(app.state.clone()).oneshot(req).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let body = res.into_body().collect().await.unwrap().to_bytes().to_vec();
    (status, headers, body)
}

async fn mcp(app: &TestApp, key: &str, body: Value) -> Value {
    let req = Request::post("/mcp")
        .header("authorization", format!("Bearer {key}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let res = visibooks_server::router(app.state.clone()).oneshot(req).await.unwrap();
    serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap()
}

/// Ports `spec/requests/api/books/tax_documents_spec.rb`:
/// accepts PDF, CSV, JPG, and PNG with canonical extensions under a
/// company/year/SHA-256 key, and rejects unsupported types and oversized/empty
/// files with the Rails messages.
#[tokio::test]
async fn upload_accepts_allowed_types_and_rejects_unsupported_and_oversized() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let alice = app.person("Alice").await;
    let company = app.company(&alice).await;

    let samples: [(&str, &str, Vec<u8>, &str); 4] = [
        ("statement.pdf", "application/pdf", pdf_bytes(b"tax-stmt-2025"), ".pdf"),
        (
            "ledger.csv",
            "text/csv",
            csv_bytes(b"vendor,amount\nAcme,1250.00\n"),
            ".csv",
        ),
        ("receipt.jpg", "image/jpeg", jpeg_bytes(), ".jpg"),
        ("scan.png", "image/png", png_bytes(), ".png"),
    ];

    for (filename, content_type, bytes, expected_ext) in &samples {
        let res = TestApp::ok(
            app.run(
                &alice,
                company,
                "tax_document.upload",
                json!({
                    "year": 2025,
                    "kind": "other",
                    "filename": filename,
                    "content_type": content_type,
                    "content_base64": BASE64_STANDARD.encode(bytes),
                }),
            )
            .await,
        );
        let doc = &res["tax_document"];
        let id = Uuid::parse_str(doc["id"].as_str().unwrap()).unwrap();
        let expected_sha = hex::encode(Sha256::digest(bytes));
        assert_eq!(doc["year"], 2025);
        assert_eq!(doc["kind"], "other");
        assert_eq!(doc["filename"], *filename);
        assert_eq!(doc["content_type"], *content_type);
        assert_eq!(doc["file_size_bytes"], bytes.len() as i64);
        assert_eq!(doc["sha256"], expected_sha);
        assert!(doc["uploaded_by"].is_string());
        assert!(doc["archived_at"].is_null());
        assert!(doc.get("blob_key").is_none(), "internal blob_key must not be exposed");

        let stored = {
            let mut tx = app.store.begin(company).await.unwrap();
            visibooks_store::tax_documents::get(&mut tx, id).await.unwrap().unwrap()
        };
        assert_eq!(
            stored.blob_key,
            format!("companies/{company}/tax_documents/2025/{expected_sha}{expected_ext}")
        );
        assert!(stored.blob_key.ends_with(expected_ext));
        assert_eq!(
            app.state.blobs.get(&stored.blob_key).await.unwrap(),
            Some(bytes.clone())
        );
    }

    // Rejects unsupported type (text/plain) with Rails message and inserts no row.
    let err_txt = app
        .run(
            &alice,
            company,
            "tax_document.upload",
            json!({
                "year": 2025,
                "kind": "other",
                "filename": "notes.txt",
                "content_type": "text/plain",
                "content_base64": BASE64_STANDARD.encode(b"plain text notes"),
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(err_txt.code(), "unsupported_file_type");
    assert_eq!(err_txt.to_string(), "File type not allowed");

    // Rejects GIF/WebP (allowed for attachments, NOT for tax documents) and spoofed bytes.
    for (filename, ct, bytes) in [
        ("anim.gif", "image/gif", b"GIF89a\x01\x00".as_slice()),
        (
            "evil.pdf",
            "application/pdf",
            b"<html><script>alert(1)</script></html>".as_slice(),
        ),
        ("fake.csv", "text/csv", png_bytes().as_slice()),
        ("nul.csv", "text/csv", b"a,b\x00c".as_slice()),
    ] {
        let err = app
            .run(
                &alice,
                company,
                "tax_document.upload",
                json!({
                    "year": 2025,
                    "filename": filename,
                    "content_type": ct,
                    "content_base64": BASE64_STANDARD.encode(bytes),
                }),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), "unsupported_file_type", "{filename}");
        assert_eq!(err.to_string(), "File type not allowed", "{filename}");
    }

    // Empty file refused with Rails message.
    let err_empty = app
        .run(
            &alice,
            company,
            "tax_document.upload",
            json!({
                "year": 2025,
                "filename": "empty.pdf",
                "content_type": "application/pdf",
                "content_base64": "",
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(err_empty.code(), "empty_file");
    assert_eq!(err_empty.to_string(), "File is required");

    // Over 20 MB refused with Rails message.
    let mut oversized = vec![b'x'; MAX_TAX_DOCUMENT_BYTES + 1];
    oversized[..5].copy_from_slice(b"%PDF-");
    let err_big = app
        .run(
            &alice,
            company,
            "tax_document.upload",
            json!({
                "year": 2025,
                "filename": "huge.pdf",
                "content_type": "application/pdf",
                "content_base64": BASE64_STANDARD.encode(&oversized),
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(err_big.code(), "file_too_large");
    assert_eq!(err_big.to_string(), "File must be under 20 MB");

    // Year bounds enforced (2001..=2099).
    for bad_year in [2000, 2100] {
        assert_eq!(
            code(
                app.run(
                    &alice,
                    company,
                    "tax_document.upload",
                    json!({
                        "year": bad_year,
                        "filename": "stmt.pdf",
                        "content_type": "application/pdf",
                        "content_base64": BASE64_STANDARD.encode(pdf_bytes(b"y")),
                    }),
                )
                .await
            ),
            "invalid_year"
        );
        assert_eq!(
            code(
                app.run(&alice, company, "tax_document.list", json!({ "year": bad_year }))
                    .await
            ),
            "invalid_year"
        );
    }

    // Invalid filename and invalid base64.
    for bad_name in ["", "  ", "../escape.pdf", "sub/dir.pdf"] {
        assert_eq!(
            code(
                app.run(
                    &alice,
                    company,
                    "tax_document.upload",
                    json!({
                        "year": 2025,
                        "filename": bad_name,
                        "content_type": "application/pdf",
                        "content_base64": BASE64_STANDARD.encode(pdf_bytes(b"ok")),
                    }),
                )
                .await
            ),
            "invalid_input"
        );
    }
    assert_eq!(
        code(
            app.run(
                &alice,
                company,
                "tax_document.upload",
                json!({
                    "year": 2025,
                    "filename": "bad.pdf",
                    "content_type": "application/pdf",
                    "content_base64": "!!!not-base64!!!",
                }),
            )
            .await
        ),
        "invalid_input"
    );

    // Still exactly the 4 valid uploads in the DB.
    let listed = TestApp::ok(
        app.run(&alice, company, "tax_document.list", json!({ "year": 2025 }))
            .await,
    );
    assert_eq!(listed["tax_documents"].as_array().unwrap().len(), 4);
}

/// Ports `GET /api/books/tax_documents/:id/download` specs (fresh vs archived)
/// and verifies tax package exclusion of archived documents plus token expiry.
#[tokio::test]
async fn download_serves_fresh_and_archived_and_tax_package_excludes_archived() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let alice = app.person("Alice").await;
    let company = app.company(&alice).await;

    let t0 = Utc.with_ymd_and_hms(2026, 2, 1, 10, 0, 0).unwrap();
    app.set_now(t0);

    let fresh_bytes = pdf_bytes(b"fresh-1099-nec");
    let fresh = TestApp::ok(
        app.run(
            &alice,
            company,
            "tax_document.upload",
            json!({
                "year": 2025,
                "kind": "form_1099",
                "counterparty": "Acme Contracting LLC",
                "description": "2025 1099-NEC",
                "filename": "acme-1099.pdf",
                "content_type": "application/pdf",
                "content_base64": BASE64_STANDARD.encode(&fresh_bytes),
            }),
        )
        .await,
    )["tax_document"]
        .clone();
    let fresh_id = Uuid::parse_str(fresh["id"].as_str().unwrap()).unwrap();

    // Also upload a CSV and mark it archived (simulating cold-storage archival / Rails import).
    let archived_bytes = csv_bytes(b"employee,wages\nJane,85000.00\n");
    let archived = TestApp::ok(
        app.run(
            &alice,
            company,
            "tax_document.upload",
            json!({
                "year": 2025,
                "kind": "w2",
                "counterparty": "Payroll Provider",
                "filename": "w2-summary.csv",
                "content_type": "text/csv",
                "content_base64": BASE64_STANDARD.encode(&archived_bytes),
            }),
        )
        .await,
    )["tax_document"]
        .clone();
    let archived_id = Uuid::parse_str(archived["id"].as_str().unwrap()).unwrap();
    let archived_at = t0 + Duration::days(30);
    {
        let mut tx = app.store.begin(company).await.unwrap();
        sqlx::query("UPDATE tax_documents SET archived_at = $2 WHERE id = $1")
            .bind(archived_id)
            .bind(archived_at)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }

    // Fresh download serves from hot storage with 1-hour expiry and exact bytes.
    let t_dl = t0 + Duration::minutes(10);
    app.set_now(t_dl);
    let fresh_dl = TestApp::ok(
        app.run(&alice, company, "tax_document.download", json!({ "id": fresh_id }))
            .await,
    );
    assert_eq!(fresh_dl["archived"], false);
    assert_eq!(fresh_dl["storage_tier"], "hot");
    assert_eq!(fresh_dl["download_url_expires_at"], json!(t_dl + Duration::hours(1)));
    let fresh_url = fresh_dl["download_url"].as_str().unwrap().to_owned();
    let (status, headers, body) = get_http(&app, &fresh_url).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, fresh_bytes);
    assert_eq!(headers.get(header::CONTENT_TYPE).unwrap(), "application/pdf");
    assert_eq!(
        headers.get(header::CONTENT_DISPOSITION).unwrap(),
        "attachment; filename=\"acme-1099.pdf\""
    );
    assert_eq!(headers.get(header::X_CONTENT_TYPE_OPTIONS).unwrap(), "nosniff");
    assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "private, no-store");

    // Archived download serves via the cold-storage seam with archived=true and storage_tier="cold".
    let archived_dl = TestApp::ok(
        app.run(&alice, company, "tax_document.download", json!({ "id": archived_id }))
            .await,
    );
    assert_eq!(archived_dl["archived"], true);
    assert_eq!(archived_dl["storage_tier"], "cold");
    assert_eq!(archived_dl["tax_document"]["archived_at"], json!(archived_at));
    let archived_url = archived_dl["download_url"].as_str().unwrap().to_owned();
    let (arch_status, arch_headers, arch_body) = get_http(&app, &archived_url).await;
    assert_eq!(arch_status, StatusCode::OK);
    assert_eq!(arch_body, archived_bytes);
    assert_eq!(arch_headers.get(header::CONTENT_TYPE).unwrap(), "text/csv");

    // Token expires after 1 hour.
    app.set_now(t_dl + Duration::seconds(3601));
    let (exp_status, _, exp_body) = get_http(&app, &fresh_url).await;
    assert_eq!(exp_status, StatusCode::FORBIDDEN);
    let exp_json: Value = serde_json::from_slice(&exp_body).unwrap();
    assert_eq!(exp_json["error"]["code"], "download_token_expired");

    // List includes archived by default (matching Rails index), excludes them when include_archived=false.
    let all_2025 = TestApp::ok(
        app.run(&alice, company, "tax_document.list", json!({ "year": 2025 }))
            .await,
    );
    assert_eq!(all_2025["tax_documents"].as_array().unwrap().len(), 2);

    let active_2025 = TestApp::ok(
        app.run(
            &alice,
            company,
            "tax_document.list",
            json!({ "year": 2025, "include_archived": false }),
        )
        .await,
    );
    let active_ids: Vec<&str> = active_2025["tax_documents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["id"].as_str().unwrap())
        .collect();
    assert_eq!(active_ids, vec![fresh_id.to_string().as_str()]);

    // Tax package query excludes archived documents unconditionally.
    let pkg_docs = {
        let mut tx = app.store.begin(company).await.unwrap();
        visibooks_store::tax_documents::list_for_tax_package(&mut tx, 2025)
            .await
            .unwrap()
    };
    assert_eq!(pkg_docs.len(), 1);
    assert_eq!(pkg_docs[0].id, fresh_id);
}

#[tokio::test]
async fn list_filters_by_year_and_kind_newest_first_and_links_contacts_across_merge() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let alice = app.person("Alice").await;
    let company = app.company(&alice).await;

    let c1 = TestApp::ok(
        app.run(
            &alice,
            company,
            "contact.create",
            json!({ "name": "Northwind Consulting", "contact_type": "vendor" }),
        )
        .await,
    )["contact"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let c2 = TestApp::ok(
        app.run(
            &alice,
            company,
            "contact.create",
            json!({ "name": "Northwind Consulting LLC", "contact_type": "vendor" }),
        )
        .await,
    )["contact"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let t0 = Utc.with_ymd_and_hms(2026, 3, 1, 9, 0, 0).unwrap();
    app.set_now(t0);
    // Default kind -> "other", year 2024.
    let doc_2024 = TestApp::ok(
        app.run(
            &alice,
            company,
            "tax_document.upload",
            json!({
                "year": 2024,
                "filename": "prior-year.pdf",
                "content_type": "application/pdf",
                "content_base64": BASE64_STANDARD.encode(pdf_bytes(b"2024")),
            }),
        )
        .await,
    )["tax_document"]
        .clone();
    assert_eq!(doc_2024["kind"], "other");

    // 2025 W-9 linked to contact c2 with omitted counterparty -> defaults to contact name.
    app.set_now(t0 + Duration::seconds(10));
    let doc_w9 = TestApp::ok(
        app.run(
            &alice,
            company,
            "tax_document.upload",
            json!({
                "year": 2025,
                "kind": "w9",
                "contact_id": c2,
                "filename": "w9.pdf",
                "content_type": "application/pdf",
                "content_base64": BASE64_STANDARD.encode(pdf_bytes(b"w9-body")),
            }),
        )
        .await,
    )["tax_document"]
        .clone();
    assert_eq!(doc_w9["contact_id"], c2);
    assert_eq!(doc_w9["counterparty"], "Northwind Consulting LLC");

    // 2025 Form 1098 (newer than W-9).
    app.set_now(t0 + Duration::seconds(20));
    let doc_1098 = TestApp::ok(
        app.run(
            &alice,
            company,
            "tax_document.upload",
            json!({
                "year": 2025,
                "kind": "form_1098",
                "counterparty": "First Mortgage Bank",
                "description": "Mortgage interest statement",
                "filename": "1098.pdf",
                "content_type": "application/pdf",
                "content_base64": BASE64_STANDARD.encode(pdf_bytes(b"1098-body")),
            }),
        )
        .await,
    )["tax_document"]
        .clone();

    // Nonexistent contact refused with not_found.
    assert_eq!(
        code(
            app.run(
                &alice,
                company,
                "tax_document.upload",
                json!({
                    "year": 2025,
                    "contact_id": Uuid::now_v7(),
                    "filename": "bad-contact.pdf",
                    "content_type": "application/pdf",
                    "content_base64": BASE64_STANDARD.encode(pdf_bytes(b"x")),
                }),
            )
            .await
        ),
        "not_found"
    );

    // List 2025 returns newest first (1098 then w9) and excludes 2024.
    let list_2025 = TestApp::ok(
        app.run(&alice, company, "tax_document.list", json!({ "year": 2025 }))
            .await,
    );
    let ids_2025: Vec<&str> = list_2025["tax_documents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids_2025,
        vec![doc_1098["id"].as_str().unwrap(), doc_w9["id"].as_str().unwrap()]
    );

    // Filter 2025 by kind=w9.
    let list_w9 = TestApp::ok(
        app.run(
            &alice,
            company,
            "tax_document.list",
            json!({ "year": 2025, "kind": "w9" }),
        )
        .await,
    );
    let ids_w9: Vec<&str> = list_w9["tax_documents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids_w9, vec![doc_w9["id"].as_str().unwrap()]);

    // Contact referenced by a tax document cannot be deleted directly.
    assert_eq!(
        code(
            app.preview(&alice, company, "contact.delete", json!({ "id": c2 }))
                .await
        ),
        "contact_in_use"
    );

    // Merging c2 into c1 reassigns tax_documents.contact_id to c1.
    let merge_input = json!({ "survivor_contact_id": c1, "merged_contact_id": c2 });
    let merged = TestApp::ok(app.confirm(&alice, company, "contact.merge", merge_input).await);
    assert_eq!(merged["moves"]["tax_documents"], 1);

    let after_merge = TestApp::ok(
        app.run(&alice, company, "tax_document.download", json!({ "id": doc_w9["id"] }))
            .await,
    );
    assert_eq!(after_merge["tax_document"]["contact_id"], c1);
}

#[tokio::test]
async fn delete_requires_confirmation_handles_shared_sha256_and_preview_is_side_effect_free() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let alice = app.person("Alice").await;
    let company = app.company(&alice).await;

    let bytes = pdf_bytes(b"duplicate-tax-form");
    let sha = hex::encode(Sha256::digest(&bytes));
    let expected_key = tax_document::blob_key(company, 2025, &sha, TaxDocumentContentType::Pdf);

    // Preview upload writes neither DB row nor blob.
    let preview_up = TestApp::ok(
        app.preview(
            &alice,
            company,
            "tax_document.upload",
            json!({
                "year": 2025,
                "filename": "preview.pdf",
                "content_type": "application/pdf",
                "content_base64": BASE64_STANDARD.encode(&bytes),
            }),
        )
        .await,
    );
    assert_eq!(preview_up["preview"], true);
    assert_eq!(app.state.blobs.get(&expected_key).await.unwrap(), None);

    // Upload the same file twice in the same year -> both share company/year/SHA-256 key.
    let doc1 = TestApp::ok(
        app.run(
            &alice,
            company,
            "tax_document.upload",
            json!({
                "year": 2025,
                "kind": "form_1099",
                "filename": "copy1.pdf",
                "content_type": "application/pdf",
                "content_base64": BASE64_STANDARD.encode(&bytes),
            }),
        )
        .await,
    )["tax_document"]
        .clone();
    let doc2 = TestApp::ok(
        app.run(
            &alice,
            company,
            "tax_document.upload",
            json!({
                "year": 2025,
                "kind": "form_1099",
                "filename": "copy2.pdf",
                "content_type": "application/pdf",
                "content_base64": BASE64_STANDARD.encode(&bytes),
            }),
        )
        .await,
    )["tax_document"]
        .clone();
    let id1 = doc1["id"].as_str().unwrap().to_owned();
    let id2 = doc2["id"].as_str().unwrap().to_owned();
    assert_ne!(id1, id2);
    assert_eq!(app.state.blobs.get(&expected_key).await.unwrap(), Some(bytes.clone()));

    // Direct delete without confirm_token is refused.
    assert_eq!(
        code(
            app.run(&alice, company, "tax_document.delete", json!({ "id": id1 }))
                .await
        ),
        "needs_confirmation"
    );

    // Preview delete leaves both rows and blob intact.
    let del1_preview = TestApp::ok(
        app.preview(&alice, company, "tax_document.delete", json!({ "id": id1 }))
            .await,
    );
    assert_eq!(del1_preview["preview"], true);
    assert!(del1_preview["confirm_token"].is_string());
    assert_eq!(app.state.blobs.get(&expected_key).await.unwrap(), Some(bytes.clone()));

    // Confirm delete of first doc: row deleted, event emitted, shared blob stays for doc2!
    let del1 = TestApp::ok(
        app.confirm(&alice, company, "tax_document.delete", json!({ "id": id1 }))
            .await,
    );
    assert_eq!(del1["deleted"], true);
    assert_eq!(app.state.blobs.get(&expected_key).await.unwrap(), Some(bytes.clone()));

    // Second doc still downloads cleanly.
    let dl2 = TestApp::ok(
        app.run(&alice, company, "tax_document.download", json!({ "id": id2 }))
            .await,
    );
    let (status, _, body) = get_http(&app, dl2["download_url"].as_str().unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, bytes);

    // Events for id1 include both upload and delete.
    let evs = TestApp::ok(
        app.run(&alice, company, "event.list", json!({ "entity_id": id1 }))
            .await,
    );
    let kinds: Vec<&str> = evs["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, vec!["tax_document.deleted", "tax_document.uploaded"]);

    // Confirm delete of second (last) doc removes the stored blob too!
    let del2 = TestApp::ok(
        app.confirm(&alice, company, "tax_document.delete", json!({ "id": id2 }))
            .await,
    );
    assert_eq!(del2["deleted"], true);
    assert_eq!(app.state.blobs.get(&expected_key).await.unwrap(), None);

    // Deleting when blob is already absent succeeds cleanly.
    let doc3 = TestApp::ok(
        app.run(
            &alice,
            company,
            "tax_document.upload",
            json!({
                "year": 2025,
                "filename": "vanished.pdf",
                "content_type": "application/pdf",
                "content_base64": BASE64_STANDARD.encode(&bytes),
            }),
        )
        .await,
    )["tax_document"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    app.state.blobs.delete(&expected_key).await.unwrap();
    TestApp::ok(
        app.confirm(&alice, company, "tax_document.delete", json!({ "id": doc3 }))
            .await,
    );
}

#[tokio::test]
async fn company_isolation_rls_roles_and_agent_permissions() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let alice = app.person("Alice").await;
    let viewer = app.person("Viewer").await;
    let accountant = app.person("Accountant").await;
    let co_a = app.company(&alice).await;
    let co_b = app.company(&alice).await;
    app.grant(co_a, &viewer, Role::Viewer).await;
    app.grant(co_a, &accountant, Role::Accountant).await;

    let doc_a = TestApp::ok(
        app.run(
            &alice,
            co_a,
            "tax_document.upload",
            json!({
                "year": 2025,
                "kind": "w2",
                "filename": "co-a-w2.pdf",
                "content_type": "application/pdf",
                "content_base64": BASE64_STANDARD.encode(pdf_bytes(b"secret-w2")),
            }),
        )
        .await,
    )["tax_document"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Company B cannot see, download, or delete Company A's document.
    let co_b_list = TestApp::ok(
        app.run(&alice, co_b, "tax_document.list", json!({ "year": 2025 }))
            .await,
    );
    assert!(co_b_list["tax_documents"].as_array().unwrap().is_empty());
    assert_eq!(
        code(
            app.run(&alice, co_b, "tax_document.download", json!({ "id": doc_a }))
                .await
        ),
        "not_found"
    );
    assert_eq!(
        code(
            app.preview(&alice, co_b, "tax_document.delete", json!({ "id": doc_a }))
                .await
        ),
        "not_found"
    );

    // Forced RLS hides rows from unscoped SQL.
    let mut unscoped = app.store.begin_unscoped().await.unwrap();
    let count: i64 = sqlx::query("SELECT count(*) AS n FROM tax_documents")
        .fetch_one(&mut *unscoped)
        .await
        .unwrap()
        .get("n");
    assert_eq!(count, 0);

    // Viewer can list & download, cannot upload or delete.
    TestApp::ok(
        app.run(&viewer, co_a, "tax_document.list", json!({ "year": 2025 }))
            .await,
    );
    TestApp::ok(
        app.run(&viewer, co_a, "tax_document.download", json!({ "id": doc_a }))
            .await,
    );
    assert_eq!(
        code(
            app.run(
                &viewer,
                co_a,
                "tax_document.upload",
                json!({
                    "year": 2025,
                    "filename": "v.pdf",
                    "content_type": "application/pdf",
                    "content_base64": BASE64_STANDARD.encode(pdf_bytes(b"v")),
                }),
            )
            .await
        ),
        "forbidden"
    );
    assert_eq!(
        code(
            app.preview(&viewer, co_a, "tax_document.delete", json!({ "id": doc_a }))
                .await
        ),
        "forbidden"
    );

    // Accountant can upload and delete (with confirmation).
    let acct_doc = TestApp::ok(
        app.run(
            &accountant,
            co_a,
            "tax_document.upload",
            json!({
                "year": 2025,
                "filename": "acct.pdf",
                "content_type": "application/pdf",
                "content_base64": BASE64_STANDARD.encode(pdf_bytes(b"acct")),
            }),
        )
        .await,
    )["tax_document"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    TestApp::ok(
        app.confirm(&accountant, co_a, "tax_document.delete", json!({ "id": acct_doc }))
            .await,
    );

    // Read-only agent cannot upload; Prepare agent can upload/list/download via MCP,
    // and cannot delete (person_only).
    let (read_agent, _) = app.agent(co_a, &alice, &[Permission::Read]).await;
    assert_eq!(
        code(
            app.run(
                &read_agent,
                co_a,
                "tax_document.upload",
                json!({
                    "year": 2025,
                    "filename": "ro.pdf",
                    "content_type": "application/pdf",
                    "content_base64": BASE64_STANDARD.encode(pdf_bytes(b"ro")),
                }),
            )
            .await
        ),
        "mutation_not_authorized"
    );

    let (prep_agent, prep_key) = app.agent(co_a, &alice, &[Permission::Read, Permission::Prepare]).await;
    assert_eq!(
        code(
            app.preview(&prep_agent, co_a, "tax_document.delete", json!({ "id": doc_a }))
                .await
        ),
        "person_only"
    );

    let tools = mcp(
        &app,
        &prep_key,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
    )
    .await;
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"tax_document_list"));
    assert!(names.contains(&"tax_document_upload"));
    assert!(names.contains(&"tax_document_download"));
    assert!(!names.contains(&"tax_document_delete"), "delete is person_only");

    let mcp_uploaded = mcp(
        &app,
        &prep_key,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "tax_document_upload",
                "arguments": {
                    "year": 2025,
                    "kind": "form_1099",
                    "filename": "agent-1099.pdf",
                    "content_type": "application/pdf",
                    "content_base64": BASE64_STANDARD.encode(pdf_bytes(b"agent-doc")),
                }
            }
        }),
    )
    .await;
    let agent_doc = &mcp_uploaded["result"]["structuredContent"]["tax_document"];
    assert!(agent_doc["id"].is_string());
    assert!(agent_doc["uploaded_by"].is_null());
}

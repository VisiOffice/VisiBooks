//! Integration tests for Issue #100: inbox token management, the email ingest
//! webhook (`POST /webhooks/books/email_ingest/{token}`), persisted per-message
//! Payvy routing decisions, own-domain filtering, file validation, SEAM(#126) /
//! SEAM(#103) stubs, classification, misrouted-receipt regression fixture,
//! duplicate handling, and envelope header / dropped-attachments persistence.
//!
//! Ports the Rails specs listed in #100 with 100% invented test names, emails
//! (`.example`), invoice numbers, and amounts.

mod common;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use chrono::{TimeZone, Utc};
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use pdf_writer::{Content, Name, Pdf, Rect, Ref, Str};
use serde_json::{Value, json};
use sqlx::Row;
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::email_ingest::{DOCX_CONTENT_TYPE, EMAIL_INGEST_SECRET_HEADER, MAX_EMAIL_INGEST_FILE_BYTES};
use visibooks_domain::permissions::{Permission, Role};
use visibooks_domain::settings::{DEFAULT_INBOX_DOMAIN, parse_inbox_token};
use visibooks_server::Actor;
use visibooks_server::email_ingest::EmailIngestConfig;

const TEST_SECRET: &str = "test-email-ingest-secret-987654";
const TEST_PAYVY_DOMAIN: &str = "in.payvy.example";
const TEST_PAYVY_ADDR: &str = "northwind@in.payvy.example";

fn configure_ingest(app: &mut TestApp) {
    app.state.email_ingest = Some(Arc::new(
        EmailIngestConfig::new(
            TEST_SECRET.as_bytes(),
            vec![
                "visibooks.example".to_owned(),
                "e.visibooks.example".to_owned(),
                "inbox.visibooks.example".to_owned(),
            ],
        )
        .unwrap(),
    ));
    app.state.payvy_inbound_domain = Some(TEST_PAYVY_DOMAIN.to_owned());
}

/// Generates a minimal, valid single-page PDF containing `lines` of text that
/// `lopdf` can extract cleanly on page 1.
fn make_text_pdf(lines: &[&str]) -> Vec<u8> {
    use pdf_writer::Finish;
    let mut pdf = Pdf::new();
    let catalog_id = Ref::new(1);
    let pages_id = Ref::new(2);
    let page_id = Ref::new(3);
    let font_id = Ref::new(4);
    let content_id = Ref::new(5);
    let font_name = Name(b"F1");

    pdf.catalog(catalog_id).pages(pages_id);
    pdf.pages(pages_id).kids([page_id]).count(1);

    let mut page = pdf.page(page_id);
    page.media_box(Rect::new(0.0, 0.0, 612.0, 792.0));
    page.parent(pages_id);
    page.contents(content_id);
    page.resources().fonts().pair(font_name, font_id);
    page.finish();

    pdf.type1_font(font_id).base_font(Name(b"Helvetica"));

    let mut content = Content::new();
    content.begin_text();
    content.set_font(font_name, 12.0);
    content.set_leading(16.0);
    content.next_line(72.0, 720.0);
    for (idx, line) in lines.iter().enumerate() {
        if idx > 0 {
            content.next_line(0.0, -16.0);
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

fn docx_bytes(tag: &[u8]) -> Vec<u8> {
    let mut out = b"PK\x03\x04\x14\x00\x00\x00\x00\x00".to_vec();
    out.extend_from_slice(tag);
    out
}

struct MultipartBuilder {
    boundary: String,
    body: Vec<u8>,
}

impl MultipartBuilder {
    fn new() -> Self {
        Self {
            boundary: "----VisiBooksTestBoundary7f3a91".to_owned(),
            body: Vec::new(),
        }
    }

    fn field(mut self, name: &str, value: &str) -> Self {
        self.body
            .extend_from_slice(format!("--{}\r\n", self.boundary).as_bytes());
        self.body
            .extend_from_slice(format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes());
        self.body.extend_from_slice(value.as_bytes());
        self.body.extend_from_slice(b"\r\n");
        self
    }

    fn file(mut self, filename: &str, content_type: &str, bytes: &[u8]) -> Self {
        self.body
            .extend_from_slice(format!("--{}\r\n", self.boundary).as_bytes());
        self.body.extend_from_slice(
            format!(
                "Content-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: {content_type}\r\n\r\n"
            )
            .as_bytes(),
        );
        self.body.extend_from_slice(bytes);
        self.body.extend_from_slice(b"\r\n");
        self
    }

    fn finish(mut self) -> (String, Vec<u8>) {
        self.body
            .extend_from_slice(format!("--{}--\r\n", self.boundary).as_bytes());
        (format!("multipart/form-data; boundary={}", self.boundary), self.body)
    }
}

async fn post_multipart(
    app: &TestApp,
    token: &str,
    secret: Option<&str>,
    builder: MultipartBuilder,
) -> (StatusCode, Value) {
    let (ct, body) = builder.finish();
    let mut req = Request::post(format!("/webhooks/books/email_ingest/{token}")).header(header::CONTENT_TYPE, ct);
    if let Some(s) = secret {
        req = req.header(EMAIL_INGEST_SECRET_HEADER, s);
    }
    let resp = visibooks_server::router(app.state.clone())
        .oneshot(req.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let parsed: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, parsed)
}

async fn post_form(app: &TestApp, token: &str, secret: Option<&str>, pairs: &[(&str, &str)]) -> (StatusCode, Value) {
    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in pairs {
        ser.append_pair(k, v);
    }
    let encoded = ser.finish();
    let mut req = Request::post(format!("/webhooks/books/email_ingest/{token}"))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    if let Some(s) = secret {
        req = req.header(EMAIL_INGEST_SECRET_HEADER, s);
    }
    let resp = visibooks_server::router(app.state.clone())
        .oneshot(req.body(Body::from(encoded)).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let parsed: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, parsed)
}

async fn create_token(app: &TestApp, admin: &Actor, company: Uuid) -> String {
    let res = TestApp::ok(app.run(admin, company, "inbox_token.rotate", empty()).await);
    let email = res["inbox_email"].as_str().unwrap();
    parse_inbox_token(email, Some(DEFAULT_INBOX_DOMAIN))
        .expect("valid inbox address")
        .to_owned()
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

#[tokio::test]
async fn inbox_token_get_rotate_delete_permissions_audit_and_revocation() {
    let Some(mut app) = TestApp::new().await else { return };
    configure_ingest(&mut app);

    let owner = app.person("Pat Owner").await;
    let admin = app.person("Ada Admin").await;
    let accountant = app.person("Alex Accountant").await;
    let viewer = app.person("Val Viewer").await;
    let stranger = app.person("Sam Stranger").await;
    let company = app.company(&owner).await;
    app.grant(company, &admin, Role::Admin).await;
    app.grant(company, &accountant, Role::Accountant).await;
    app.grant(company, &viewer, Role::Viewer).await;
    let (agent, agent_key) = app
        .agent(
            company,
            &owner,
            &[Permission::Read, Permission::Prepare, Permission::Post],
        )
        .await;

    // Permission checks: admin-only & person-only.
    for cmd in ["inbox_token.get", "inbox_token.rotate", "inbox_token.delete"] {
        assert_eq!(code(app.run(&stranger, company, cmd, empty()).await), "not_found");
        assert_eq!(code(app.run(&viewer, company, cmd, empty()).await), "forbidden");
        assert_eq!(code(app.run(&accountant, company, cmd, empty()).await), "forbidden");
    }
    assert_eq!(
        code(app.run(&agent, company, "inbox_token.get", empty()).await),
        "forbidden"
    );
    assert_eq!(
        code(app.run(&agent, company, "inbox_token.rotate", empty()).await),
        "person_only"
    );
    assert_eq!(
        code(app.run(&agent, company, "inbox_token.delete", empty()).await),
        "person_only"
    );

    // None of inbox_token.* or inbox.ingest appear in MCP tools/list.
    let list = mcp(
        &app,
        &agent_key,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
    )
    .await;
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    for hidden in [
        "inbox_token_get",
        "inbox_token_rotate",
        "inbox_token_delete",
        "inbox_ingest",
    ] {
        assert!(!names.contains(&hidden), "{hidden} must not appear in MCP");
    }

    // Direct call to system-only `inbox.ingest` by a person is refused.
    assert_eq!(
        code(app.run(&owner, company, "inbox.ingest", empty()).await),
        "forbidden"
    );

    // Initially no token; delete returns not_found.
    let initial = TestApp::ok(app.run(&admin, company, "inbox_token.get", empty()).await);
    assert_eq!(initial["has_inbox_token"], false);
    assert_eq!(initial["inbox_email"], Value::Null);
    assert_eq!(
        code(app.run(&admin, company, "inbox_token.delete", empty()).await),
        "not_found"
    );

    // Preview of rotate rolls back without creating a token.
    let preview = TestApp::ok(app.preview(&admin, company, "inbox_token.rotate", empty()).await);
    assert_eq!(preview["preview"], true);
    let preview_tok = parse_inbox_token(preview["inbox_email"].as_str().unwrap(), None).unwrap();
    let (status, _) = post_form(
        &app,
        preview_tok,
        Some(TEST_SECRET),
        &[("route_only", "true"), ("email_from", "vendor@northwind.example")],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // First rotate creates the active token; get returns the same address.
    let first = TestApp::ok(app.run(&admin, company, "inbox_token.rotate", empty()).await);
    assert_eq!(first["has_inbox_token"], true);
    let first_email = first["inbox_email"].as_str().unwrap().to_owned();
    let first_token = parse_inbox_token(&first_email, Some(DEFAULT_INBOX_DOMAIN))
        .unwrap()
        .to_owned();
    let got = TestApp::ok(app.run(&owner, company, "inbox_token.get", empty()).await);
    assert_eq!(got["has_inbox_token"], true);
    assert_eq!(got["inbox_email"], first_email);

    // First token works on the webhook.
    let (status, body) = post_form(
        &app,
        &first_token,
        Some(TEST_SECRET),
        &[("route_only", "true"), ("email_from", "vendor@northwind.example")],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "unexpected response: {body}");
    assert_eq!(body["route"], "visibooks");

    // Second rotate immediately invalidates the first token.
    let second = TestApp::ok(app.run(&owner, company, "inbox_token.rotate", empty()).await);
    let second_email = second["inbox_email"].as_str().unwrap().to_owned();
    let second_token = parse_inbox_token(&second_email, Some(DEFAULT_INBOX_DOMAIN))
        .unwrap()
        .to_owned();
    assert_ne!(second_token, first_token);

    let (old_status, _) = post_form(
        &app,
        &first_token,
        Some(TEST_SECRET),
        &[("route_only", "true"), ("email_from", "vendor@northwind.example")],
    )
    .await;
    assert_eq!(old_status, StatusCode::NOT_FOUND);

    let (new_status, _) = post_form(
        &app,
        &second_token,
        Some(TEST_SECRET),
        &[("route_only", "true"), ("email_from", "vendor@northwind.example")],
    )
    .await;
    assert_eq!(new_status, StatusCode::OK);

    // Delete revokes the active token immediately.
    let deleted = TestApp::ok(app.run(&admin, company, "inbox_token.delete", empty()).await);
    assert_eq!(deleted["has_inbox_token"], false);
    assert_eq!(deleted["inbox_email"], Value::Null);
    assert_eq!(deleted["deleted"], true);

    let after_del = TestApp::ok(app.run(&admin, company, "inbox_token.get", empty()).await);
    assert_eq!(after_del["has_inbox_token"], false);
    assert_eq!(after_del["inbox_email"], Value::Null);

    let (revoked_status, _) = post_form(
        &app,
        &second_token,
        Some(TEST_SECRET),
        &[("route_only", "true"), ("email_from", "vendor@northwind.example")],
    )
    .await;
    assert_eq!(revoked_status, StatusCode::NOT_FOUND);
    assert_eq!(
        code(app.run(&admin, company, "inbox_token.delete", empty()).await),
        "not_found"
    );

    // Audit events must NEVER leak raw tokens or full inbox email addresses.
    let evs = TestApp::ok(app.run(&owner, company, "event.list", empty()).await);
    let raw_events = evs.to_string();
    for secret_str in [&first_token, &second_token, &first_email, &second_email] {
        assert!(!raw_events.contains(secret_str), "event log leaked {secret_str}");
    }
    let kinds: Vec<&str> = evs["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert!(kinds.contains(&"inbox_token.created"), "{kinds:?}");
    assert!(kinds.contains(&"inbox_token.rotated"), "{kinds:?}");
    assert!(kinds.contains(&"inbox_token.deleted"), "{kinds:?}");
}

#[tokio::test]
async fn webhook_disabled_when_secret_unset_auth_and_digest_reply_seam() {
    let Some(mut app) = TestApp::new().await else { return };
    let owner = app.person("Pat Owner").await;
    let company = app.company(&owner).await;
    let token = create_token(&app, &owner, company).await;

    // 1. Disabled when server secret is unset -> 503.
    let (status, _) = post_form(&app, &token, Some(TEST_SECRET), &[("route_only", "true")]).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

    // Enable webhook.
    configure_ingest(&mut app);

    // 2. Missing secret -> 401; wrong secret -> 401.
    let (status, _) = post_form(&app, &token, None, &[("route_only", "true")]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = post_form(&app, &token, Some("wrong-secret"), &[("route_only", "true")]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // 3. Step 2 SEAM(#126) digest reply token shape:
    //    - With an attachment -> 422 so the worker falls back to sending the body.
    //    - Body-only (before #126 lands) -> 404 (unknown token).
    //    - Settings-link token shape -> 404.
    let (status, body) = post_multipart(
        &app,
        "dr_abc123456789",
        Some(TEST_SECRET),
        MultipartBuilder::new()
            .field("email_from", "owner@northwind.example")
            .field("email_subject", "Re: Your daily books")
            .file("logo.png", "image/png", &png_bytes(b"sig")),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"], "Digest replies are read from the body");

    let (status, body) = post_form(
        &app,
        "dr_abc123456789",
        Some(TEST_SECRET),
        &[
            ("email_from", "owner@northwind.example"),
            ("text_body", "1 is merchant fees"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"], "Unknown inbox token");

    let (status, _) = post_form(
        &app,
        "digest_settings_abc123456789",
        Some(TEST_SECRET),
        &[("email_from", "owner@northwind.example"), ("text_body", "1 ignore")],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // 4. Step 3 unknown inbox token -> 404.
    let (status, body) = post_form(&app, "nonexistent-token-999", Some(TEST_SECRET), &[]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"], "Unknown inbox token");
}

#[tokio::test]
async fn payvy_routing_preflight_single_decision_per_message_ownership_change_and_rls() {
    let Some(mut app) = TestApp::new().await else { return };
    configure_ingest(&mut app);

    let owner = app.person("Pat Owner").await;
    let company_a = app.company(&owner).await;
    let company_b = app.company(&owner).await;
    let token_a = create_token(&app, &owner, company_a).await;
    let token_b = create_token(&app, &owner, company_b).await;

    // Create two vendors in Company A: one Payvy-owned, one starting VisiBooks-owned.
    let payvy_vendor = TestApp::ok(
        app.run(
            &owner,
            company_a,
            "contact.create",
            json!({
                "name": "Metro Dumpster LLC",
                "contact_type": "vendor",
                "email": "billing@metrodumpster.example"
            }),
        )
        .await,
    );
    let payvy_vendor_id = Uuid::parse_str(payvy_vendor["contact"]["id"].as_str().unwrap()).unwrap();

    // Also attach a learned sender address to prove routing uses `sender_resolution::resolve`.
    TestApp::ok(
        app.run(
            &owner,
            company_a,
            "contact.learn_sender_address",
            json!({ "contact_id": payvy_vendor_id, "address": "dispatch@metrodumpster.example" }),
        )
        .await,
    );

    // Switch Metro Dumpster to Payvy.
    TestApp::ok(
        app.confirm(
            &owner,
            company_a,
            "contact.set_ap_ownership",
            json!({
                "id": payvy_vendor_id,
                "ap_owner": "payvy",
                "payvy_inbound_address": TEST_PAYVY_ADDR
            }),
        )
        .await,
    );

    let harbor_vendor = TestApp::ok(
        app.run(
            &owner,
            company_a,
            "contact.create",
            json!({
                "name": "Harbor Hauling LLC",
                "contact_type": "vendor",
                "email": "ap@harborhauling.example"
            }),
        )
        .await,
    );
    let harbor_vendor_id = Uuid::parse_str(harbor_vendor["contact"]["id"].as_str().unwrap()).unwrap();

    // Add a manual forwarder address that must NEVER route to Payvy.
    TestApp::ok(
        app.run(
            &owner,
            company_a,
            "sender_forwarder.add",
            json!({ "address": "orders@northwind.example", "note": "Shared dispatch mailbox" }),
        )
        .await,
    );

    // 1. Payvy-owned vendor preflight via primary email and learned sender address -> 200 { route: "payvy", forward_to }.
    let hdr_payvy = json!({ "message_id": "<payvy-1@metrodumpster.example>" }).to_string();
    let (status, body) = post_form(
        &app,
        &token_a,
        Some(TEST_SECRET),
        &[
            ("route_only", "true"),
            ("email_from", "Metro Billing <billing@metrodumpster.example>"),
            ("email_headers", &hdr_payvy),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "unexpected response: {body}");
    assert_eq!(body, json!({ "route": "payvy", "forward_to": TEST_PAYVY_ADDR }));

    // Learned sender address resolves to the same Payvy vendor.
    let hdr_learned = json!({ "message_id": "<payvy-learned@metrodumpster.example>" }).to_string();
    let (status, body) = post_form(
        &app,
        &token_a,
        Some(TEST_SECRET),
        &[
            ("route_only", "true"),
            ("email_from", "dispatch@metrodumpster.example"),
            ("email_headers", &hdr_learned),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "unexpected response: {body}");
    assert_eq!(body, json!({ "route": "payvy", "forward_to": TEST_PAYVY_ADDR }));

    // Non-route_only upload for Payvy vendor -> 409 { route: "payvy", forward_to }, zero documents created.
    let (status, body) = post_multipart(
        &app,
        &token_a,
        Some(TEST_SECRET),
        MultipartBuilder::new()
            .field("email_from", "billing@metrodumpster.example")
            .field("email_subject", "Invoice #9001")
            .field("email_headers", &hdr_payvy)
            .file("invoice.pdf", "application/pdf", &make_text_pdf(&["Invoice #9001"])),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body, json!({ "route": "payvy", "forward_to": TEST_PAYVY_ADDR }));

    let handoffs = TestApp::ok(app.run(&owner, company_a, "receipt.list_handoffs", empty()).await);
    assert_eq!(handoffs["handoffs"].as_array().unwrap().len(), 0);
    let receipts = TestApp::ok(app.run(&owner, company_a, "receipt.list", empty()).await);
    assert_eq!(receipts["receipt_documents"].as_array().unwrap().len(), 0);

    // 2. Unrelated sender and forwarder get `{ route: "visibooks" }`.
    let (status, body) = post_form(
        &app,
        &token_a,
        Some(TEST_SECRET),
        &[("route_only", "true"), ("email_from", "unrelated@other.example")],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "unexpected response: {body}");
    assert_eq!(body, json!({ "route": "visibooks" }));

    let (status, body) = post_form(
        &app,
        &token_a,
        Some(TEST_SECRET),
        &[("route_only", "true"), ("email_from", "orders@northwind.example")],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "unexpected response: {body}");
    assert_eq!(body, json!({ "route": "visibooks" }));

    // 3. Multi-attachment race protection (Don't carry over):
    //    Attachment 1 arrives while Harbor Hauling is VisiBooks-owned -> accepted locally,
    //    persisting ONE routing decision (`visibooks`) for `<race-1@harborhauling.example>`.
    let race_hdr = json!({ "message_id": "<race-1@harborhauling.example>" }).to_string();
    let (status, body) = post_multipart(
        &app,
        &token_a,
        Some(TEST_SECRET),
        MultipartBuilder::new()
            .field("email_from", "ap@harborhauling.example")
            .field("email_subject", "Receipt for hauling #1")
            .field("email_headers", &race_hdr)
            .file("att1.png", "image/png", &png_bytes(b"att-1")),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(body["kind"], "receipt");

    // Second attachment BEFORE any ownership switch reuses the stored `visibooks` decision cleanly.
    let (status, body) = post_multipart(
        &app,
        &token_a,
        Some(TEST_SECRET),
        MultipartBuilder::new()
            .field("email_from", "ap@harborhauling.example")
            .field("email_subject", "Receipt for hauling #1")
            .field("email_headers", &race_hdr)
            .file("att2.png", "image/png", &png_bytes(b"att-2")),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(body["kind"], "receipt");

    // Now switch Harbor Hauling to Payvy!
    app.set_now(app.now() + chrono::Duration::seconds(2));
    TestApp::ok(
        app.confirm(
            &owner,
            company_a,
            "contact.set_ap_ownership",
            json!({ "id": harbor_vendor_id, "ap_owner": "payvy" }),
        )
        .await,
    );

    // Attachment 3 (same message_id) sees ownership changed AFTER the decision ->
    // returns 409 with the STORED route (`visibooks`, NO `forward_to`), preventing the
    // email from being split/forwarded to Payvy AND refusing new local ingestion!
    let (status, body) = post_multipart(
        &app,
        &token_a,
        Some(TEST_SECRET),
        MultipartBuilder::new()
            .field("email_from", "ap@harborhauling.example")
            .field("email_subject", "Receipt for hauling #1")
            .field("email_headers", &race_hdr)
            .file("att3.png", "image/png", &png_bytes(b"att-3")),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["route"], "visibooks");
    assert!(body.get("forward_to").is_none());

    // Only the original 2 attachments exist; att3 was not ingested.
    let receipts = TestApp::ok(app.run(&owner, company_a, "receipt.list", empty()).await);
    assert_eq!(receipts["receipt_documents"].as_array().unwrap().len(), 2);

    // Meanwhile a NEW message_id from Harbor Hauling routes to Payvy.
    let new_msg_hdr = json!({ "message_id": "<after-switch@harborhauling.example>" }).to_string();
    let (status, body) = post_form(
        &app,
        &token_a,
        Some(TEST_SECRET),
        &[
            ("route_only", "true"),
            ("email_from", "ap@harborhauling.example"),
            ("email_headers", &new_msg_hdr),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "unexpected response: {body}");
    assert_eq!(body, json!({ "route": "payvy", "forward_to": TEST_PAYVY_ADDR }));

    // 4. Ownership rollback AFTER a Payvy decision (`payvy -> visibooks`) ->
    //    returns 409 with stored `payvy` route + `forward_to`, never falling back locally!
    app.set_now(app.now() + chrono::Duration::seconds(2));
    TestApp::ok(
        app.confirm(
            &owner,
            company_a,
            "contact.set_ap_ownership",
            json!({ "id": harbor_vendor_id, "ap_owner": "visibooks" }),
        )
        .await,
    );
    let (status, body) = post_multipart(
        &app,
        &token_a,
        Some(TEST_SECRET),
        MultipartBuilder::new()
            .field("email_from", "ap@harborhauling.example")
            .field("email_subject", "Invoice #44")
            .field("email_headers", &new_msg_hdr)
            .file("inv.pdf", "application/pdf", &make_text_pdf(&["Invoice #44"])),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["route"], "payvy");
    assert_eq!(body["forward_to"], TEST_PAYVY_ADDR);

    // 5. Missing payvy_inbound_address -> 503, never falls back to local intake, never persists route!
    {
        let mut tx = app.store.begin(company_a).await.unwrap();
        sqlx::query("UPDATE company_settings SET payvy_inbound_address = NULL WHERE company_id = $1")
            .bind(company_a)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    let missing_addr_hdr = json!({ "message_id": "<missing-addr@metrodumpster.example>" }).to_string();
    let (status, body) = post_form(
        &app,
        &token_a,
        Some(TEST_SECRET),
        &[
            ("route_only", "true"),
            ("email_from", "billing@metrodumpster.example"),
            ("email_headers", &missing_addr_hdr),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"], "Payvy inbound address is missing");

    let (status, _) = post_multipart(
        &app,
        &token_a,
        Some(TEST_SECRET),
        MultipartBuilder::new()
            .field("email_from", "billing@metrodumpster.example")
            .field("email_headers", &missing_addr_hdr)
            .file("inv.pdf", "application/pdf", &make_text_pdf(&["Invoice #99"])),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

    // Confirm no route row was persisted for `<missing-addr@metrodumpster.example>`.
    {
        let mut tx = app.store.begin(company_a).await.unwrap();
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM email_ingest_routes WHERE message_id = $1")
            .bind("<missing-addr@metrodumpster.example>")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        assert_eq!(count, 0);
        tx.rollback().await.unwrap();
    }

    // Restore payvy_inbound_address and verify real concurrent requests with same message_id
    // serialize cleanly to ONE row in `email_ingest_routes`.
    {
        let mut tx = app.store.begin(company_a).await.unwrap();
        sqlx::query("UPDATE company_settings SET payvy_inbound_address = $2 WHERE company_id = $1")
            .bind(company_a)
            .bind(TEST_PAYVY_ADDR)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    let conc_hdr = json!({ "message_id": "<concurrent-1@metrodumpster.example>" }).to_string();
    let conc_pairs = [
        ("route_only", "true"),
        ("email_from", "billing@metrodumpster.example"),
        ("email_headers", conc_hdr.as_str()),
    ];
    let (r1, r2) = tokio::join!(
        post_form(&app, &token_a, Some(TEST_SECRET), &conc_pairs),
        post_form(&app, &token_a, Some(TEST_SECRET), &conc_pairs),
    );
    assert_eq!(r1.0, StatusCode::OK);
    assert_eq!(r2.0, StatusCode::OK);
    assert_eq!(r1.1["route"], "payvy");
    assert_eq!(r2.1["route"], "payvy");

    // 6. Cross-company RLS isolation: same message_id in Company B gets its own independent `visibooks` route!
    let (status, body) = post_form(
        &app,
        &token_b,
        Some(TEST_SECRET),
        &[
            ("route_only", "true"),
            ("email_from", "billing@metrodumpster.example"),
            ("email_headers", &conc_hdr),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "unexpected response: {body}");
    assert_eq!(body, json!({ "route": "visibooks" }));

    // Unscoped sees zero rows in `email_ingest_routes`.
    let mut unscoped = app.store.begin_unscoped().await.unwrap();
    let visible: i64 = sqlx::query("SELECT count(*) AS n FROM email_ingest_routes")
        .fetch_one(&mut *unscoped)
        .await
        .unwrap()
        .get("n");
    assert_eq!(visible, 0);
    unscoped.rollback().await.unwrap();
}

#[tokio::test]
async fn own_sending_domain_ignored_file_validation_and_seam_103_stubs() {
    let Some(mut app) = TestApp::new().await else { return };
    configure_ingest(&mut app);

    let owner = app.person("Pat Owner").await;
    let company = app.company(&owner).await;
    let token = create_token(&app, &owner, company).await;

    // 1. Step 5: messages from VisiBooks' configured own sending domains are ignored.
    for own_from in [
        "Northwind via VisiBooks <noreply@visibooks.example>",
        "alerts@E.VISIBOOKS.EXAMPLE",
        "receipts+abc@inbox.visibooks.example",
    ] {
        let (status, body) = post_multipart(
            &app,
            &token,
            Some(TEST_SECRET),
            MultipartBuilder::new()
                .field("email_from", own_from)
                .field("email_subject", "Which vendor sent this?")
                .field("text_body", "Reply with the vendor name"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "from={own_from}");
        assert_eq!(body, json!({ "status": "ignored", "reason": "own_message" }));
    }

    // 2. Step 8 validation: unsupported file type, spoofed magic bytes, empty file, >20 MB.
    let (status, body) = post_multipart(
        &app,
        &token,
        Some(TEST_SECRET),
        MultipartBuilder::new()
            .field("email_from", "vendor@northwind.example")
            .field("email_subject", "Notes")
            .file("notes.txt", "text/plain", b"not a pdf"),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body["error"].as_str().unwrap().contains("File type not allowed"));

    let (status, body) = post_multipart(
        &app,
        &token,
        Some(TEST_SECRET),
        MultipartBuilder::new()
            .field("email_from", "vendor@northwind.example")
            .file("spoof.pdf", "application/pdf", &png_bytes(b"actually png")),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"], "File type not allowed");

    let (status, body) = post_multipart(
        &app,
        &token,
        Some(TEST_SECRET),
        MultipartBuilder::new()
            .field("email_from", "vendor@northwind.example")
            .file("empty.pdf", "application/pdf", b""),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"], "File is required");

    let mut oversized = vec![0u8; MAX_EMAIL_INGEST_FILE_BYTES + 1];
    oversized[..5].copy_from_slice(b"%PDF-");
    let (status, body) = post_multipart(
        &app,
        &token,
        Some(TEST_SECRET),
        MultipartBuilder::new()
            .field("email_from", "vendor@northwind.example")
            .file("huge.pdf", "application/pdf", &oversized),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"], "File must be under 20 MB");

    // 3. An unreadable `.docx` returns 422 "Could not read the Word document" (#103).
    let (status, body) = post_multipart(
        &app,
        &token,
        Some(TEST_SECRET),
        MultipartBuilder::new()
            .field("email_from", "vendor@northwind.example")
            .field("email_subject", "Invoice attached")
            .file("invoice.docx", DOCX_CONTENT_TYPE, &docx_bytes(b"word-payload")),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"], "Could not read the Word document");

    // 4. A body-only message is rendered to a PDF receipt document (#103).
    let (status, body) = post_form(
        &app,
        &token,
        Some(TEST_SECRET),
        &[
            ("email_from", "receipts@hardware.example"),
            ("email_subject", "Your Hardware Supply receipt"),
            (
                "html_body",
                "<html><body><h1>Receipt</h1><p>Total $42.50</p></body></html>",
            ),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["kind"], "receipt");
    assert_eq!(body["generated_from"], "email_body");

    // Missing both file and body -> 422 "Missing file or email body".
    let (status, body) = post_form(&app, &token, Some(TEST_SECRET), &[("filename", "test.pdf")]).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"], "Missing file or email body");
}

#[tokio::test]
async fn classification_receipts_bill_handoffs_duplicates_headers_and_misrouted_receipt_fixture() {
    let Some(mut app) = TestApp::new().await else { return };
    configure_ingest(&mut app);

    let owner = app.person("Pat Owner").await;
    let company = app.company(&owner).await;
    let token = create_token(&app, &owner, company).await;
    let received_at = Utc.with_ymd_and_hms(2026, 3, 15, 14, 30, 0).unwrap();
    let received_iso = received_at.to_rfc3339();

    // 1. Standard invoice PDF -> bill hand-off (202, kind: "bill"), with header whitelisting,
    //    truncation, and dropped_attachments recorded.
    let inv_pdf = make_text_pdf(&["Northwind Supply", "Invoice #4821", "Amount Due $215.00"]);
    let raw_headers = json!({
        "message_id": "<inv-4821@northwind.example>",
        "in_reply_to": "<thread-1@northwind.example>",
        "references": "r".repeat(1500),
        "forwarded_for": ["ap@northwind.example", "ops@cedar.example"],
        "header_from": "Billing <billing@northwind.example>",
        "arc_authentication_results": "i=1; dkim=pass",
        "secret_header": "must-not-be-stored",
    })
    .to_string();
    let dropped = json!([
        { "filename": "archive.zip", "content_type": "application/zip", "size": 4096, "ignored": true }
    ])
    .to_string();

    let (status, body) = post_multipart(
        &app,
        &token,
        Some(TEST_SECRET),
        MultipartBuilder::new()
            .field("filename", "invoice.pdf")
            .field("email_from", "vendor@northwind.example")
            .field("email_subject", "Invoice #4821")
            .field("email_received_at", &received_iso)
            .field("email_headers", &raw_headers)
            .field("dropped_attachments", &dropped)
            .file("invoice.pdf", "application/pdf", &inv_pdf),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(body["status"], "accepted");
    assert_eq!(body["kind"], "bill");
    let first_bill_id = body["id"].as_str().unwrap().to_owned();

    // Verify persisted bill hand-off row and blob.
    let handoffs = TestApp::ok(app.run(&owner, company, "receipt.list_handoffs", empty()).await);
    let h_arr = handoffs["handoffs"].as_array().unwrap();
    assert_eq!(h_arr.len(), 1);
    assert_eq!(h_arr[0]["id"], first_bill_id);
    assert_eq!(h_arr[0]["receipt_document_id"], Value::Null);
    assert_eq!(h_arr[0]["destination"], "payvy");
    assert_eq!(h_arr[0]["status"], "pending");
    assert_eq!(h_arr[0]["source_type"], "email");
    assert_eq!(h_arr[0]["document_type"], "bill");
    assert_eq!(h_arr[0]["generated_from"], "attachment");
    assert_eq!(h_arr[0]["email_from"], "vendor@northwind.example");
    assert_eq!(h_arr[0]["email_subject"], "Invoice #4821");
    assert!(h_arr[0]["email_headers"].get("secret_header").is_none());
    assert_eq!(h_arr[0]["email_headers"]["references"].as_str().unwrap().len(), 1000);
    assert_eq!(
        h_arr[0]["email_headers"]["forwarded_for"],
        json!(["ap@northwind.example", "ops@cedar.example"])
    );
    assert_eq!(
        h_arr[0]["dropped_attachments"],
        json!([{ "filename": "archive.zip", "content_type": "application/zip", "size": 4096 }])
    );

    // Duplicate SHA-256 on bill hand-off -> 200 { duplicate: true }, no second record.
    let (status, dup_body) = post_multipart(
        &app,
        &token,
        Some(TEST_SECRET),
        MultipartBuilder::new()
            .field("filename", "invoice.pdf")
            .field("email_from", "vendor@northwind.example")
            .field("email_subject", "Invoice #4821")
            .file("invoice.pdf", "application/pdf", &inv_pdf),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "unexpected response: {body}");
    assert_eq!(dup_body["id"], first_bill_id);
    assert_eq!(dup_body["kind"], "bill");
    assert_eq!(dup_body["duplicate"], true);
    let handoffs = TestApp::ok(app.run(&owner, company, "receipt.list_handoffs", empty()).await);
    assert_eq!(handoffs["handoffs"].as_array().unwrap().len(), 1);

    // 2. `Inv_` filename routes to bill hand-off.
    let inv_abbrev_pdf = make_text_pdf(&["Metro Containers", "Monthly service"]);
    let (status, body) = post_multipart(
        &app,
        &token,
        Some(TEST_SECRET),
        MultipartBuilder::new()
            .field("filename", "Inv_260301_from_Metro_Containers.pdf")
            .field("email_from", "billing@metrocontainers.example")
            .field("email_subject", "Document attached")
            .file(
                "Inv_260301_from_Metro_Containers.pdf",
                "application/pdf",
                &inv_abbrev_pdf,
            ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(body["kind"], "bill");

    // 3. Ambiguous PDF whose first page text looks like an invoice -> bill hand-off.
    let ambiguous_bill_pdf = make_text_pdf(&[
        "Invoice",
        "Bill To: Cedar Retail",
        "Invoice # 260410",
        "Due Date 2026-04-25",
        "Terms Net 15",
    ]);
    let (status, body) = post_multipart(
        &app,
        &token,
        Some(TEST_SECRET),
        MultipartBuilder::new()
            .field("filename", "document.pdf")
            .field("email_from", "desk@cedarsupply.example")
            .field("email_subject", "Document attached")
            .file("document.pdf", "application/pdf", &ambiguous_bill_pdf),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(body["kind"], "bill");

    // 4. Forwarder `orders@northwind.example` with invoice subject must NOT tip to receipt -> bill hand-off.
    let forwarded_inv_pdf = make_text_pdf(&["Northwind Hauling", "Container delivery"]);
    let (status, body) = post_multipart(
        &app,
        &token,
        Some(TEST_SECRET),
        MultipartBuilder::new()
            .field("filename", "104200-101.pdf")
            .field("email_from", "Orders <orders@northwind.example>")
            .field("email_subject", "Fwd: Northwind invoice")
            .file("104200-101.pdf", "application/pdf", &forwarded_inv_pdf),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(body["kind"], "bill");

    // Still ZERO receipt documents so far.
    let receipts = TestApp::ok(app.run(&owner, company, "receipt.list", empty()).await);
    assert_eq!(receipts["receipt_documents"].as_array().unwrap().len(), 0);

    // 5. MISROUTED-RECEIPT FIXTURE: PDF emailed from "Invoices Desk <invoices@northwind.example>"
    //    whose first page contains "Thank you for your purchase!" and "card ending 1234" ->
    //    MUST land as a receipt document (NOT bill hand-off)!
    let misrouted_receipt_pdf = make_text_pdf(&[
        "Thank you for your purchase!",
        "Paid with card ending 1234",
        "Total $48.20",
    ]);
    let (status, body) = post_multipart(
        &app,
        &token,
        Some(TEST_SECRET),
        MultipartBuilder::new()
            .field("filename", "document.pdf")
            .field("email_from", "Invoices Desk <invoices@northwind.example>")
            .field("email_subject", "Forwarded document")
            .field("email_received_at", &received_iso)
            .field("email_headers", &raw_headers)
            .field("dropped_attachments", &dropped)
            .file("document.pdf", "application/pdf", &misrouted_receipt_pdf),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(body["kind"], "receipt");
    let misrouted_id = Uuid::parse_str(body["id"].as_str().unwrap()).unwrap();

    let detail = TestApp::ok(
        app.run(&owner, company, "receipt.get", json!({ "id": misrouted_id }))
            .await,
    );
    let doc = &detail["receipt_document"];
    assert_eq!(doc["source_type"], "email");
    assert_eq!(doc["status"], "received");
    assert_eq!(doc["document_type"], "receipt");
    assert_eq!(doc["generated_from"], "attachment");
    assert_eq!(doc["email_from"], "Invoices Desk <invoices@northwind.example>");
    assert_eq!(doc["email_subject"], "Forwarded document");
    let signals = doc["classification_signals"]["signals"].as_array().unwrap();
    assert!(signals.iter().any(|s| s == "content:thank_you"), "{signals:?}");
    assert!(signals.iter().any(|s| s == "content:card_last4"), "{signals:?}");
    assert!(!signals.iter().any(|s| s == "keyword:invoice"), "{signals:?}");
    assert!(doc["email_headers"].get("secret_header").is_none());
    assert_eq!(doc["email_headers"]["references"].as_str().unwrap().len(), 1000);
    assert_eq!(
        doc["dropped_attachments"],
        json!([{ "filename": "archive.zip", "content_type": "application/zip", "size": 4096 }])
    );

    // Confirm the stored blob is retrievable via the signed download URL.
    let download_url = detail["document_url"].as_str().unwrap();
    let dl_resp = visibooks_server::router(app.state.clone())
        .oneshot(Request::get(download_url).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(dl_resp.status(), StatusCode::OK);
    let dl_bytes = dl_resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(dl_bytes.as_ref(), misrouted_receipt_pdf.as_slice());

    // 6. Receipt-like image attachment -> receipt document, and duplicate SHA-256 -> 200 duplicate: true.
    let img = png_bytes(b"coffee-shop-receipt-image");
    let (status, body) = post_multipart(
        &app,
        &token,
        Some(TEST_SECRET),
        MultipartBuilder::new()
            .field("filename", "receipt.png")
            .field("email_from", "pos@cornercafe.example")
            .field("email_subject", "Receipt from Corner Cafe")
            .file("receipt.png", "image/png", &img),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(body["kind"], "receipt");
    let img_receipt_id = body["id"].as_str().unwrap().to_owned();

    let (status, dup) = post_multipart(
        &app,
        &token,
        Some(TEST_SECRET),
        MultipartBuilder::new()
            .field("filename", "receipt-copy.png")
            .field("email_from", "pos@cornercafe.example")
            .field("email_subject", "Receipt from Corner Cafe")
            .file("receipt-copy.png", "image/png", &img),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "unexpected response: {body}");
    assert_eq!(dup["id"], img_receipt_id);
    assert_eq!(dup["kind"], "receipt");
    assert_eq!(dup["duplicate"], true);

    // 7. Neutral PDF with no bill/receipt cues -> receipt document with document_type: "unknown".
    let unknown_pdf = make_text_pdf(&["Site visit notes from Tuesday afternoon"]);
    let (status, body) = post_multipart(
        &app,
        &token,
        Some(TEST_SECRET),
        MultipartBuilder::new()
            .field("filename", "scan.pdf")
            .field("email_from", "field@northwind.example")
            .field("email_subject", "Attached scan")
            .file("scan.pdf", "application/pdf", &unknown_pdf),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(body["kind"], "receipt");
    let unknown_id = Uuid::parse_str(body["id"].as_str().unwrap()).unwrap();
    let unknown_detail = TestApp::ok(
        app.run(&owner, company, "receipt.get", json!({ "id": unknown_id }))
            .await,
    );
    assert_eq!(unknown_detail["receipt_document"]["document_type"], "unknown");
    assert_eq!(unknown_detail["receipt_document"]["status"], "received");

    // Final counts: 4 bill hand-offs, 3 receipt documents (no duplicates created).
    let final_handoffs = TestApp::ok(app.run(&owner, company, "receipt.list_handoffs", empty()).await);
    assert_eq!(final_handoffs["handoffs"].as_array().unwrap().len(), 4);
    let final_receipts = TestApp::ok(app.run(&owner, company, "receipt.list", empty()).await);
    assert_eq!(final_receipts["receipt_documents"].as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn json_payload_seam_stubs_and_contact_merge_route_reassignment() {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;

    let Some(mut app) = TestApp::new().await else { return };
    configure_ingest(&mut app);

    // Direct rendering adapter (#103) and digest-reply token (#126) checks.
    assert!(visibooks_server::inbox_render::docx_document(&docx_bytes(b"x"), None, None, None, None).is_none());
    let rendered =
        visibooks_server::inbox_render::email_body_document(Some("<p>Receipt</p>"), Some("Receipt"), None, None, None)
            .expect("email body renders");
    assert_eq!(rendered.generated_from, "email_body");
    assert!(rendered.pdf.starts_with(b"%PDF-"));
    assert_eq!(rendered.source_text, "Receipt");
    assert!(
        !visibooks_server::digest_reply::has_reply_token(&app.state, "dr_abc123456789")
            .await
            .unwrap()
    );

    let owner = app.person("Pat Owner").await;
    let company = app.company(&owner).await;
    let token = create_token(&app, &owner, company).await;

    let vendor_a = TestApp::ok(
        app.run(
            &owner,
            company,
            "contact.create",
            json!({
                "name": "Pine Creek Supply LLC",
                "contact_type": "vendor",
                "email": "ap@pinecreek.example"
            }),
        )
        .await,
    );
    let vendor_a_id = Uuid::parse_str(vendor_a["contact"]["id"].as_str().unwrap()).unwrap();

    let vendor_b = TestApp::ok(
        app.run(
            &owner,
            company,
            "contact.create",
            json!({
                "name": "Pine Creek Supply (Dup)",
                "contact_type": "vendor",
                "email": "billing@pinecreek.example"
            }),
        )
        .await,
    );
    let vendor_b_id = Uuid::parse_str(vendor_b["contact"]["id"].as_str().unwrap()).unwrap();

    // JSON webhook request with base64 attachment creates a route row referencing vendor_b_id
    // and ingests the receipt.
    let img = png_bytes(b"json-receipt-payload");
    let req = Request::post(format!("/webhooks/books/email_ingest/{token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .header(EMAIL_INGEST_SECRET_HEADER, TEST_SECRET)
        .body(Body::from(
            json!({
                "email_from": "billing@pinecreek.example",
                "email_subject": "Receipt #301",
                "email_headers": { "message_id": "<json-msg-1@pinecreek.example>" },
                "file": {
                    "filename": "receipt.png",
                    "content_type": "image/png",
                    "content_base64": BASE64_STANDARD.encode(&img)
                }
            })
            .to_string(),
        ))
        .unwrap();
    let resp = visibooks_server::router(app.state.clone()).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let body: Value = serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body["kind"], "receipt");

    // Merging vendor_b into vendor_a reassigns `email_ingest_routes.contact_id` cleanly.
    TestApp::ok(
        app.confirm(
            &owner,
            company,
            "contact.merge",
            json!({
                "survivor_contact_id": vendor_a_id,
                "merged_contact_id": vendor_b_id
            }),
        )
        .await,
    );

    let mut tx = app.store.begin(company).await.unwrap();
    let routed_contact: Option<Uuid> =
        sqlx::query_scalar("SELECT contact_id FROM email_ingest_routes WHERE message_id = $1")
            .bind("<json-msg-1@pinecreek.example>")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    assert_eq!(routed_contact, Some(vendor_a_id));
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn image_classified_as_bill_is_handed_off_as_pdf() {
    let Some(mut app) = TestApp::new().await else { return };
    configure_ingest(&mut app);
    let owner = app.person("Pat Owner").await;
    let company = app.company(&owner).await;
    let token = create_token(&app, &owner, company).await;

    let img = image::RgbImage::from_pixel(40, 30, image::Rgb([200, 200, 200]));
    let mut png = Vec::new();
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .unwrap();

    let (status, body) = post_multipart(
        &app,
        &token,
        Some(TEST_SECRET),
        MultipartBuilder::new()
            .field("email_from", "billing@northwind.example")
            .field("email_subject", "Invoice 3301 due net 30")
            .file("invoice-3301.png", "image/png", &png),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["kind"], "bill");

    let handoffs = TestApp::ok(app.run(&owner, company, "receipt.list_handoffs", empty()).await);
    let h = &handoffs["handoffs"].as_array().unwrap()[0];
    assert_eq!(h["content_type"], "application/pdf", "{h}");
    assert!(h["filename"].as_str().unwrap().ends_with(".pdf"), "{h}");
}

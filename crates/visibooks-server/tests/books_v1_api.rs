//! Integration tests for the public v1 HTTP API (`/api/v1/books/...`, Issue #84):
//! - Ported from Rails `spec/requests/api/v1/books/invoices_spec.rb` and
//!   `spec/requests/api/v1/books/contacts_upsert_by_external_spec.rb` (with all
//!   company/contact/invoice names, emails, and amounts invented).
//! - Covers API-key-only auth, `BOOKS_NOT_SETUP` (412), `AGENTS_PAUSED` (423),
//!   scopes (`read`/write/`read_only`), editor role enforcement, `Idempotency-Key`
//!   caching/mismatch/5xx/concurrency, cursor pagination (`limit` default 25 max
//!   100, `after`, `has_more`, `next_cursor`, ordered by id), contacts CRUD &
//!   natural-key upsert, invoices & lines CRUD/post/void, payments CRUD/apply/
//!   void/`RecordWithSplit` through clearing, and read-only catalog endpoints.

mod common;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use chrono::Duration;
use common::TestApp;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::Row;
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::payvy::PayvyReceiptKind;
use visibooks_domain::permissions::{Permission, Role};
use visibooks_server::Actor;
use visibooks_store::payvy::{self as payvy_store, ClaimOutcome};

struct Fixture {
    app: TestApp,
    owner: Actor,
    company: Uuid,
    key: String,
    key_id: Uuid,
    ar_id: Uuid,
    revenue_id: Uuid,
    clearing_id: Uuid,
    fee_account_id: Uuid,
    bank_id: Uuid,
}

async fn setup() -> Option<Fixture> {
    let app = TestApp::new().await?;
    let owner = app.person("Morgan Owner").await;
    let company = app.company(&owner).await;
    app.open_books(&owner, company, "2026-01-01").await;

    let ar = TestApp::ok(
        app.run(
            &owner,
            company,
            "account.create",
            json!({
                "number": "1200",
                "name": "Accounts Receivable",
                "account_type": "asset",
                "sub_type": "accounts_receivable"
            }),
        )
        .await,
    );
    let ar_id = Uuid::parse_str(ar["account"]["id"].as_str().unwrap()).unwrap();

    let revenue = TestApp::ok(
        app.run(
            &owner,
            company,
            "account.create",
            json!({
                "number": "4000",
                "name": "Service Revenue",
                "account_type": "revenue",
                "sub_type": "income"
            }),
        )
        .await,
    );
    let revenue_id = Uuid::parse_str(revenue["account"]["id"].as_str().unwrap()).unwrap();

    let clearing = TestApp::ok(
        app.run(
            &owner,
            company,
            "account.create",
            json!({
                "number": "1090",
                "name": "Undeposited Funds",
                "account_type": "asset",
                "sub_type": "other_asset"
            }),
        )
        .await,
    );
    let clearing_id = Uuid::parse_str(clearing["account"]["id"].as_str().unwrap()).unwrap();

    let fee_acct = TestApp::ok(
        app.run(
            &owner,
            company,
            "account.create",
            json!({
                "number": "5310",
                "name": "Card Processing Fees",
                "account_type": "expense",
                "sub_type": "other_expense"
            }),
        )
        .await,
    );
    let fee_account_id = Uuid::parse_str(fee_acct["account"]["id"].as_str().unwrap()).unwrap();

    let bank = TestApp::ok(
        app.run(
            &owner,
            company,
            "account.create",
            json!({
                "number": "1010",
                "name": "Main Checking",
                "account_type": "asset",
                "sub_type": "bank"
            }),
        )
        .await,
    );
    let bank_id = Uuid::parse_str(bank["account"]["id"].as_str().unwrap()).unwrap();

    TestApp::ok(
        app.run(
            &owner,
            company,
            "settings.update",
            json!({
                "ar_account_id": ar_id,
                "default_revenue_account_id": revenue_id,
                "payment_clearing_account_id": clearing_id
            }),
        )
        .await,
    );

    let (actor, key) = app
        .agent(
            company,
            &owner,
            &[Permission::Read, Permission::Prepare, Permission::Post],
        )
        .await;
    let Actor::Agent { key_id, .. } = actor else {
        unreachable!()
    };

    Some(Fixture {
        app,
        owner,
        company,
        key,
        key_id,
        ar_id,
        revenue_id,
        clearing_id,
        fee_account_id,
        bank_id,
    })
}

impl Fixture {
    async fn req(
        &self,
        method: Method,
        path: &str,
        bearer: Option<&str>,
        extra_headers: &[(&str, &str)],
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder().method(method).uri(path);
        if let Some(tok) = bearer {
            builder = builder.header("authorization", format!("Bearer {tok}"));
        }
        for &(k, v) in extra_headers {
            builder = builder.header(k, v);
        }
        let request = if let Some(b) = body {
            builder
                .header("content-type", "application/json")
                .body(Body::from(b.to_string()))
                .unwrap()
        } else {
            builder.body(Body::empty()).unwrap()
        };
        let resp = visibooks_server::router(self.app.state.clone())
            .oneshot(request)
            .await
            .unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let parsed = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into()))
        };
        (status, parsed)
    }

    async fn http(&self, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        self.req(method, path, Some(&self.key), &[], body).await
    }

    async fn create_customer(&self, name: &str, ext_id: Option<&str>) -> Uuid {
        let mut input = json!({ "name": name, "contact_type": "customer" });
        if let Some(ext) = ext_id {
            input["external_id"] = json!(ext);
        }
        let res = TestApp::ok(self.app.run(&self.owner, self.company, "contact.create", input).await);
        Uuid::parse_str(res["contact"]["id"].as_str().unwrap()).unwrap()
    }

    async fn account_balance(&self, account_id: Uuid) -> i64 {
        let res = TestApp::ok(
            self.app
                .run(&self.owner, self.company, "account.get", json!({ "id": account_id }))
                .await,
        );
        res["account"]["balance"].as_i64().unwrap()
    }

    async fn count_contacts(&self, company: Uuid) -> i64 {
        let mut tx = self.app.store.begin(company).await.unwrap();
        let n: i64 = sqlx::query("SELECT count(*) AS n FROM contacts")
            .fetch_one(&mut *tx)
            .await
            .unwrap()
            .get("n");
        tx.rollback().await.ok();
        n
    }
}

#[tokio::test]
async fn auth_books_setup_agents_paused_scopes_editor_role_and_mcp_hiding() {
    let Some(fx) = setup().await else { return };

    // 1. Missing / invalid bearer / dev-auth only -> 401 UNAUTHORIZED (API key only).
    let (status, body) = fx.req(Method::GET, "/api/v1/books/contacts", None, &[], None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["code"], "UNAUTHORIZED");

    let Actor::Person { person_id } = fx.owner else {
        unreachable!()
    };
    let (status, body) = fx
        .req(
            Method::GET,
            "/api/v1/books/contacts",
            None,
            &[("x-dev-person", &person_id.to_string())],
            None,
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["code"], "UNAUTHORIZED");

    let (status, body) = fx
        .req(
            Method::GET,
            "/api/v1/books/contacts",
            Some("vbk_bogus_key_000"),
            &[],
            None,
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["code"], "UNAUTHORIZED");

    // 2. Entity header mismatch -> 403 ENTITY_NOT_GRANTED.
    let (status, body) = fx
        .req(
            Method::GET,
            "/api/v1/books/contacts",
            Some(&fx.key),
            &[("x-books-entity-id", &Uuid::now_v7().to_string())],
            None,
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "ENTITY_NOT_GRANTED");

    // 3. Company whose books are NOT set up -> 412 BOOKS_NOT_SETUP.
    let fresh_company = fx.app.company(&fx.owner).await;
    let (_, fresh_key) = fx
        .app
        .agent(
            fresh_company,
            &fx.owner,
            &[Permission::Read, Permission::Prepare, Permission::Post],
        )
        .await;
    let (status, body) = fx
        .req(Method::GET, "/api/v1/books/contacts", Some(&fresh_key), &[], None)
        .await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED);
    assert_eq!(body["error"]["code"], "BOOKS_NOT_SETUP");

    let (status, body) = fx
        .req(
            Method::POST,
            "/api/v1/books/contacts",
            Some(&fresh_key),
            &[],
            Some(json!({ "contact": { "name": "Unopened Co", "contact_type": "customer" } })),
        )
        .await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED);
    assert_eq!(body["error"]["code"], "BOOKS_NOT_SETUP");

    // 4. Paused agents -> 423 AGENTS_PAUSED on reads and writes.
    TestApp::ok(fx.app.run(&fx.owner, fx.company, "agents.pause", json!({})).await);
    let (status, body) = fx.http(Method::GET, "/api/v1/books/invoices", None).await;
    assert_eq!(status, StatusCode::LOCKED);
    assert_eq!(body["error"]["code"], "AGENTS_PAUSED");
    let (status, body) = fx
        .http(
            Method::POST,
            "/api/v1/books/contacts",
            Some(json!({ "contact": { "name": "Blocked Co", "contact_type": "customer" } })),
        )
        .await;
    assert_eq!(status, StatusCode::LOCKED);
    assert_eq!(body["error"]["code"], "AGENTS_PAUSED");
    TestApp::ok(fx.app.run(&fx.owner, fx.company, "agents.resume", json!({})).await);

    // 5. Read-only scope key -> 200 on read, 403 SCOPE_MISSING on write.
    let (_, read_key) = fx.app.agent(fx.company, &fx.owner, &[Permission::Read]).await;
    let (status, _) = fx
        .req(Method::GET, "/api/v1/books/invoices", Some(&read_key), &[], None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = fx
        .req(
            Method::POST,
            "/api/v1/books/contacts",
            Some(&read_key),
            &[],
            Some(json!({ "contact": { "name": "Read Only Blocked", "contact_type": "customer" } })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "SCOPE_MISSING");

    // 6. Write-only key (no Read) -> 403 SCOPE_MISSING on read.
    let (_, write_only_key) = fx.app.agent(fx.company, &fx.owner, &[Permission::Prepare]).await;
    let (status, body) = fx
        .req(Method::GET, "/api/v1/books/contacts", Some(&write_only_key), &[], None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "SCOPE_MISSING");

    // 7. Key whose creator was demoted to Viewer -> 200 on read, 403 FORBIDDEN on write.
    let editor = fx.app.person("Casey Editor").await;
    fx.app.grant(fx.company, &editor, Role::Admin).await;
    let (_, editor_key) = fx
        .app
        .agent(
            fx.company,
            &editor,
            &[Permission::Read, Permission::Prepare, Permission::Post],
        )
        .await;
    fx.app.grant(fx.company, &editor, Role::Viewer).await;
    let (status, _) = fx
        .req(Method::GET, "/api/v1/books/contacts", Some(&editor_key), &[], None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = fx
        .req(
            Method::POST,
            "/api/v1/books/contacts",
            Some(&editor_key),
            &[],
            Some(json!({ "contact": { "name": "Viewer Blocked", "contact_type": "customer" } })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "FORBIDDEN");

    // 8. Paused / expired / revoked API keys.
    let key_res = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "agent_key.create",
                json!({
                    "name": "temp-key",
                    "scopes": ["read", "prepare"],
                    "expires_at": (fx.app.now() + Duration::hours(1)).to_rfc3339()
                }),
            )
            .await,
    );
    let temp_key = key_res["raw_key"].as_str().unwrap().to_owned();
    let temp_key_id = Uuid::parse_str(key_res["agent_key"]["id"].as_str().unwrap()).unwrap();

    // read_only=true key (even with write scopes) can read, cannot write (403 SCOPE_MISSING).
    let ro_flag_res = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "agent_key.create",
                json!({
                    "name": "ro-flag-key",
                    "scopes": ["read", "prepare", "post"],
                    "read_only": true
                }),
            )
            .await,
    );
    let ro_flag_key = ro_flag_res["raw_key"].as_str().unwrap().to_owned();
    let (status, _) = fx
        .req(Method::GET, "/api/v1/books/contacts", Some(&ro_flag_key), &[], None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = fx
        .req(
            Method::POST,
            "/api/v1/books/contacts",
            Some(&ro_flag_key),
            &[],
            Some(json!({ "contact": { "name": "RO Flag Blocked", "contact_type": "customer" } })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "SCOPE_MISSING");

    TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "agent_key.pause",
                json!({ "key_id": temp_key_id }),
            )
            .await,
    );
    let (status, body) = fx
        .req(Method::GET, "/api/v1/books/contacts", Some(&temp_key), &[], None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "FORBIDDEN");

    TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "agent_key.resume",
                json!({ "key_id": temp_key_id }),
            )
            .await,
    );
    fx.app.set_now(fx.app.now() + Duration::hours(2));
    let (status, body) = fx
        .req(Method::GET, "/api/v1/books/contacts", Some(&temp_key), &[], None)
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["code"], "UNAUTHORIZED");

    // 9. MCP tools/list never exposes books_api_* and tools/call rejects them.
    let mcp_list_req = Request::post("/mcp")
        .header("authorization", format!("Bearer {}", fx.key))
        .header("content-type", "application/json")
        .body(Body::from(
            json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }).to_string(),
        ))
        .unwrap();
    let mcp_resp = visibooks_server::router(fx.app.state.clone())
        .oneshot(mcp_list_req)
        .await
        .unwrap();
    let mcp_body: Value = serde_json::from_slice(&mcp_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let tool_names: Vec<&str> = mcp_body["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(
        !tool_names.iter().any(|n| n.starts_with("books_api_")),
        "MCP must never expose books_api_* machine commands: {tool_names:?}"
    );

    let mcp_call_req = Request::post("/mcp")
        .header("authorization", format!("Bearer {}", fx.key))
        .header("content-type", "application/json")
        .body(Body::from(
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": { "name": "books_api_post_invoice", "arguments": { "id": Uuid::now_v7() } }
            })
            .to_string(),
        ))
        .unwrap();
    let mcp_call_resp = visibooks_server::router(fx.app.state.clone())
        .oneshot(mcp_call_req)
        .await
        .unwrap();
    let mcp_call_body: Value =
        serde_json::from_slice(&mcp_call_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert!(mcp_call_body["error"].is_object(), "{mcp_call_body}");

    // 10. Revoking primary key -> 401 UNAUTHORIZED.
    TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "agent_key.revoke",
                json!({ "key_id": fx.key_id }),
            )
            .await,
    );
    let (status, body) = fx.http(Method::GET, "/api/v1/books/accounts", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["code"], "UNAUTHORIZED");
}

/// Ported from Rails `spec/requests/api/v1/books/contacts_upsert_by_external_spec.rb`
/// using invented company, contact, and source names.
#[tokio::test]
async fn contacts_upsert_by_external_spec() {
    let Some(fx) = setup().await else { return };

    let upsert =
        |source: &'static str, external: &'static str, contact: Value, key: String, idem: Option<&'static str>| {
            let fx_ref = &fx;
            async move {
                let mut headers: Vec<(&str, &str)> = Vec::new();
                if let Some(k) = idem {
                    headers.push(("idempotency-key", k));
                }
                fx_ref
                    .req(
                        Method::PUT,
                        &format!("/api/v1/books/contacts/by_external/{source}/{external}"),
                        Some(&key),
                        &headers,
                        Some(json!({ "contact": contact })),
                    )
                    .await
            }
        };

    // 1. Creating: creates contact, returns 201 + created: true + id + both key halves.
    let (status, body) = upsert(
        "fieldops",
        "vendor_401",
        json!({ "name": "Harbor Lift Rentals", "contact_type": "vendor" }),
        fx.key.clone(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["created"], true);
    assert_eq!(body["data"]["name"], "Harbor Lift Rentals");
    assert_eq!(body["data"]["external_source"], "fieldops");
    assert_eq!(body["data"]["external_id"], "vendor_401");
    let created_id = Uuid::parse_str(body["data"]["id"].as_str().unwrap()).unwrap();

    // 2. Refuses to guess contact_type on create -> 422 CONTACT_TYPE_REQUIRED.
    let (status, body) = upsert(
        "fieldops",
        "vendor_missing_type",
        json!({ "name": "Mystery Supplier" }),
        fx.key.clone(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "CONTACT_TYPE_REQUIRED");
    assert_eq!(fx.count_contacts(fx.company).await, 1);

    // 3. Requires name on create -> 422 VALIDATION_ERROR.
    let (status, body) = upsert(
        "fieldops",
        "vendor_missing_name",
        json!({ "contact_type": "vendor" }),
        fx.key.clone(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "VALIDATION_ERROR");

    // 4. Updating: second call is idempotent (200 OK, created: false, creates nothing).
    let (status, body) = upsert(
        "fieldops",
        "vendor_401",
        json!({ "name": "Harbor Lift Rentals", "contact_type": "vendor" }),
        fx.key.clone(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["created"], false);
    assert_eq!(body["data"]["id"], created_id.to_string());
    assert_eq!(fx.count_contacts(fx.company).await, 1);

    // 5. Updates mutable fields, and NEVER changes contact_type on an existing contact.
    let (status, body) = upsert(
        "fieldops",
        "vendor_401",
        json!({
            "name": "Harbor Lift Rentals, Inc",
            "email": "ap@harborlift.example",
            "contact_type": "customer"
        }),
        fx.key.clone(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["created"], false);
    assert_eq!(body["data"]["name"], "Harbor Lift Rentals, Inc");
    assert_eq!(body["data"]["email"], "ap@harborlift.example");
    assert_eq!(body["data"]["contact_type"], "vendor");

    // 6. Keying: two sources with the same numeric id do NOT overwrite each other.
    let (status1, b1) = upsert(
        "fieldops",
        "88",
        json!({ "name": "FieldOps Vendor 88", "contact_type": "vendor" }),
        fx.key.clone(),
        None,
    )
    .await;
    assert_eq!(status1, StatusCode::CREATED);
    let first_id = Uuid::parse_str(b1["data"]["id"].as_str().unwrap()).unwrap();

    let (status2, b2) = upsert(
        "erp_sync",
        "88",
        json!({ "name": "ERP Vendor 88", "contact_type": "vendor" }),
        fx.key.clone(),
        None,
    )
    .await;
    assert!(
        status2 == StatusCode::CREATED || status2 == StatusCode::CONFLICT,
        "unexpected status {status2}: {b2}"
    );
    if status2 == StatusCode::CONFLICT {
        assert_eq!(b2["error"]["code"], "EXTERNAL_ID_TAKEN");
    }
    let (_, check_first) = fx
        .http(Method::GET, &format!("/api/v1/books/contacts/{first_id}"), None)
        .await;
    assert_eq!(check_first["data"]["name"], "FieldOps Vendor 88");

    // 7. Keeps contacts in different entities apart.
    let other_company = fx.app.company(&fx.owner).await;
    fx.app.open_books(&fx.owner, other_company, "2026-01-01").await;
    let (_, other_key) = fx
        .app
        .agent(other_company, &fx.owner, &[Permission::Read, Permission::Prepare])
        .await;
    let (status, other_body) = upsert(
        "fieldops",
        "vendor_401",
        json!({ "name": "Other Entity Lift", "contact_type": "vendor" }),
        other_key,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{other_body}");
    assert_eq!(other_body["created"], true);
    assert_ne!(other_body["data"]["id"], created_id.to_string());
    assert_eq!(fx.count_contacts(other_company).await, 1);

    // 8. Refuses a key without write scope.
    let (_, read_only_key) = fx.app.agent(fx.company, &fx.owner, &[Permission::Read]).await;
    let (status, body) = upsert(
        "fieldops",
        "vendor_ro",
        json!({ "name": "Blocked Vendor", "contact_type": "vendor" }),
        read_only_key,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "SCOPE_MISSING");

    // 9. Resolves against live contacts, NOT a replay cache: deleting a contact
    // and re-upserting with the same Idempotency-Key creates a fresh live contact.
    let (status, first_live) = upsert(
        "fieldops",
        "vendor_heal",
        json!({ "name": "Self Heal Supply", "contact_type": "vendor" }),
        fx.key.clone(),
        Some("fieldops_vendor_heal"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let live_id_1 = Uuid::parse_str(first_live["data"]["id"].as_str().unwrap()).unwrap();

    // Still returns the live contact when it exists, key or no key.
    let (status, second_live) = upsert(
        "fieldops",
        "vendor_heal",
        json!({ "name": "Self Heal Supply", "contact_type": "vendor" }),
        fx.key.clone(),
        Some("fieldops_vendor_heal"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(second_live["created"], false);
    assert_eq!(second_live["data"]["id"], live_id_1.to_string());

    // Delete the contact directly, then re-upsert with the exact same Idempotency-Key.
    TestApp::ok(
        fx.app
            .confirm(&fx.owner, fx.company, "contact.delete", json!({ "id": live_id_1 }))
            .await,
    );
    let (status, healed) = upsert(
        "fieldops",
        "vendor_heal",
        json!({ "name": "Self Heal Supply", "contact_type": "vendor" }),
        fx.key.clone(),
        Some("fieldops_vendor_heal"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{healed}");
    assert_eq!(healed["created"], true);
    assert_ne!(healed["data"]["id"], live_id_1.to_string());
    let live_id_2 = Uuid::parse_str(healed["data"]["id"].as_str().unwrap()).unwrap();
    let (get_status, _) = fx
        .http(Method::GET, &format!("/api/v1/books/contacts/{live_id_2}"), None)
        .await;
    assert_eq!(get_status, StatusCode::OK);

    // 10. Legacy external-id-only `find_or_create` is deliberately NOT mounted.
    let (status, _) = fx
        .http(
            Method::POST,
            "/api/v1/books/contacts/find_or_create",
            Some(json!({ "contact": { "name": "Nope", "contact_type": "vendor", "external_id": "x1" } })),
        )
        .await;
    assert!(
        status == StatusCode::NOT_FOUND || status == StatusCode::METHOD_NOT_ALLOWED,
        "find_or_create must not be mounted, got {status}"
    );
}

#[tokio::test]
async fn contacts_crud_lookup_duplicate_external_id_and_pagination() {
    let Some(fx) = setup().await else { return };

    // Create 3 contacts.
    let (status, c1) = fx
        .http(
            Method::POST,
            "/api/v1/books/contacts",
            Some(json!({
                "contact": {
                    "name": "Northwind Bakery",
                    "contact_type": "customer",
                    "email": "orders@northwind.example",
                    "tax_id": "12-3456789",
                    "external_id": "cust_nw_1"
                }
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{c1}");
    let c1_id = c1["data"]["id"].as_str().unwrap().to_owned();
    assert_eq!(c1["data"]["tax_id"], "****6789");

    // Duplicate external_id -> 409 EXTERNAL_ID_TAKEN.
    let (status, dup) = fx
        .http(
            Method::POST,
            "/api/v1/books/contacts",
            Some(json!({
                "contact": {
                    "name": "Duplicate Bakery",
                    "contact_type": "customer",
                    "external_id": "cust_nw_1"
                }
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{dup}");
    assert_eq!(dup["error"]["code"], "EXTERNAL_ID_TAKEN");

    // Lookup by external_id.
    let (status, found) = fx
        .http(Method::GET, "/api/v1/books/contacts/by_external_id/cust_nw_1", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{found}");
    assert_eq!(found["data"]["id"], c1_id);

    // Update contact (including idempotent no-change PATCH -> 200 OK).
    let (status, upd) = fx
        .http(
            Method::PATCH,
            &format!("/api/v1/books/contacts/{c1_id}"),
            Some(json!({ "contact": { "phone": "555-0142" } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{upd}");
    assert_eq!(upd["data"]["phone"], "555-0142");

    let (status, same) = fx
        .http(
            Method::PATCH,
            &format!("/api/v1/books/contacts/{c1_id}"),
            Some(json!({ "contact": { "phone": "555-0142" } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{same}");
    assert_eq!(same["data"]["phone"], "555-0142");

    // Add 2 more contacts and verify filtering + cursor pagination.
    for (name, email) in [
        ("Pinecone Roasters", "hello@pinecone.example"),
        ("Redwood Logistics", "ap@redwood.example"),
    ] {
        let (s, _) = fx
            .http(
                Method::POST,
                "/api/v1/books/contacts",
                Some(json!({ "contact": { "name": name, "contact_type": "customer", "email": email } })),
            )
            .await;
        assert_eq!(s, StatusCode::CREATED);
    }

    let (s, by_email) = fx
        .http(Method::GET, "/api/v1/books/contacts?email=hello@pinecone.example", None)
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(by_email["data"].as_array().unwrap().len(), 1);
    assert_eq!(by_email["data"][0]["name"], "Pinecone Roasters");

    let (s, by_q) = fx.http(Method::GET, "/api/v1/books/contacts?q=Redwood", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(by_q["data"].as_array().unwrap().len(), 1);

    let (s, p1) = fx.http(Method::GET, "/api/v1/books/contacts?limit=2", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(p1["data"].as_array().unwrap().len(), 2);
    assert_eq!(p1["page"]["has_more"], true);
    let cursor = p1["page"]["next_cursor"].as_str().unwrap();

    let (s, p2) = fx
        .http(
            Method::GET,
            &format!("/api/v1/books/contacts?limit=2&after={cursor}"),
            None,
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(p2["data"].as_array().unwrap().len(), 1);
    assert_eq!(p2["page"]["has_more"], false);
    assert!(p2["page"]["next_cursor"].is_null());

    // Event log recorded contact.created for #85 outbound webhooks.
    let evs = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "event.list",
                json!({ "kind": "contact.created" }),
            )
            .await,
    );
    let items = evs["events"].as_array().unwrap();
    assert!(
        items.iter().any(|e| e["payload"]["external_id"] == "cust_nw_1"),
        "{items:?}"
    );
}

#[tokio::test]
async fn idempotency_key_replays_detects_mismatch_never_caches_5xx_and_serializes_races() {
    let Some(fx) = setup().await else { return };

    let payload = json!({
        "contact": {
            "name": "Riverbend Craft",
            "contact_type": "customer",
            "email": "billing@riverbend.example"
        }
    });

    // 1. First create -> 201 Created.
    let (s1, b1) = fx
        .req(
            Method::POST,
            "/api/v1/books/contacts",
            Some(&fx.key),
            &[("idempotency-key", "idem-contact-1")],
            Some(payload.clone()),
        )
        .await;
    assert_eq!(s1, StatusCode::CREATED, "{b1}");

    // 2. Replay with same key & body -> identical 201 & id, no duplicate contact.
    let (s2, b2) = fx
        .req(
            Method::POST,
            "/api/v1/books/contacts",
            Some(&fx.key),
            &[("idempotency-key", "idem-contact-1")],
            Some(payload.clone()),
        )
        .await;
    assert_eq!(s2, StatusCode::CREATED);
    assert_eq!(b2, b1);
    assert_eq!(fx.count_contacts(fx.company).await, 1);

    // 3. Same key with DIFFERENT body -> 409 IDEMPOTENCY_KEY_REUSE_MISMATCH.
    let (s3, b3) = fx
        .req(
            Method::POST,
            "/api/v1/books/contacts",
            Some(&fx.key),
            &[("idempotency-key", "idem-contact-1")],
            Some(json!({
                "contact": {
                    "name": "Different Name",
                    "contact_type": "customer"
                }
            })),
        )
        .await;
    assert_eq!(s3, StatusCode::CONFLICT, "{b3}");
    assert_eq!(b3["error"]["code"], "IDEMPOTENCY_KEY_REUSE_MISMATCH");
    assert_eq!(fx.count_contacts(fx.company).await, 1);

    // 4. Same key on another company is independent.
    let other_company = fx.app.company(&fx.owner).await;
    fx.app.open_books(&fx.owner, other_company, "2026-01-01").await;
    let (_, other_key) = fx
        .app
        .agent(other_company, &fx.owner, &[Permission::Read, Permission::Prepare])
        .await;
    let (s_other, b_other) = fx
        .req(
            Method::POST,
            "/api/v1/books/contacts",
            Some(&other_key),
            &[("idempotency-key", "idem-contact-1")],
            Some(json!({
                "contact": {
                    "name": "Other Company Client",
                    "contact_type": "customer"
                }
            })),
        )
        .await;
    assert_eq!(s_other, StatusCode::CREATED, "{b_other}");
    assert_ne!(b_other["data"]["id"], b1["data"]["id"]);

    // 5. 4xx response is cached and replayed.
    let bad_payload = json!({ "contact": { "name": "   ", "contact_type": "customer" } });
    let (s_err1, b_err1) = fx
        .req(
            Method::POST,
            "/api/v1/books/contacts",
            Some(&fx.key),
            &[("idempotency-key", "idem-4xx-1")],
            Some(bad_payload.clone()),
        )
        .await;
    assert_eq!(s_err1, StatusCode::UNPROCESSABLE_ENTITY);
    let (s_err2, b_err2) = fx
        .req(
            Method::POST,
            "/api/v1/books/contacts",
            Some(&fx.key),
            &[("idempotency-key", "idem-4xx-1")],
            Some(bad_payload),
        )
        .await;
    assert_eq!(s_err2, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(b_err2, b_err1);

    // 6. 5xx status can NEVER be cached (store + DB constraint enforcement).
    let mut tx = fx.app.store.begin(fx.company).await.unwrap();
    let hash = "a".repeat(64);
    let ClaimOutcome::Claimed(receipt) = payvy_store::claim_receipt(
        &mut tx,
        fx.company,
        PayvyReceiptKind::HttpIdempotency,
        "idem-5xx-never",
        &hash,
        fx.app.now(),
    )
    .await
    .unwrap() else {
        panic!("expected claimed")
    };
    let attach_err = payvy_store::attach_http_response(
        &mut tx,
        receipt.id,
        "POST",
        "/api/v1/books/contacts",
        500,
        r#"{"error":{"code":"INTERNAL_ERROR"}}"#,
        fx.app.now(),
    )
    .await;
    assert!(attach_err.is_err(), "5xx must never be cached on idempotency receipt");
    tx.rollback().await.ok();

    // 7. Concurrent identical creates with the same Idempotency-Key serialize and create 1 row.
    let race_body = json!({
        "contact": {
            "name": "Concurrent Studio",
            "contact_type": "customer"
        }
    });
    let state1 = fx.app.state.clone();
    let state2 = fx.app.state.clone();
    let k1 = fx.key.clone();
    let k2 = fx.key.clone();
    let rb1 = race_body.to_string();
    let rb2 = race_body.to_string();

    let (r1, r2) = tokio::join!(
        async move {
            let req = Request::post("/api/v1/books/contacts")
                .header("authorization", format!("Bearer {k1}"))
                .header("idempotency-key", "idem-race-1")
                .header("content-type", "application/json")
                .body(Body::from(rb1))
                .unwrap();
            let resp = visibooks_server::router(state1).oneshot(req).await.unwrap();
            let st = resp.status();
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            (st, serde_json::from_slice::<Value>(&bytes).unwrap())
        },
        async move {
            let req = Request::post("/api/v1/books/contacts")
                .header("authorization", format!("Bearer {k2}"))
                .header("idempotency-key", "idem-race-1")
                .header("content-type", "application/json")
                .body(Body::from(rb2))
                .unwrap();
            let resp = visibooks_server::router(state2).oneshot(req).await.unwrap();
            let st = resp.status();
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            (st, serde_json::from_slice::<Value>(&bytes).unwrap())
        }
    );
    assert_eq!(r1.0, StatusCode::CREATED);
    assert_eq!(r2.0, StatusCode::CREATED);
    assert_eq!(r1.1["data"]["id"], r2.1["data"]["id"]);
    assert_eq!(fx.count_contacts(fx.company).await, 2);
}

/// Ported from Rails `spec/requests/api/v1/books/invoices_spec.rb` plus full
/// invoice CRUD, external_source, cursor pagination, and invoice_lines CRUD.
#[tokio::test]
async fn invoices_spec_lines_posting_void_and_pagination() {
    let Some(fx) = setup().await else { return };
    let customer_id = fx.create_customer("Summit Builders LLC", Some("cust_summit_1")).await;

    // 1. Create draft invoice with external_source and nested invoice_lines_attributes.
    let (status, inv_resp) = fx
        .req(
            Method::POST,
            "/api/v1/books/invoices",
            Some(&fx.key),
            &[("idempotency-key", "idem-inv-1")],
            Some(json!({
                "invoice": {
                    "contact_id": customer_id,
                    "issue_date": "2026-03-10",
                    "due_date": "2026-04-09",
                    "currency": "USD",
                    "external_source": "billing_portal",
                    "external_id": "bp_inv_101",
                    "notes": "Net 30",
                    "invoice_lines_attributes": [
                        {
                            "description": "Site assessment",
                            "quantity": 2,
                            "unit_price_cents": 15000,
                            "position": 0,
                            "external_id": "bp_line_1"
                        }
                    ]
                }
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{inv_resp}");
    let inv_id = Uuid::parse_str(inv_resp["data"]["id"].as_str().unwrap()).unwrap();
    assert_eq!(inv_resp["data"]["external_source"], "billing_portal");
    assert_eq!(inv_resp["data"]["external_id"], "bp_inv_101");
    assert_eq!(inv_resp["data"]["contact_external_id"], "cust_summit_1");
    assert_eq!(inv_resp["data"]["total_cents"], 30000);
    assert_eq!(inv_resp["data"]["invoice_lines"].as_array().unwrap().len(), 1);
    let line1_id = inv_resp["data"]["invoice_lines"][0]["id"].as_str().unwrap().to_owned();

    // 2. Lookup by external_id.
    let (status, by_ext) = fx
        .http(Method::GET, "/api/v1/books/invoices/by_external_id/bp_inv_101", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{by_ext}");
    assert_eq!(by_ext["data"]["id"], inv_id.to_string());

    // 3. Invoice lines CRUD on draft: POST (with idempotency), PATCH, DELETE (204).
    let (status, added_line) = fx
        .req(
            Method::POST,
            &format!("/api/v1/books/invoices/{inv_id}/lines"),
            Some(&fx.key),
            &[("idempotency-key", "idem-line-1")],
            Some(json!({
                "line": {
                    "description": "Permit filing",
                    "quantity": 1,
                    "unit_price_cents": 8500,
                    "external_id": "bp_line_2",
                    "revenue_account_id": fx.revenue_id
                }
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{added_line}");
    let line2_id = added_line["data"]["id"].as_str().unwrap().to_owned();
    assert_eq!(added_line["data"]["amount_cents"], 8500);

    // Update line 2.
    let (status, upd_line) = fx
        .http(
            Method::PATCH,
            &format!("/api/v1/books/invoices/{inv_id}/lines/{line2_id}"),
            Some(json!({ "line": { "quantity": "1.5", "unit_price_cents": 10000 } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{upd_line}");
    assert_eq!(upd_line["data"]["amount_cents"], 15000);

    let (_, show_after_line) = fx
        .http(Method::GET, &format!("/api/v1/books/invoices/{inv_id}"), None)
        .await;
    assert_eq!(show_after_line["data"]["total_cents"], 45000);

    // Delete line 2 -> 204 No Content and invoice totals recalculated.
    let (status, del_body) = fx
        .http(
            Method::DELETE,
            &format!("/api/v1/books/invoices/{inv_id}/lines/{line2_id}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(del_body.is_null());

    // Update draft via nested invoice_lines_attributes (edit existing + add new + _destroy).
    let (status, upd_inv) = fx
        .http(
            Method::PATCH,
            &format!("/api/v1/books/invoices/{inv_id}"),
            Some(json!({
                "invoice": {
                    "notes": "Updated terms",
                    "invoice_lines_attributes": [
                        { "id": line1_id, "unit_price_cents": 20000 },
                        { "description": "Cleanup fee", "quantity": 1, "unit_price_cents": 5000 }
                    ]
                }
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{upd_inv}");
    assert_eq!(upd_inv["data"]["total_cents"], 45000);
    assert_eq!(upd_inv["data"]["invoice_lines"].as_array().unwrap().len(), 2);

    // 4. Ported from invoices_spec.rb: POST /post_invoice returns structured 422 VALIDATION_ERROR
    // with error.details.errors when posting fails validation (empty draft invoice).
    let (s, empty_inv) = fx
        .http(
            Method::POST,
            "/api/v1/books/invoices",
            Some(json!({
                "invoice": {
                    "contact_id": customer_id,
                    "issue_date": "2026-03-10",
                    "due_date": "2026-04-09"
                }
            })),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED);
    let empty_inv_id = empty_inv["data"]["id"].as_str().unwrap();

    let (status, err_body) = fx
        .http(
            Method::POST,
            &format!("/api/v1/books/invoices/{empty_inv_id}/post_invoice"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{err_body}");
    assert_eq!(err_body["error"]["code"], "VALIDATION_ERROR");
    assert!(!err_body["error"]["message"].as_str().unwrap().is_empty());
    assert!(
        !err_body["error"]["details"]["errors"].as_array().unwrap().is_empty(),
        "{err_body}"
    );

    // Voiding a draft -> 409 INVOICE_IMMUTABLE.
    let (status, body) = fx
        .http(Method::POST, &format!("/api/v1/books/invoices/{inv_id}/void"), None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "INVOICE_IMMUTABLE");

    // 5. Post the valid draft invoice -> 200 OK, AR increases by 45000.
    let (status, posted) = fx
        .http(
            Method::POST,
            &format!("/api/v1/books/invoices/{inv_id}/post_invoice"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{posted}");
    assert_eq!(posted["data"]["status"], "posted");
    assert_eq!(posted["data"]["balance_due_cents"], 45000);
    assert_eq!(fx.account_balance(fx.ar_id).await, 45000);

    // Updating or adding a line to a posted invoice -> 409 INVOICE_NOT_DRAFT.
    let (status, body) = fx
        .http(
            Method::PATCH,
            &format!("/api/v1/books/invoices/{inv_id}"),
            Some(json!({ "invoice": { "notes": "Too late" } })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "INVOICE_NOT_DRAFT");

    let (status, body) = fx
        .http(
            Method::POST,
            &format!("/api/v1/books/invoices/{inv_id}/lines"),
            Some(json!({ "line": { "description": "Late line", "unit_price_cents": 100 } })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "INVOICE_NOT_DRAFT");

    // 6. Ported from invoices_spec.rb: POST /invoices/:id/void clears balance,
    // sets voided_at, leaves subledger total at zero, and reverses the journal entry.
    let (status, voided) = fx
        .http(Method::POST, &format!("/api/v1/books/invoices/{inv_id}/void"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{voided}");
    assert_eq!(voided["data"]["status"], "void");
    assert_eq!(voided["data"]["balance_due_cents"], 0);
    assert!(!voided["data"]["voided_at"].is_null());
    // AR debit left the ledger cleanly via reversal.
    assert_eq!(fx.account_balance(fx.ar_id).await, 0);

    // Voiding an already-void invoice -> 409 INVOICE_IMMUTABLE.
    let (status, body) = fx
        .http(Method::POST, &format!("/api/v1/books/invoices/{inv_id}/void"), None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "INVOICE_IMMUTABLE");

    // 7. Ported from invoices_spec.rb: refuses to void an invoice with payments applied.
    let (s, inv2) = fx
        .http(
            Method::POST,
            "/api/v1/books/invoices",
            Some(json!({
                "invoice": {
                    "contact_id": customer_id,
                    "invoice_number": "INV-TEST-002",
                    "issue_date": "2026-03-15",
                    "due_date": "2026-04-14",
                    "invoice_lines_attributes": [
                        { "description": "Inspection", "quantity": 1, "unit_price_cents": 32500 }
                    ]
                }
            })),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED);
    let inv2_id = inv2["data"]["id"].as_str().unwrap();
    let (s, _) = fx
        .http(
            Method::POST,
            &format!("/api/v1/books/invoices/{inv2_id}/post_invoice"),
            None,
        )
        .await;
    assert_eq!(s, StatusCode::OK);

    let (s, pay) = fx
        .http(
            Method::POST,
            "/api/v1/books/payments",
            Some(json!({
                "payment": {
                    "contact_id": customer_id,
                    "amount_cents": 32500,
                    "received_at": "2026-03-18",
                    "method": "ach"
                }
            })),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{pay}");
    let pay_id = pay["data"]["id"].as_str().unwrap();

    let (s, _) = fx
        .http(
            Method::POST,
            &format!("/api/v1/books/payments/{pay_id}/apply"),
            Some(json!({ "applications": [{ "invoice_id": inv2_id, "amount_cents": 32500 }] })),
        )
        .await;
    assert_eq!(s, StatusCode::OK);

    let (status, body) = fx
        .http(Method::POST, &format!("/api/v1/books/invoices/{inv2_id}/void"), None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "INVOICE_HAS_PAYMENTS");

    // 8. Invoices cursor pagination & filters (status, invoice_number, from/to, q).
    let (s, filtered) = fx
        .http(
            Method::GET,
            "/api/v1/books/invoices?status=posted&invoice_number=INV-TEST-002&from=2026-03-01&to=2026-03-31&q=Summit",
            None,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{filtered}");
    assert_eq!(filtered["data"].as_array().unwrap().len(), 1);
    assert_eq!(filtered["data"][0]["id"], inv2_id);

    let (s, p1) = fx.http(Method::GET, "/api/v1/books/invoices?limit=2", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(p1["data"].as_array().unwrap().len(), 2);
    assert_eq!(p1["page"]["has_more"], true);
    let cursor = p1["page"]["next_cursor"].as_str().unwrap();
    let (s, p2) = fx
        .http(
            Method::GET,
            &format!("/api/v1/books/invoices?limit=2&after={cursor}"),
            None,
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(p2["data"].as_array().unwrap().len(), 1);
    assert_eq!(p2["page"]["has_more"], false);

    // Events emitted for #85 outbound webhooks.
    let evs = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "event.list",
                json!({ "kind": "invoice.created" }),
            )
            .await,
    );
    assert!(
        evs["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["payload"]["external_id"] == "bp_inv_101")
    );
}

#[tokio::test]
async fn payments_apply_void_and_record_with_split_through_clearing() {
    let Some(fx) = setup().await else { return };
    let customer_id = fx.create_customer("Granite Peaks Inc", Some("cust_granite")).await;

    // Create & post two invoices ($200 and $250).
    let mut invoice_ids = Vec::new();
    for (num, price) in [("INV-P-001", 20000), ("INV-P-002", 25000)] {
        let (s, inv) = fx
            .http(
                Method::POST,
                "/api/v1/books/invoices",
                Some(json!({
                    "invoice": {
                        "contact_id": customer_id,
                        "invoice_number": num,
                        "issue_date": "2026-04-01",
                        "due_date": "2026-05-01",
                        "invoice_lines_attributes": [
                            { "description": "Consulting", "quantity": 1, "unit_price_cents": price }
                        ]
                    }
                })),
            )
            .await;
        assert_eq!(s, StatusCode::CREATED);
        let id = inv["data"]["id"].as_str().unwrap().to_owned();
        let (s, _) = fx
            .http(Method::POST, &format!("/api/v1/books/invoices/{id}/post_invoice"), None)
            .await;
        assert_eq!(s, StatusCode::OK);
        invoice_ids.push(id);
    }
    assert_eq!(fx.account_balance(fx.ar_id).await, 45000);

    // 1. Standard payment create + apply (posts Dr Clearing / Cr AR) + over-apply refusal + void.
    let (s, p1) = fx
        .req(
            Method::POST,
            "/api/v1/books/payments",
            Some(&fx.key),
            &[("idempotency-key", "idem-pay-1")],
            Some(json!({
                "payment": {
                    "contact_id": customer_id,
                    "payment_reference": "ACH-9001",
                    "method": "ach",
                    "received_at": "2026-04-05",
                    "amount_cents": 20000,
                    "external_id": "ext_pay_1"
                }
            })),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{p1}");
    let p1_id = p1["data"]["id"].as_str().unwrap().to_owned();

    // Lookup by external_id.
    let (s, by_ext) = fx
        .http(Method::GET, "/api/v1/books/payments/by_external_id/ext_pay_1", None)
        .await;
    assert_eq!(s, StatusCode::OK, "{by_ext}");
    assert_eq!(by_ext["data"]["id"], p1_id);

    // Over-applying returns 409 PAYMENT_OVER_APPLIED.
    let (s, over) = fx
        .http(
            Method::POST,
            &format!("/api/v1/books/payments/{p1_id}/apply"),
            Some(json!({
                "applications": [{ "invoice_id": invoice_ids[1], "amount_cents": 25000 }]
            })),
        )
        .await;
    assert_eq!(s, StatusCode::CONFLICT, "{over}");
    assert_eq!(over["error"]["code"], "PAYMENT_OVER_APPLIED");

    // Exact apply to invoice 1 ($200) -> posts Dr Clearing 20000 / Cr AR 20000.
    let (s, applied) = fx
        .http(
            Method::POST,
            &format!("/api/v1/books/payments/{p1_id}/apply"),
            Some(json!({
                "applications": [{ "invoice_id": invoice_ids[0], "amount_cents": 20000 }]
            })),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{applied}");
    assert_eq!(applied["data"]["unapplied_cents"], 0);
    assert_eq!(applied["data"]["applications"].as_array().unwrap().len(), 1);
    assert_eq!(fx.account_balance(fx.clearing_id).await, 20000);
    assert_eq!(fx.account_balance(fx.ar_id).await, 25000);
    assert_eq!(fx.account_balance(fx.bank_id).await, 0);

    // Void payment 1 -> voids application, restores invoice balance, AND reverses posted GL entry!
    let (s, voided) = fx
        .http(Method::POST, &format!("/api/v1/books/payments/{p1_id}/void"), None)
        .await;
    assert_eq!(s, StatusCode::OK, "{voided}");
    assert_eq!(voided["data"]["status"], "void");
    assert_eq!(fx.account_balance(fx.clearing_id).await, 0);
    assert_eq!(fx.account_balance(fx.ar_id).await, 45000);

    let (_, inv1_after_void) = fx
        .http(Method::GET, &format!("/api/v1/books/invoices/{}", invoice_ids[0]), None)
        .await;
    assert_eq!(inv1_after_void["data"]["balance_due_cents"], 20000);

    // Voiding again -> 409 VALIDATION_ERROR.
    let (s, again) = fx
        .http(Method::POST, &format!("/api/v1/books/payments/{p1_id}/void"), None)
        .await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert_eq!(again["error"]["code"], "VALIDATION_ERROR");

    // 2. RecordWithSplit (`gross_amount_cents` provided):
    // Refuses gross != net + fee.
    let (s, bad_sum) = fx
        .http(
            Method::POST,
            "/api/v1/books/payments",
            Some(json!({
                "payment": {
                    "contact_id": customer_id,
                    "method": "card",
                    "received_at": "2026-04-06",
                    "amount_cents": 24000,
                    "gross_amount_cents": 25000,
                    "fee_cents": 750,
                    "fee_account_id": fx.fee_account_id
                }
            })),
        )
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{bad_sum}");
    assert_eq!(bad_sum["error"]["code"], "VALIDATION_ERROR");

    // Refuses fee > 0 without fee_account_id.
    let (s, no_fee_acct) = fx
        .http(
            Method::POST,
            "/api/v1/books/payments",
            Some(json!({
                "payment": {
                    "contact_id": customer_id,
                    "method": "card",
                    "received_at": "2026-04-06",
                    "amount_cents": 24250,
                    "gross_amount_cents": 25000,
                    "fee_cents": 750
                }
            })),
        )
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{no_fee_acct}");
    assert_eq!(no_fee_acct["error"]["code"], "VALIDATION_ERROR");

    // Refuses a pending split payment: it would post to the ledger before it is confirmed.
    let (s, pending_split) = fx
        .http(
            Method::POST,
            "/api/v1/books/payments",
            Some(json!({
                "payment": {
                    "contact_id": customer_id,
                    "method": "card",
                    "received_at": "2026-04-06",
                    "status": "pending",
                    "amount_cents": 24250,
                    "gross_amount_cents": 25000,
                    "fee_cents": 750,
                    "fee_account_id": fx.fee_account_id
                }
            })),
        )
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{pending_split}");
    assert_eq!(pending_split["error"]["code"], "VALIDATION_ERROR");
    assert_eq!(fx.account_balance(fx.clearing_id).await, 0);

    // Valid split payment: gross 25000 = net 24250 + fee 750, applied to invoice 2 ($250).
    let (s, split) = fx
        .req(
            Method::POST,
            "/api/v1/books/payments",
            Some(&fx.key),
            &[("idempotency-key", "idem-split-1")],
            Some(json!({
                "payment": {
                    "contact_id": customer_id,
                    "payment_reference": "CARD-7741",
                    "method": "card",
                    "received_at": "2026-04-06",
                    "amount_cents": 24250,
                    "gross_amount_cents": 25000,
                    "fee_cents": 750,
                    "fee_account_id": fx.fee_account_id,
                    "fee_description": "Card gateway fee",
                    "external_id": "ext_split_1",
                    "applications": [
                        { "invoice_id": invoice_ids[1], "amount_cents": 25000 }
                    ]
                }
            })),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{split}");
    assert_eq!(split["data"]["gross_amount_cents"], 25000);
    assert_eq!(split["data"]["fee_cents"], 750);
    assert_eq!(split["data"]["unapplied_cents"], 0);
    assert_eq!(split["data"]["applications"].as_array().unwrap().len(), 1);

    // GL check: Dr Clearing 24250 / Dr Fee 750 / Cr AR 25000 (NEVER straight to Bank!).
    assert_eq!(fx.account_balance(fx.clearing_id).await, 24250);
    assert_eq!(fx.account_balance(fx.fee_account_id).await, 750);
    assert_eq!(fx.account_balance(fx.ar_id).await, 20000);
    assert_eq!(fx.account_balance(fx.bank_id).await, 0);

    // Invoice 2 is paid in full.
    let (_, inv2_show) = fx
        .http(Method::GET, &format!("/api/v1/books/invoices/{}", invoice_ids[1]), None)
        .await;
    assert_eq!(inv2_show["data"]["balance_due_cents"], 0);
    assert_eq!(inv2_show["data"]["payment_applications"].as_array().unwrap().len(), 1);

    // Voiding the split payment reverses Dr Clearing / Dr Fee / Cr AR and restores invoice 2 balance.
    let split_id = split["data"]["id"].as_str().unwrap();
    let (s, split_voided) = fx
        .http(Method::POST, &format!("/api/v1/books/payments/{split_id}/void"), None)
        .await;
    assert_eq!(s, StatusCode::OK, "{split_voided}");
    assert_eq!(split_voided["data"]["status"], "void");
    assert_eq!(fx.account_balance(fx.clearing_id).await, 0);
    assert_eq!(fx.account_balance(fx.fee_account_id).await, 0);
    assert_eq!(fx.account_balance(fx.ar_id).await, 45000);
    let (_, inv2_after_void) = fx
        .http(Method::GET, &format!("/api/v1/books/invoices/{}", invoice_ids[1]), None)
        .await;
    assert_eq!(inv2_after_void["data"]["balance_due_cents"], 25000);

    // Split payment with fee_cents == 0 needs no fee_account_id and can be unapplied.
    let (s, zero_fee_split) = fx
        .http(
            Method::POST,
            "/api/v1/books/payments",
            Some(json!({
                "payment": {
                    "contact_id": customer_id,
                    "payment_reference": "CARD-7742",
                    "method": "card",
                    "received_at": "2026-04-07",
                    "amount_cents": 15000,
                    "gross_amount_cents": 15000,
                    "fee_cents": 0,
                    "external_id": "ext_split_zero_fee"
                }
            })),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{zero_fee_split}");
    assert_eq!(fx.account_balance(fx.clearing_id).await, 15000);
    assert_eq!(fx.account_balance(fx.ar_id).await, 30000);

    // 3. Payments cursor pagination & filters (status, contact_id, from/to, q, limit bounds).
    let (s, bad_limit) = fx.http(Method::GET, "/api/v1/books/payments?limit=101", None).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(bad_limit["error"]["code"], "VALIDATION_ERROR");

    let (s, listed) = fx
        .http(
            Method::GET,
            &format!("/api/v1/books/payments?contact_id={customer_id}&status=confirmed&from=2026-04-01&to=2026-04-30&q=CARD-7742"),
            None,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{listed}");
    assert_eq!(listed["data"].as_array().unwrap().len(), 1);
    assert_eq!(listed["data"][0]["external_id"], "ext_split_zero_fee");

    let (s, p_page1) = fx.http(Method::GET, "/api/v1/books/payments?limit=2", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(p_page1["data"].as_array().unwrap().len(), 2);
    assert_eq!(p_page1["page"]["has_more"], true);
    let cur = p_page1["page"]["next_cursor"].as_str().unwrap();
    let (s, p_page2) = fx
        .http(
            Method::GET,
            &format!("/api/v1/books/payments?limit=2&after={cur}"),
            None,
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(p_page2["data"].as_array().unwrap().len(), 1);
    assert_eq!(p_page2["page"]["has_more"], false);
    assert!(p_page2["page"]["next_cursor"].is_null());
}

#[tokio::test]
async fn catalog_read_endpoints_account_show_periods_and_segments() {
    let Some(fx) = setup().await else { return };

    // Add a segment type + segment + requirement on revenue account.
    TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "settings.update",
                json!({ "segmentation_enabled": true }),
            )
            .await,
    );
    let st = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "segment_type.create",
                json!({ "name": "Region", "code": "region" }),
            )
            .await,
    );
    let st_id = Uuid::parse_str(st["segment_type"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "segment.create",
                json!({ "segment_type_id": st_id, "name": "West", "code": "west" }),
            )
            .await,
    );
    TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "segment_requirement.set",
                json!({ "account_id": fx.revenue_id, "segment_type_ids": [st_id] }),
            )
            .await,
    );

    // GET /accounts/:id returns account + required_segment_type_ids.
    let (s, acct) = fx
        .http(Method::GET, &format!("/api/v1/books/accounts/{}", fx.revenue_id), None)
        .await;
    assert_eq!(s, StatusCode::OK, "{acct}");
    assert_eq!(acct["data"]["id"], fx.revenue_id.to_string());
    assert_eq!(acct["data"]["required_segment_type_ids"], json!([st_id]));

    // GET /periods and GET /segments.
    let (s, periods) = fx.http(Method::GET, "/api/v1/books/periods", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(periods["ledger_start_date"], "2026-01-01");
    assert!(!periods["data"].as_array().unwrap().is_empty());

    let (s, segs) = fx.http(Method::GET, "/api/v1/books/segments", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(segs["segmentation_enabled"], true);
    assert_eq!(segs["data"].as_array().unwrap().len(), 1);
    assert_eq!(segs["data"][0]["code"], "west");
}

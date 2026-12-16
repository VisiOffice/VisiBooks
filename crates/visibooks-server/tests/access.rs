mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use chrono::{Duration, Utc};
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::Row;
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::permissions::{Permission, Role};
use visibooks_server::Actor;

fn person_id(actor: &Actor) -> Uuid {
    match actor {
        Actor::Person { person_id } => *person_id,
        _ => panic!("expected Actor::Person"),
    }
}

async fn send(app: &TestApp, req: Request<Body>) -> (StatusCode, axum::http::HeaderMap, Value) {
    let res = visibooks_server::router(app.state.clone()).oneshot(req).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, headers, body)
}

async fn get_companies(app: &TestApp, person: &Actor) -> (StatusCode, axum::http::HeaderMap, Value) {
    let req = Request::get("/api/companies")
        .header("x-dev-person", person_id(person).to_string())
        .body(Body::empty())
        .unwrap();
    send(app, req).await
}

async fn post_company(app: &TestApp, person: &Actor, body: Value) -> (StatusCode, Value) {
    let req = Request::post("/api/companies")
        .header("x-dev-person", person_id(person).to_string())
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let (status, _, val) = send(app, req).await;
    (status, val)
}

async fn rest_command_with_key(
    app: &TestApp,
    key: &str,
    company_id: Uuid,
    name: &str,
    input: Value,
) -> (StatusCode, Value) {
    let req = Request::post(format!("/api/companies/{company_id}/commands/{name}"))
        .header("authorization", format!("Bearer {key}"))
        .header("content-type", "application/json")
        .body(Body::from(json!({ "input": input }).to_string()))
        .unwrap();
    let (status, _, val) = send(app, req).await;
    (status, val)
}

async fn mcp_call(app: &TestApp, key: &str, body: Value) -> (StatusCode, Value) {
    let req = Request::post("/mcp")
        .header("authorization", format!("Bearer {key}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let (status, _, val) = send(app, req).await;
    (status, val)
}

#[tokio::test]
async fn companies_endpoints_reject_unsigned_and_agent_requests() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let (_, key) = app
        .agent(c, &owner, &[Permission::Read, Permission::Prepare, Permission::Post])
        .await;

    // Unsigned GET and POST rejected without leaking companies.
    let (s, _, body) = send(&app, Request::get("/api/companies").body(Body::empty()).unwrap()).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert!(body.get("companies").is_none());

    let (s, _, _) = send(
        &app,
        Request::post("/api/companies")
            .header("content-type", "application/json")
            .body(Body::from(json!({ "name": "Unauth Co" }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // Agent key cannot list or create companies.
    let (s, _, body) = send(
        &app,
        Request::get("/api/companies")
            .header("authorization", format!("Bearer {key}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert!(body.get("companies").is_none());

    let (s, _, _) = send(
        &app,
        Request::post("/api/companies")
            .header("authorization", format!("Bearer {key}"))
            .header("content-type", "application/json")
            .body(Body::from(json!({ "name": "Bot Co" }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn create_and_list_companies_with_capabilities_and_revision() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let alice = app.person("Alice").await;
    let bob = app.person("Bob").await;

    // Initially empty list with no-store cache header and 64-char hex revision.
    let (status, headers, empty_list) = get_companies(&app, &alice).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
    assert_eq!(empty_list["companies"].as_array().unwrap().len(), 0);
    let rev0 = empty_list["revision"].as_str().unwrap().to_owned();
    assert_eq!(rev0.len(), 64);
    assert!(rev0.chars().all(|c| c.is_ascii_hexdigit()));

    // Create a company with defaults.
    let (status, created) = post_company(&app, &alice, json!({ "name": "  Acme LLC  " })).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(created["company"]["name"], "Acme LLC");
    assert_eq!(created["company"]["base_currency"], "USD");
    assert_eq!(created["company"]["fiscal_year_start_month"], 1);
    assert_eq!(created["role"], "owner");
    assert_eq!(
        created["permissions"],
        json!({ "read": true, "prepare": true, "post": true, "control": true, "admin": true })
    );
    let c1: Uuid = created["company"]["id"].as_str().unwrap().parse().unwrap();

    // Event log records company.created for the new company.
    let events = TestApp::ok(app.run(&alice, c1, "event.list", empty()).await);
    assert_eq!(events["events"][0]["kind"], "company.created");

    // Create another company with custom currency & fiscal year start, plus a same-name twin.
    let (status, c2_res) = post_company(
        &app,
        &alice,
        json!({ "name": "Same Name", "base_currency": "EUR", "fiscal_year_start_month": 7 }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(c2_res["company"]["base_currency"], "EUR");
    assert_eq!(c2_res["company"]["fiscal_year_start_month"], 7);

    let (status, c3_res) = post_company(&app, &alice, json!({ "name": "Same Name" })).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_ne!(c2_res["company"]["id"], c3_res["company"]["id"]);

    // Alice sees all 3; Bob sees 0.
    let (status, _, alice_list) = get_companies(&app, &alice).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(alice_list["companies"].as_array().unwrap().len(), 3);
    let rev1 = alice_list["revision"].as_str().unwrap().to_owned();
    assert_ne!(rev1, rev0);

    let (_, _, bob_list) = get_companies(&app, &bob).await;
    assert_eq!(bob_list["companies"].as_array().unwrap().len(), 0);

    // Grant Bob viewer on c1; Bob sees it with viewer capabilities, then upgrade & verify revision changes.
    TestApp::ok(
        app.run(
            &alice,
            c1,
            "grant.set",
            json!({ "person_id": person_id(&bob), "role": "viewer" }),
        )
        .await,
    );
    let (_, _, bob_viewer) = get_companies(&app, &bob).await;
    assert_eq!(bob_viewer["companies"].as_array().unwrap().len(), 1);
    assert_eq!(bob_viewer["companies"][0]["role"], "viewer");
    assert_eq!(
        bob_viewer["companies"][0]["permissions"],
        json!({ "read": true, "prepare": false, "post": false, "control": false, "admin": false })
    );
    let bob_rev1 = bob_viewer["revision"].as_str().unwrap().to_owned();

    TestApp::ok(
        app.run(
            &alice,
            c1,
            "grant.set",
            json!({ "person_id": person_id(&bob), "role": "accountant" }),
        )
        .await,
    );
    let (_, _, bob_acct) = get_companies(&app, &bob).await;
    assert_eq!(bob_acct["companies"][0]["role"], "accountant");
    assert_eq!(
        bob_acct["companies"][0]["permissions"],
        json!({ "read": true, "prepare": true, "post": true, "control": true, "admin": false })
    );
    assert_ne!(bob_acct["revision"].as_str().unwrap(), bob_rev1);
}

#[tokio::test]
async fn create_company_validates_input_and_person() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let alice = app.person("Alice").await;

    for bad in [
        json!({ "name": "   " }),
        json!({ "name": "x".repeat(201) }),
        json!({ "name": "Co", "base_currency": "usd" }),
        json!({ "name": "Co", "base_currency": "US" }),
        json!({ "name": "Co", "fiscal_year_start_month": 0 }),
        json!({ "name": "Co", "fiscal_year_start_month": 13 }),
        json!({ "name": "Co", "unknown": 1 }),
    ] {
        let (status, _) = post_company(&app, &alice, bad).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }

    // Unknown person UUID is rejected with 403, not 500.
    let ghost = Actor::Person {
        person_id: Uuid::new_v4(),
    };
    let (status, body) = post_company(&app, &ghost, json!({ "name": "Ghost Co" })).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "forbidden");
}

#[tokio::test]
async fn grant_roles_are_enforced_per_role() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let admin = app.person("Admin").await;
    let accountant = app.person("Accountant").await;
    let viewer = app.person("Viewer").await;
    let stranger = app.person("Stranger").await;
    let newcomer = app.person("Newcomer").await;
    let c = app.company(&owner).await;

    app.grant(c, &admin, Role::Admin).await;
    app.grant(c, &accountant, Role::Accountant).await;
    app.grant(c, &viewer, Role::Viewer).await;

    // Stranger gets not_found on all commands.
    for (cmd, input) in [
        ("company.get", empty()),
        ("grant.list", empty()),
        ("agent_key.list", empty()),
    ] {
        assert_eq!(code(app.run(&stranger, c, cmd, input).await), "not_found");
    }

    // Viewer and Accountant can read company.get and event.list, but are forbidden on admin commands.
    for actor in [&viewer, &accountant] {
        let info = TestApp::ok(app.run(actor, c, "company.get", empty()).await);
        assert_eq!(info["access"]["permissions"]["read"], true);
        assert_eq!(info["access"]["permissions"]["admin"], false);
        TestApp::ok(app.run(actor, c, "event.list", empty()).await);

        assert_eq!(code(app.run(actor, c, "grant.list", empty()).await), "forbidden");
        assert_eq!(
            code(
                app.run(
                    actor,
                    c,
                    "grant.set",
                    json!({ "person_id": person_id(&newcomer), "role": "viewer" })
                )
                .await
            ),
            "forbidden"
        );
        assert_eq!(
            code(
                app.run(actor, c, "grant.remove", json!({ "person_id": person_id(&viewer) }))
                    .await
            ),
            "forbidden"
        );
        assert_eq!(code(app.run(actor, c, "agent_key.list", empty()).await), "forbidden");
        assert_eq!(
            code(
                app.run(
                    actor,
                    c,
                    "agent_key.create",
                    json!({ "name": "bot", "scopes": ["read"] })
                )
                .await
            ),
            "forbidden"
        );
    }

    // Admin can list/set/remove non-owner grants, but cannot grant owner or alter/remove an owner.
    let listed = TestApp::ok(app.run(&admin, c, "grant.list", empty()).await);
    assert_eq!(listed["grants"].as_array().unwrap().len(), 4);

    TestApp::ok(
        app.run(
            &admin,
            c,
            "grant.set",
            json!({ "person_id": person_id(&newcomer), "role": "accountant" }),
        )
        .await,
    );
    assert_eq!(
        code(
            app.run(
                &admin,
                c,
                "grant.set",
                json!({ "person_id": person_id(&newcomer), "role": "owner" })
            )
            .await
        ),
        "owner_required"
    );
    assert_eq!(
        code(
            app.run(
                &admin,
                c,
                "grant.set",
                json!({ "person_id": person_id(&owner), "role": "admin" })
            )
            .await
        ),
        "owner_required"
    );
    assert_eq!(
        code(
            app.run(&admin, c, "grant.remove", json!({ "person_id": person_id(&owner) }))
                .await
        ),
        "owner_required"
    );
    TestApp::ok(
        app.run(&admin, c, "grant.remove", json!({ "person_id": person_id(&newcomer) }))
            .await,
    );
}

#[tokio::test]
async fn grants_refuse_removing_or_demoting_last_owner_and_enforce_downgrades() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let alice = app.person("Alice").await;
    let bob = app.person("Bob").await;
    let c = app.company(&alice).await;

    // Sole owner cannot remove or demote themselves.
    assert_eq!(
        code(
            app.run(&alice, c, "grant.remove", json!({ "person_id": person_id(&alice) }))
                .await
        ),
        "last_owner"
    );
    assert_eq!(
        code(
            app.run(
                &alice,
                c,
                "grant.set",
                json!({ "person_id": person_id(&alice), "role": "admin" })
            )
            .await
        ),
        "last_owner"
    );

    // Promote Bob to owner -> now Alice can demote herself to admin, or remove Bob.
    let set_res = TestApp::ok(
        app.run(
            &alice,
            c,
            "grant.set",
            json!({ "person_id": person_id(&bob), "role": "owner" }),
        )
        .await,
    );
    assert_eq!(set_res["grant"]["role"], "owner");
    assert!(!set_res["event_ids"].as_array().unwrap().is_empty());

    // Setting the same role again is no_change.
    assert_eq!(
        code(
            app.run(
                &alice,
                c,
                "grant.set",
                json!({ "person_id": person_id(&bob), "role": "owner" })
            )
            .await
        ),
        "no_change"
    );

    // Nonexistent person is not_found.
    assert_eq!(
        code(
            app.run(
                &alice,
                c,
                "grant.set",
                json!({ "person_id": Uuid::new_v4(), "role": "viewer" })
            )
            .await
        ),
        "not_found"
    );

    // Alice demotes herself to viewer (Bob is still owner).
    TestApp::ok(
        app.run(
            &alice,
            c,
            "grant.set",
            json!({ "person_id": person_id(&alice), "role": "viewer" }),
        )
        .await,
    );

    // Downgrade takes effect immediately: Alice can no longer rename or manage grants.
    assert_eq!(
        code(app.run(&alice, c, "company.rename", json!({ "name": "Blocked" })).await),
        "forbidden"
    );
    assert_eq!(code(app.run(&alice, c, "grant.list", empty()).await), "forbidden");

    // Bob is now the sole owner and cannot remove himself.
    assert_eq!(
        code(
            app.run(&bob, c, "grant.remove", json!({ "person_id": person_id(&bob) }))
                .await
        ),
        "last_owner"
    );

    // Previewing grant.remove does not remove Alice.
    let preview = TestApp::ok(
        app.preview(&bob, c, "grant.remove", json!({ "person_id": person_id(&alice) }))
            .await,
    );
    assert_eq!(preview["preview"], true);
    TestApp::ok(app.run(&alice, c, "company.get", empty()).await);

    // Committing grant.remove revokes Alice's access immediately.
    let removed = TestApp::ok(
        app.run(&bob, c, "grant.remove", json!({ "person_id": person_id(&alice) }))
            .await,
    );
    assert_eq!(removed["removed"]["role"], "viewer");
    assert_eq!(code(app.run(&alice, c, "company.get", empty()).await), "not_found");
    let (_, _, alice_companies) = get_companies(&app, &alice).await;
    assert_eq!(alice_companies["companies"].as_array().unwrap().len(), 0);

    // Removing again returns not_found.
    assert_eq!(
        code(
            app.run(&bob, c, "grant.remove", json!({ "person_id": person_id(&alice) }))
                .await
        ),
        "not_found"
    );
}

#[tokio::test]
async fn agent_key_lifecycle_hashing_scopes_and_isolation() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c_a = app.company(&owner).await;
    let c_b = app.company(&owner).await;

    // Invalid scopes & inputs refused.
    for bad in [
        json!({ "name": "k", "scopes": [] }),
        json!({ "name": "k", "scopes": ["admin"] }),
        json!({ "name": "k", "scopes": ["control"] }),
        json!({ "name": "k", "scopes": ["read", "admin"] }),
        json!({ "name": "k", "scopes": ["bogus"] }),
        json!({ "name": "   ", "scopes": ["read"] }),
        json!({ "name": "x".repeat(121), "scopes": ["read"] }),
        json!({ "name": "k", "scopes": ["read"], "extra": true }),
    ] {
        assert_eq!(
            code(app.run(&owner, c_a, "agent_key.create", bad).await),
            "invalid_input"
        );
    }

    // Create a key with deduplicated scopes.
    let created = TestApp::ok(
        app.run(
            &owner,
            c_a,
            "agent_key.create",
            json!({ "name": "  Nightly Bot  ", "scopes": ["post", "read", "post"] }),
        )
        .await,
    );
    let raw_key = created["raw_key"].as_str().unwrap().to_owned();
    assert!(raw_key.starts_with("vbk_"));
    assert_eq!(created["agent_key"]["name"], "Nightly Bot");
    assert_eq!(created["agent_key"]["scopes"], json!(["read", "post"]));
    assert!(created["agent_key"]["revoked_at"].is_null());
    let key_id: Uuid = created["agent_key"]["id"].as_str().unwrap().parse().unwrap();

    // Only the SHA-256 hash is stored in Postgres (raw key never stored).
    let stored_hash: Vec<u8> = sqlx::query("SELECT key_hash FROM agent_keys WHERE id = $1")
        .bind(key_id)
        .fetch_one(app.store.pool())
        .await
        .unwrap()
        .get("key_hash");
    assert_eq!(stored_hash, visibooks_server::auth::hash_key(&raw_key));
    assert_ne!(stored_hash, raw_key.as_bytes());

    // agent_key.list never exposes raw_key or key_hash, and is scoped to c_a.
    let list_a = TestApp::ok(app.run(&owner, c_a, "agent_key.list", empty()).await);
    assert_eq!(list_a["agent_keys"].as_array().unwrap().len(), 1);
    assert!(list_a["agent_keys"][0].get("raw_key").is_none());
    assert!(list_a["agent_keys"][0].get("key_hash").is_none());

    let list_b = TestApp::ok(app.run(&owner, c_b, "agent_key.list", empty()).await);
    assert_eq!(list_b["agent_keys"].as_array().unwrap().len(), 0);

    // Event log never contains the raw key.
    let events = TestApp::ok(app.run(&owner, c_a, "event.list", empty()).await);
    let events_json = events.to_string();
    assert!(!events_json.contains(&raw_key));
    assert_eq!(events["events"][0]["kind"], "agent_key.created");

    // Raw key works against c_a via REST and MCP, but not against c_b.
    let (status, res) = rest_command_with_key(&app, &raw_key, c_a, "company.get", empty()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(res["company"]["id"], c_a.to_string());

    let (status, res) = rest_command_with_key(&app, &raw_key, c_b, "company.get", empty()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(res["error"]["code"], "forbidden");

    // Agent cannot call any grant.* or agent_key.* commands, and MCP hides them all.
    let (_, mcp_tools) = mcp_call(
        &app,
        &raw_key,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
    )
    .await;
    let tool_names: Vec<&str> = mcp_tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(tool_names.contains(&"list_entities"));
    for hidden in [
        "grant_list",
        "grant_set",
        "grant_remove",
        "agent_key_list",
        "agent_key_create",
        "agent_key_revoke",
    ] {
        assert!(!tool_names.contains(&hidden), "{hidden} must be hidden from agents");
    }

    let (s, err) = rest_command_with_key(
        &app,
        &raw_key,
        c_a,
        "agent_key.create",
        json!({ "name": "escalate", "scopes": ["read"] }),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(err["error"]["code"], "person_only");

    let (s, err) = rest_command_with_key(&app, &raw_key, c_a, "agent_key.list", empty()).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(err["error"]["code"], "forbidden");

    let (s, err) = rest_command_with_key(&app, &raw_key, c_a, "grant.list", empty()).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(err["error"]["code"], "forbidden");

    // Key without `read` scope (prepare-only) is refused on company.get and sees no read tools in MCP.
    let prepare_only = TestApp::ok(
        app.run(
            &owner,
            c_a,
            "agent_key.create",
            json!({ "name": "Prepare Only", "scopes": ["prepare"] }),
        )
        .await,
    );
    let prepare_key = prepare_only["raw_key"].as_str().unwrap().to_owned();
    let (s, err) = rest_command_with_key(&app, &prepare_key, c_a, "company.get", empty()).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(err["error"]["code"], "forbidden");

    // Cross-company revoke is refused with not_found.
    assert_eq!(
        code(
            app.run(&owner, c_b, "agent_key.revoke", json!({ "key_id": key_id }))
                .await
        ),
        "not_found"
    );

    // Previewing revoke does not disable the key.
    let rev_preview = TestApp::ok(
        app.preview(&owner, c_a, "agent_key.revoke", json!({ "key_id": key_id }))
            .await,
    );
    assert_eq!(rev_preview["preview"], true);
    let (s, _) = rest_command_with_key(&app, &raw_key, c_a, "company.get", empty()).await;
    assert_eq!(s, StatusCode::OK);

    // Advance clock and commit revoke -> revoked_at matches cx.now, key stops working immediately.
    let revoke_time = app.now() + Duration::hours(2);
    app.set_now(revoke_time);
    let revoked = TestApp::ok(
        app.run(&owner, c_a, "agent_key.revoke", json!({ "key_id": key_id }))
            .await,
    );
    let revoked_at: chrono::DateTime<Utc> = serde_json::from_value(revoked["agent_key"]["revoked_at"].clone()).unwrap();
    assert_eq!(revoked_at, revoke_time);

    // Revoking again returns no_change.
    assert_eq!(
        code(
            app.run(&owner, c_a, "agent_key.revoke", json!({ "key_id": key_id }))
                .await
        ),
        "no_change"
    );

    // Revoked key is immediately rejected on REST and MCP.
    let (s, _) = rest_command_with_key(&app, &raw_key, c_a, "company.get", empty()).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = mcp_call(
        &app,
        &raw_key,
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // Default agent_key.list omits revoked keys; include_revoked: true shows them.
    let active = TestApp::ok(app.run(&owner, c_a, "agent_key.list", empty()).await);
    assert_eq!(active["agent_keys"].as_array().unwrap().len(), 1);
    assert_eq!(active["agent_keys"][0]["name"], "Prepare Only");

    let all = TestApp::ok(
        app.run(&owner, c_a, "agent_key.list", json!({ "include_revoked": true }))
            .await,
    );
    assert_eq!(all["agent_keys"].as_array().unwrap().len(), 2);
}

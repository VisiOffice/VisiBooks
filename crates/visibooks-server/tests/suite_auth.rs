mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::header::{ACCEPT, AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, COOKIE, LOCATION, ORIGIN, SET_COOKIE};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD as BASE64_STD, URL_SAFE_NO_PAD};
use chrono::{Duration, SubsecRound, Utc};
use common::TestApp;
use http_body_util::BodyExt;
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use rsa::RsaPrivateKey;
use rsa::pkcs1::EncodeRsaPrivateKey;
use rsa::traits::PublicKeyParts;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sqlx::Row;
use tokio::net::TcpListener;
use tower::ServiceExt;
use url::Url;
use uuid::Uuid;
use visibooks_domain::permissions::Permission;
use visibooks_server::auth::{
    self, DEFAULT_APP_ACCESS_CLAIM, DEFAULT_APP_KEY, IdentityResolutionError, SuiteAuthConfig,
};
use visibooks_server::entitlement::{
    AlwaysEntitled, Entitlement, EntitlementError, EntitlementInfo, EntitlementStatus, Plan, SuiteEntitlement,
};
use visibooks_store::access::{self, PersonResolution, RAILS_IMPORT_ISSUER};
use webauth::{Identity, PgStore, Session, SessionStore};

const TEST_ISSUER_CLIENT_ID: &str = "vgc_test_client";
const TEST_ISSUER_CLIENT_SECRET: &str = "test-client-secret";
const TEST_PUBLIC_ORIGIN: &str = "http://127.0.0.1:8090";

async fn send(app: &TestApp, req: Request<Body>) -> (StatusCode, HeaderMap, Value) {
    let res = visibooks_server::router(app.state.clone()).oneshot(req).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, headers, body)
}

/// Computes the exact session ID hash `webauth` stores in `webauth_sessions`.
fn webauth_session_id(raw_cookie: &str) -> String {
    let digest = Sha256::digest(format!("session:{raw_cookie}").as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

/// Starts a minimal OIDC discovery server on loopback so `webauth::Auth::new`
/// completes discovery cleanly in tests.
async fn start_stub_oidc_issuer() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let issuer = format!("http://{addr}");
    let issuer_for_route = issuer.clone();
    let router = Router::new().route(
        "/.well-known/openid-configuration",
        get(move || {
            let iss = issuer_for_route.clone();
            async move {
                axum::Json(json!({
                    "issuer": iss,
                    "authorization_endpoint": format!("{iss}/oidc/authorize"),
                    "token_endpoint": format!("{iss}/oidc/token"),
                    "jwks_uri": format!("{iss}/oidc/jwks"),
                    "response_types_supported": ["code"],
                    "subject_types_supported": ["public"],
                    "id_token_signing_alg_values_supported": ["RS256"],
                    "code_challenge_methods_supported": ["S256"],
                    "token_endpoint_auth_methods_supported": ["client_secret_basic"],
                }))
            }
        }),
    );
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    issuer
}

async fn setup_webauth(app: &mut TestApp) -> (String, PgStore, webauth::Auth) {
    let issuer = start_stub_oidc_issuer().await;
    // Align app clock to real UTC because webauth::PgStore::get compares `expires_at > now()`.
    app.state.clock = Arc::new(Utc::now);
    let auth = auth::init_suite_auth(
        SuiteAuthConfig {
            issuer: issuer.clone(),
            client_id: TEST_ISSUER_CLIENT_ID.into(),
            client_secret: TEST_ISSUER_CLIENT_SECRET.into(),
            public_origin: TEST_PUBLIC_ORIGIN.into(),
            production: false,
            suite_sign_out: false,
            app_access_claim: DEFAULT_APP_ACCESS_CLAIM.into(),
            app_key: DEFAULT_APP_KEY.into(),
            admin_console_url: None,
        },
        app.store.clone(),
        app.state.clock.clone(),
    )
    .await
    .expect("init_suite_auth");
    app.state.webauth = Some(auth.clone());
    let pg_store = PgStore::new(app.store.pool().clone());
    (issuer, pg_store, auth)
}

async fn insert_stub_session(pg_store: &PgStore, raw_cookie: &str, identity: Identity, expires: chrono::DateTime<Utc>) {
    let now = Utc::now().trunc_subsecs(6);
    let session = Session {
        id: webauth_session_id(raw_cookie),
        identity,
        sid: format!("sid-{}", Uuid::new_v4()),
        created: now - Duration::minutes(1),
        expires: expires.trunc_subsecs(6),
    };
    pg_store.put(&session).await.expect("put stub session");
}

#[tokio::test]
async fn person_linking_creates_links_unique_import_and_refuses_ambiguous() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let issuer = "https://suite.example.test";
    let now = app.now();

    // 1. First sign-in with no imported person creates a new person.
    let new_email = format!("brand-new-{}@example.test", Uuid::new_v4());
    let new_sub = format!("sub-new-{}", Uuid::new_v4());
    let created = auth::resolve_identity(
        &app.store,
        &Identity {
            issuer: issuer.into(),
            subject: new_sub.clone(),
            email: new_email.clone(),
            name: "New User".into(),
            apps: None,
        },
        now,
    )
    .await
    .unwrap();
    assert_eq!(created.outcome, PersonResolution::Created);
    assert_eq!(created.person.issuer, issuer);
    assert_eq!(created.person.subject, new_sub);
    assert_eq!(created.person.email, new_email);
    assert_eq!(created.person.name, "New User");

    // Repeat sign-in resolves by (issuer, subject), preserves id, refreshes email,
    // and keeps existing name when incoming name is blank.
    let updated_email = format!("brand-new-renamed-{}@example.test", Uuid::new_v4());
    let again = auth::resolve_identity(
        &app.store,
        &Identity {
            issuer: issuer.into(),
            subject: new_sub.clone(),
            email: updated_email.clone(),
            name: String::new(),
            apps: None,
        },
        now,
    )
    .await
    .unwrap();
    assert_eq!(again.outcome, PersonResolution::Existing);
    assert_eq!(again.person.id, created.person.id);
    assert_eq!(again.person.email, updated_email);
    assert_eq!(again.person.name, "New User");

    // 2. Unique rails-import match (case-insensitive) links once, keeping id and grants.
    let import_email_mixed = format!("Alice.Import.{}@Example.TEST", Uuid::new_v4());
    let import_email_lower = import_email_mixed.to_ascii_lowercase();
    let mut tx = app.store.begin_unscoped().await.unwrap();
    let imported = access::upsert_person(
        &mut tx,
        RAILS_IMPORT_ISSUER,
        &format!("rails-{}", Uuid::new_v4()),
        &import_email_mixed,
        "Alice Imported",
        now,
    )
    .await
    .unwrap();
    let company = access::create_company(&mut tx, "Imported Books", imported.id, now)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let linked_sub = format!("sub-alice-{}", Uuid::new_v4());
    let linked = auth::resolve_identity(
        &app.store,
        &Identity {
            issuer: issuer.into(),
            subject: linked_sub.clone(),
            email: import_email_lower.clone(),
            name: "Alice Suite".into(),
            apps: None,
        },
        now,
    )
    .await
    .unwrap();
    assert_eq!(linked.outcome, PersonResolution::LinkedFromImport);
    assert_eq!(linked.person.id, imported.id);
    assert_eq!(linked.person.issuer, issuer);
    assert_eq!(linked.person.subject, linked_sub);
    assert_eq!(linked.person.email, import_email_lower);
    assert_eq!(linked.person.name, "Alice Suite");

    // Grants on the imported person survived linking intact.
    let mut tx = app.store.begin_unscoped().await.unwrap();
    let companies = access::companies_for(&mut tx, linked.person.id).await.unwrap();
    tx.rollback().await.ok();
    assert_eq!(companies.len(), 1);
    assert_eq!(companies[0].0.id, company.id);

    // Subsequent sign-in resolves directly by (issuer, subject) even if another
    // rails-import row with the same email is later created.
    let mut tx = app.store.begin_unscoped().await.unwrap();
    access::upsert_person(
        &mut tx,
        RAILS_IMPORT_ISSUER,
        &format!("rails-late-{}", Uuid::new_v4()),
        &import_email_lower,
        "Late Duplicate",
        now,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let subsequent = auth::resolve_identity(
        &app.store,
        &Identity {
            issuer: issuer.into(),
            subject: linked_sub.clone(),
            email: import_email_lower.clone(),
            name: "Alice Suite".into(),
            apps: None,
        },
        now,
    )
    .await
    .unwrap();
    assert_eq!(subsequent.outcome, PersonResolution::Existing);
    assert_eq!(subsequent.person.id, imported.id);

    // 3. Ambiguous rails-import match (2+ rows share email) is refused without
    // modifying existing rows or inserting a new person.
    let dup_email = format!("dup-{}@example.test", Uuid::new_v4());
    let mut tx = app.store.begin_unscoped().await.unwrap();
    let imp_a = access::upsert_person(
        &mut tx,
        RAILS_IMPORT_ISSUER,
        &format!("rails-a-{}", Uuid::new_v4()),
        &dup_email,
        "Dup A",
        now,
    )
    .await
    .unwrap();
    let imp_b = access::upsert_person(
        &mut tx,
        RAILS_IMPORT_ISSUER,
        &format!("rails-b-{}", Uuid::new_v4()),
        &dup_email.to_ascii_uppercase(),
        "Dup B",
        now,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let dup_sub = format!("sub-dup-{}", Uuid::new_v4());
    let err = auth::resolve_identity(
        &app.store,
        &Identity {
            issuer: issuer.into(),
            subject: dup_sub.clone(),
            email: dup_email.clone(),
            name: "Dup Suite".into(),
            apps: None,
        },
        now,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, IdentityResolutionError::AmbiguousEmail { matches: 2 }));

    // Neither imported row was modified and no new row was created for dup_sub.
    let mut tx = app.store.begin_unscoped().await.unwrap();
    assert_eq!(
        access::get_person(&mut tx, imp_a.id).await.unwrap().unwrap().issuer,
        RAILS_IMPORT_ISSUER
    );
    assert_eq!(
        access::get_person(&mut tx, imp_b.id).await.unwrap().unwrap().issuer,
        RAILS_IMPORT_ISSUER
    );
    let suite_count: i64 = sqlx::query("SELECT count(*) AS n FROM people WHERE issuer = $1 AND subject = $2")
        .bind(issuer)
        .bind(&dup_sub)
        .fetch_one(&mut *tx)
        .await
        .unwrap()
        .get("n");
    tx.rollback().await.ok();
    assert_eq!(suite_count, 0);

    // 4. Non-imported person with the same email is never linked; a separate person is created.
    let shared_email = format!("shared-{}@example.test", Uuid::new_v4());
    let mut tx = app.store.begin_unscoped().await.unwrap();
    let other_issuer_person = access::upsert_person(
        &mut tx,
        "https://other-issuer.example.test",
        &format!("sub-other-{}", Uuid::new_v4()),
        &shared_email,
        "Other Issuer",
        now,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let separate = auth::resolve_identity(
        &app.store,
        &Identity {
            issuer: issuer.into(),
            subject: format!("sub-sep-{}", Uuid::new_v4()),
            email: shared_email,
            name: "Separate Suite".into(),
            apps: None,
        },
        now,
    )
    .await
    .unwrap();
    assert_eq!(separate.outcome, PersonResolution::Created);
    assert_ne!(separate.person.id, other_issuer_person.id);

    // 5. Blank email never links to a blank-email rails-import row.
    let mut tx = app.store.begin_unscoped().await.unwrap();
    let blank_import = access::upsert_person(
        &mut tx,
        RAILS_IMPORT_ISSUER,
        &format!("rails-blank-{}", Uuid::new_v4()),
        "",
        "Blank Email Import",
        now,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let blank_suite = auth::resolve_identity(
        &app.store,
        &Identity {
            issuer: issuer.into(),
            subject: format!("sub-blank-{}", Uuid::new_v4()),
            email: "   ".into(),
            name: "Blank Suite".into(),
            apps: None,
        },
        now,
    )
    .await
    .unwrap();
    assert_eq!(blank_suite.outcome, PersonResolution::Created);
    assert_ne!(blank_suite.person.id, blank_import.id);
}

#[tokio::test]
async fn server_without_webauth_omits_auth_routes_and_gates_dev_auth() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let owner_id = match owner {
        visibooks_server::Actor::Person { person_id } => person_id,
        _ => unreachable!(),
    };

    // Auth routes are not mounted when webauth is unset.
    let (status, _, _) = send(&app, Request::get("/api/auth/session").body(Body::empty()).unwrap()).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = send(&app, Request::get("/auth/login").body(Body::empty()).unwrap()).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Dev auth works only when dev_auth is true.
    let (status, _, _) = send(
        &app,
        Request::get("/api/companies")
            .header("x-dev-person", owner_id.to_string())
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    app.state.dev_auth = false;
    let (status, _, _) = send(
        &app,
        Request::get("/api/companies")
            .header("x-dev-person", owner_id.to_string())
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn authenticated_extractor_resolves_stubbed_webauth_pg_session_and_enforces_origin() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    app.state.dev_auth = false;
    let (issuer, pg_store, auth_handle) = setup_webauth(&mut app).await;

    // Verify webauth_sessions migration ran and every company table still has forced RLS.
    let sessions_table: Option<String> = sqlx::query_scalar("SELECT to_regclass('webauth_sessions')::text")
        .fetch_one(app.store.pool())
        .await
        .unwrap();
    assert_eq!(sessions_table.as_deref(), Some("webauth_sessions"));
    let rls_rows = sqlx::query(
        "SELECT c.relname, c.relrowsecurity, c.relforcerowsecurity
         FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE n.nspname = 'public' AND c.relkind = 'r'
           AND EXISTS (SELECT 1 FROM pg_attribute a WHERE a.attrelid = c.oid AND a.attname = 'company_id' AND NOT a.attisdropped)
           AND c.relname NOT IN ('grants', 'agent_keys')",
    )
    .fetch_all(app.store.pool())
    .await
    .unwrap();
    assert!(!rls_rows.is_empty());
    for r in rls_rows {
        assert!(r.get::<bool, _>("relrowsecurity") && r.get::<bool, _>("relforcerowsecurity"));
    }

    // Mounted webauth routes respond cleanly.
    let (status, _, body) = send(&app, Request::get("/api/auth/session").body(Body::empty()).unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["signedIn"], false);
    assert_eq!(body["login"], "/auth/login");

    let (status, headers, _) = send(&app, Request::get("/auth/login").body(Body::empty()).unwrap()).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let loc = headers.get("location").unwrap().to_str().unwrap();
    assert!(loc.starts_with(&format!("{issuer}/oidc/authorize?")));
    assert!(loc.contains("code_challenge_method=S256"));

    // Seed a rails-import person owning a company.
    let linked_email = format!("extractor-link-{}@example.test", Uuid::new_v4());
    let mut tx = app.store.begin_unscoped().await.unwrap();
    let imported = access::upsert_person(
        &mut tx,
        RAILS_IMPORT_ISSUER,
        &format!("rails-ext-{}", Uuid::new_v4()),
        &linked_email,
        "Imported Owner",
        Utc::now(),
    )
    .await
    .unwrap();
    let imported_co = access::create_company(&mut tx, "Legacy Co", imported.id, Utc::now())
        .await
        .unwrap();
    tx.commit().await.unwrap();

    // Stub a live session in Postgres for that person's verified email.
    let raw_cookie = format!("tok-live-{}", Uuid::new_v4());
    let sub = format!("sub-ext-{}", Uuid::new_v4());
    insert_stub_session(
        &pg_store,
        &raw_cookie,
        Identity {
            issuer: issuer.clone(),
            subject: sub.clone(),
            email: linked_email.clone(),
            name: "Linked Owner".into(),
            apps: Some(vec!["books".into()]),
        },
        Utc::now() + Duration::hours(1),
    )
    .await;

    // /api/auth/session sees the signed-in user.
    let (status, _, sess_body) = send(
        &app,
        Request::get("/api/auth/session")
            .header(COOKIE, format!("visi_session={raw_cookie}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(sess_body["signedIn"], true);
    assert_eq!(sess_body["user"]["email"], linked_email);

    // GET /api/companies resolves the stubbed session to Actor::Person, linking
    // the rails-import person and returning their existing company.
    let (status, _, list_body) = send(
        &app,
        Request::get("/api/companies")
            .header(COOKIE, format!("visi_session={raw_cookie}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let companies = list_body["companies"].as_array().unwrap();
    assert_eq!(companies.len(), 1);
    assert_eq!(companies[0]["id"], imported_co.id.to_string());
    assert_eq!(companies[0]["name"], "Legacy Co");

    // Confirm issuer/subject were rewritten on the existing person row.
    let mut tx = app.store.begin_unscoped().await.unwrap();
    let updated_person = access::get_person(&mut tx, imported.id).await.unwrap().unwrap();
    tx.rollback().await.ok();
    assert_eq!(updated_person.issuer, issuer);
    assert_eq!(updated_person.subject, sub);

    // Unsafe cookie-authenticated requests require matching same-origin header.
    let (status, _, err_body) = send(
        &app,
        Request::post("/api/companies")
            .header(COOKIE, format!("visi_session={raw_cookie}"))
            .header("content-type", "application/json")
            .body(Body::from(json!({ "name": "No Origin Co" }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(err_body["error"]["code"], "forbidden_origin");

    let (status, _, err_body) = send(
        &app,
        Request::post("/api/companies")
            .header(COOKIE, format!("visi_session={raw_cookie}"))
            .header(ORIGIN, "http://evil.example")
            .header("content-type", "application/json")
            .body(Body::from(json!({ "name": "Evil Origin Co" }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(err_body["error"]["code"], "forbidden_origin");

    // With matching Origin, POST /api/companies and POST /api/companies/{id}/commands/... succeed.
    let (status, _, created_co) = send(
        &app,
        Request::post("/api/companies")
            .header(COOKIE, format!("visi_session={raw_cookie}"))
            .header(ORIGIN, TEST_PUBLIC_ORIGIN)
            .header("content-type", "application/json")
            .body(Body::from(json!({ "name": "Suite Created Co" }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let new_co_id: Uuid = created_co["company"]["id"].as_str().unwrap().parse().unwrap();

    let (status, _, cmd_res) = send(
        &app,
        Request::post(format!("/api/companies/{new_co_id}/commands/company.get"))
            .header(COOKIE, format!("visi_session={raw_cookie}"))
            .header(ORIGIN, TEST_PUBLIC_ORIGIN)
            .header("content-type", "application/json")
            .body(Body::from(json!({ "input": {} }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cmd_res["company"]["name"], "Suite Created Co");

    // Agent Bearer token still works without cookies or Origin header.
    let owner_actor = visibooks_server::Actor::Person { person_id: imported.id };
    let (_, agent_key) = app.agent(new_co_id, &owner_actor, &[Permission::Read]).await;
    let (status, _, agent_res) = send(
        &app,
        Request::post(format!("/api/companies/{new_co_id}/commands/company.get"))
            .header(AUTHORIZATION, format!("Bearer {agent_key}"))
            .header("content-type", "application/json")
            .body(Body::from(json!({ "input": {} }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(agent_res["company"]["id"], new_co_id.to_string());

    // Ambiguous rails-import email is refused by the extractor with 403 ambiguous_identity.
    let ambig_email = format!("ambig-ext-{}@example.test", Uuid::new_v4());
    let mut tx = app.store.begin_unscoped().await.unwrap();
    access::upsert_person(
        &mut tx,
        RAILS_IMPORT_ISSUER,
        &format!("rails-amb1-{}", Uuid::new_v4()),
        &ambig_email,
        "Ambig 1",
        Utc::now(),
    )
    .await
    .unwrap();
    access::upsert_person(
        &mut tx,
        RAILS_IMPORT_ISSUER,
        &format!("rails-amb2-{}", Uuid::new_v4()),
        &ambig_email,
        "Ambig 2",
        Utc::now(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let ambig_cookie = format!("tok-ambig-{}", Uuid::new_v4());
    insert_stub_session(
        &pg_store,
        &ambig_cookie,
        Identity {
            issuer: issuer.clone(),
            subject: format!("sub-ambig-{}", Uuid::new_v4()),
            email: ambig_email,
            name: "Ambig Suite".into(),
            apps: Some(vec!["books".into()]),
        },
        Utc::now() + Duration::hours(1),
    )
    .await;

    let (status, _, ambig_body) = send(
        &app,
        Request::get("/api/companies")
            .header(COOKIE, format!("visi_session={ambig_cookie}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(ambig_body["error"]["code"], "ambiguous_identity");

    // Expired session and unknown cookie are rejected.
    let expired_cookie = format!("tok-exp-{}", Uuid::new_v4());
    insert_stub_session(
        &pg_store,
        &expired_cookie,
        Identity {
            issuer: issuer.clone(),
            subject: format!("sub-exp-{}", Uuid::new_v4()),
            email: format!("exp-{}@example.test", Uuid::new_v4()),
            name: "Expired".into(),
            apps: Some(vec!["books".into()]),
        },
        Utc::now() - Duration::minutes(5),
    )
    .await;

    let (status, _, _) = send(
        &app,
        Request::get("/api/companies")
            .header(COOKIE, format!("visi_session={expired_cookie}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _, _) = send(
        &app,
        Request::get("/api/companies")
            .header(COOKIE, "visi_session=does-not-exist")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // POST /api/auth/logout deletes the session from Postgres; next call is refused.
    let (status, _, _) = send(
        &app,
        Request::post("/api/auth/logout")
            .header(COOKIE, format!("visi_session={raw_cookie}"))
            .header(ORIGIN, TEST_PUBLIC_ORIGIN)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let (status, _, _) = send(
        &app,
        Request::get("/api/companies")
            .header(COOKIE, format!("visi_session={raw_cookie}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    auth_handle.close().await;
}

// ── Fake full OIDC issuer for app-access sign-in backstop tests ──────────────

#[derive(Clone)]
struct FakeOidcUser {
    subject: String,
    email: String,
    name: String,
    id_token_apps: Option<Vec<String>>,
    userinfo_apps: Option<Vec<String>>,
}

#[derive(Clone)]
struct FakeOidcIssuer {
    url: String,
    kid: String,
    private_der: Vec<u8>,
    n: String,
    e: String,
    state: Arc<Mutex<FakeOidcState>>,
}

struct FakeOidcState {
    client_id: String,
    client_secret: String,
    current_user: FakeOidcUser,
    codes: HashMap<String, (String, String, FakeOidcUser)>,
    access_tokens: HashMap<String, FakeOidcUser>,
    userinfo_calls: usize,
}

impl FakeOidcIssuer {
    async fn start(client_id: &str, client_secret: &str, initial_user: FakeOidcUser) -> Self {
        let (private_der, n, e) = tokio::task::spawn_blocking(|| {
            let mut rng = rand::thread_rng();
            let key = RsaPrivateKey::new(&mut rng, 2048).expect("generate RSA key");
            let der = key.to_pkcs1_der().unwrap().as_bytes().to_vec();
            let n = URL_SAFE_NO_PAD.encode(key.n().to_bytes_be());
            let e = URL_SAFE_NO_PAD.encode(key.e().to_bytes_be());
            (der, n, e)
        })
        .await
        .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{addr}");

        let issuer = Self {
            url,
            kid: "test-kid-1".into(),
            private_der,
            n,
            e,
            state: Arc::new(Mutex::new(FakeOidcState {
                client_id: client_id.into(),
                client_secret: client_secret.into(),
                current_user: initial_user,
                codes: HashMap::new(),
                access_tokens: HashMap::new(),
                userinfo_calls: 0,
            })),
        };

        let router = Router::new()
            .route("/.well-known/openid-configuration", get(fake_oidc_discovery))
            .route("/oidc/jwks", get(fake_oidc_jwks))
            .route("/oidc/authorize", get(fake_oidc_authorize))
            .route("/oidc/token", post(fake_oidc_token))
            .route("/oidc/userinfo", get(fake_oidc_userinfo))
            .with_state(issuer.clone());

        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        issuer
    }

    fn set_user(&self, user: FakeOidcUser) {
        self.state.lock().unwrap().current_user = user;
    }

    fn userinfo_calls(&self) -> usize {
        self.state.lock().unwrap().userinfo_calls
    }
}

async fn fake_oidc_discovery(State(iss): State<FakeOidcIssuer>) -> Response {
    axum::Json(json!({
        "issuer": iss.url,
        "authorization_endpoint": format!("{}/oidc/authorize", iss.url),
        "token_endpoint": format!("{}/oidc/token", iss.url),
        "jwks_uri": format!("{}/oidc/jwks", iss.url),
        "userinfo_endpoint": format!("{}/oidc/userinfo", iss.url),
        "response_types_supported": ["code"],
        "subject_types_supported": ["public"],
        "id_token_signing_alg_values_supported": ["RS256"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["client_secret_basic"],
    }))
    .into_response()
}

async fn fake_oidc_jwks(State(iss): State<FakeOidcIssuer>) -> Response {
    axum::Json(json!({
        "keys": [{
            "kty": "RSA",
            "kid": iss.kid,
            "alg": "RS256",
            "use": "sig",
            "n": iss.n,
            "e": iss.e,
        }]
    }))
    .into_response()
}

async fn fake_oidc_authorize(State(iss): State<FakeOidcIssuer>, Query(q): Query<HashMap<String, String>>) -> Response {
    let redirect_uri = q.get("redirect_uri").cloned().unwrap();
    let state = q.get("state").cloned().unwrap();
    let nonce = q.get("nonce").cloned().unwrap();
    let challenge = q.get("code_challenge").cloned().unwrap();
    let code = format!("code-{}", Uuid::new_v4());
    {
        let mut st = iss.state.lock().unwrap();
        let user = st.current_user.clone();
        st.codes.insert(code.clone(), (nonce, challenge, user));
    }
    let mut back = Url::parse(&redirect_uri).unwrap();
    back.query_pairs_mut()
        .append_pair("code", &code)
        .append_pair("state", &state)
        .append_pair("iss", &iss.url);
    (StatusCode::SEE_OTHER, [(LOCATION, back.as_str())]).into_response()
}

async fn fake_oidc_token(State(iss): State<FakeOidcIssuer>, headers: HeaderMap, body: String) -> Response {
    let expected_basic = {
        let st = iss.state.lock().unwrap();
        format!(
            "Basic {}",
            BASE64_STD.encode(format!("{}:{}", st.client_id, st.client_secret))
        )
    };
    if headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok()) != Some(expected_basic.as_str()) {
        return (
            StatusCode::UNAUTHORIZED,
            axum::Json(json!({ "error": "invalid_client" })),
        )
            .into_response();
    }
    let form: HashMap<String, String> = url::form_urlencoded::parse(body.as_bytes()).into_owned().collect();
    let code = form.get("code").cloned().unwrap_or_default();
    let verifier = form.get("code_verifier").cloned().unwrap_or_default();

    let (nonce, challenge, user, client_id) = {
        let mut st = iss.state.lock().unwrap();
        let Some((nonce, challenge, user)) = st.codes.remove(&code) else {
            return (StatusCode::BAD_REQUEST, axum::Json(json!({ "error": "invalid_grant" }))).into_response();
        };
        (nonce, challenge, user, st.client_id.clone())
    };
    assert_eq!(URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())), challenge);

    let now = Utc::now();
    let mut claims = Map::new();
    claims.insert("iss".into(), json!(iss.url));
    claims.insert("sub".into(), json!(user.subject));
    claims.insert("aud".into(), json!(client_id));
    claims.insert("iat".into(), json!(now.timestamp()));
    claims.insert("exp".into(), json!((now + Duration::minutes(5)).timestamp()));
    claims.insert("nonce".into(), json!(nonce));
    claims.insert("email".into(), json!(user.email));
    claims.insert("email_verified".into(), json!(true));
    claims.insert("name".into(), json!(user.name));
    claims.insert("sid".into(), json!(format!("sid-{}", Uuid::new_v4())));
    if let Some(ref apps) = user.id_token_apps {
        claims.insert("visi_apps".into(), json!(apps));
    }

    let mut header = Header::new(Algorithm::RS256);
    header.typ = Some("JWT".into());
    header.kid = Some(iss.kid.clone());
    let id_token = jsonwebtoken::encode(&header, &claims, &EncodingKey::from_rsa_der(&iss.private_der)).unwrap();

    let access_token = format!("at-{}", Uuid::new_v4());
    iss.state
        .lock()
        .unwrap()
        .access_tokens
        .insert(access_token.clone(), user);

    axum::Json(json!({
        "access_token": access_token,
        "token_type": "Bearer",
        "expires_in": 300,
        "id_token": id_token,
    }))
    .into_response()
}

async fn fake_oidc_userinfo(State(iss): State<FakeOidcIssuer>, headers: HeaderMap) -> Response {
    let token = headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::to_owned);
    let user = {
        let mut st = iss.state.lock().unwrap();
        st.userinfo_calls += 1;
        token.and_then(|t| st.access_tokens.get(&t).cloned())
    };
    let Some(user) = user else {
        return (
            StatusCode::UNAUTHORIZED,
            axum::Json(json!({ "error": "invalid_token" })),
        )
            .into_response();
    };
    let mut out = Map::new();
    out.insert("sub".into(), json!(user.subject));
    out.insert("email".into(), json!(user.email));
    out.insert("email_verified".into(), json!(true));
    out.insert("name".into(), json!(user.name));
    if let Some(ref apps) = user.userinfo_apps {
        out.insert("visi_apps".into(), json!(apps));
    }
    axum::Json(out).into_response()
}

/// Runs one browser OIDC login round-trip against `app` and `issuer`, returning
/// `(callback_status, callback_headers, callback_body, session_cookie)`.
async fn run_oidc_login_flow(app: &TestApp, http: &reqwest::Client) -> (StatusCode, HeaderMap, String, Option<String>) {
    // 1. GET /auth/login on VisiBooks
    let login_res = visibooks_server::router(app.state.clone())
        .oneshot(Request::get("/auth/login").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(login_res.status(), StatusCode::SEE_OTHER);
    let authorize_url = login_res.headers().get(LOCATION).unwrap().to_str().unwrap().to_owned();
    let signin_cookie = login_res
        .headers()
        .get_all(SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(|s| s.split(';').next().filter(|p| p.starts_with("visi_signin=")))
        .expect("missing visi_signin cookie")
        .to_owned();

    // 2. Follow authorize redirect at the fake OIDC issuer -> gets callback URL.
    let iss_res = http.get(&authorize_url).send().await.unwrap();
    assert_eq!(iss_res.status(), reqwest::StatusCode::SEE_OTHER);
    let cb_full = iss_res.headers().get(LOCATION).unwrap().to_str().unwrap().to_owned();
    let cb_url = Url::parse(&cb_full).unwrap();
    let cb_path_and_query = format!("{}?{}", cb_url.path(), cb_url.query().unwrap());

    // 3. GET /auth/callback?... on VisiBooks with browser binding cookie.
    let cb_res = visibooks_server::router(app.state.clone())
        .oneshot(
            Request::get(&cb_path_and_query)
                .header(COOKIE, &signin_cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = cb_res.status();
    let headers = cb_res.headers().clone();
    let session_cookie = headers
        .get_all(SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(|s| s.split(';').next().filter(|p| p.starts_with("visi_session=")))
        .map(str::to_owned);
    let body_bytes = cb_res.into_body().collect().await.unwrap().to_bytes();
    let body = String::from_utf8_lossy(&body_bytes).into_owned();
    (status, headers, body, session_cookie)
}

#[tokio::test]
async fn suite_sign_in_enforces_app_access_claim_and_falls_back_to_userinfo() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    app.state.dev_auth = false;
    app.state.clock = Arc::new(Utc::now);

    let refused_sub = format!("sub-refused-{}", Uuid::new_v4());
    let issuer = FakeOidcIssuer::start(
        TEST_ISSUER_CLIENT_ID,
        TEST_ISSUER_CLIENT_SECRET,
        FakeOidcUser {
            subject: refused_sub.clone(),
            email: format!("refused-{}@example.test", Uuid::new_v4()),
            name: "No Books User".into(),
            id_token_apps: Some(vec!["mail".into(), "drive".into()]),
            userinfo_apps: None,
        },
    )
    .await;

    let admin_console_url = "http://127.0.0.1:9191/admin/apps?org=test";
    let auth_handle = auth::init_suite_auth(
        SuiteAuthConfig {
            issuer: issuer.url.clone(),
            client_id: TEST_ISSUER_CLIENT_ID.into(),
            client_secret: TEST_ISSUER_CLIENT_SECRET.into(),
            public_origin: TEST_PUBLIC_ORIGIN.into(),
            production: false,
            suite_sign_out: false,
            app_access_claim: DEFAULT_APP_ACCESS_CLAIM.into(),
            app_key: DEFAULT_APP_KEY.into(),
            admin_console_url: Some(admin_console_url.into()),
        },
        app.store.clone(),
        app.state.clock.clone(),
    )
    .await
    .expect("init_suite_auth");
    app.state.webauth = Some(auth_handle.clone());

    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    // 1. Claim lacks "books" -> 403 plain HTML refusal page linking to admin console, no session created.
    let (status, headers, body, sess_cookie) = run_oidc_login_flow(&app, &http).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        headers.get(CONTENT_TYPE).and_then(|v| v.to_str().ok()),
        Some("text/html; charset=utf-8")
    );
    assert_eq!(
        headers.get(CACHE_CONTROL).and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    assert!(sess_cookie.is_none(), "refused sign-in must not set a session cookie");
    assert!(body.contains("VisiBooks isn&#39;t switched on for your organisation"));
    assert!(body.contains("href=\"http://127.0.0.1:9191/admin/apps?org=test\""));
    assert_eq!(issuer.userinfo_calls(), 0, "claim was in ID token, no userinfo call");

    // Verify no webauth_sessions row and no people row were created.
    let sess_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM webauth_sessions WHERE subject = $1")
        .bind(&refused_sub)
        .fetch_one(app.store.pool())
        .await
        .unwrap();
    assert_eq!(sess_count, 0);
    let people_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM people WHERE subject = $1")
        .bind(&refused_sub)
        .fetch_one(app.store.pool())
        .await
        .unwrap();
    assert_eq!(people_count, 0);

    // 2. Claim absent from both ID token and userinfo (issuer has no app
    //    catalogue) -> allowed: only a present claim without "books" refuses.
    let absent_sub = format!("sub-absent-{}", Uuid::new_v4());
    issuer.set_user(FakeOidcUser {
        subject: absent_sub.clone(),
        email: format!("absent-{}@example.test", Uuid::new_v4()),
        name: "No Claim User".into(),
        id_token_apps: None,
        userinfo_apps: None,
    });
    let (status, _, _, sess_cookie) = run_oidc_login_flow(&app, &http).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert!(sess_cookie.is_some(), "absent claim must not refuse sign-in");
    assert_eq!(
        issuer.userinfo_calls(),
        1,
        "must fall back to userinfo when absent in ID token"
    );

    // 3. Claim absent from ID token, present in userinfo WITH "books" -> sign-in succeeds!
    let fallback_sub = format!("sub-fallback-{}", Uuid::new_v4());
    issuer.set_user(FakeOidcUser {
        subject: fallback_sub.clone(),
        email: format!("fallback-{}@example.test", Uuid::new_v4()),
        name: "Fallback Books User".into(),
        id_token_apps: None,
        userinfo_apps: Some(vec!["mail".into(), "books".into()]),
    });
    let (status, headers, _, sess_cookie) = run_oidc_login_flow(&app, &http).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(headers.get(LOCATION).and_then(|v| v.to_str().ok()), Some("/"));
    let cookie = sess_cookie.expect("allowed sign-in must set visi_session cookie");
    assert_eq!(issuer.userinfo_calls(), 2);

    let (status, _, sess_body) = send(
        &app,
        Request::get("/api/auth/session")
            .header(COOKIE, &cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(sess_body["signedIn"], true);

    // 4. Claim present in ID token WITH "books" -> succeeds without calling userinfo.
    let allowed_sub = format!("sub-allowed-{}", Uuid::new_v4());
    issuer.set_user(FakeOidcUser {
        subject: allowed_sub.clone(),
        email: format!("allowed-{}@example.test", Uuid::new_v4()),
        name: "Direct Books User".into(),
        id_token_apps: Some(vec!["books".into()]),
        userinfo_apps: None,
    });
    let (status, _, _, sess_cookie) = run_oidc_login_flow(&app, &http).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert!(sess_cookie.is_some());
    assert_eq!(
        issuer.userinfo_calls(),
        2,
        "must not call userinfo when ID token has claim"
    );

    auth_handle.close().await;
}

// ── Fake suite entitlement server matching GET /api/apps/entitlement?sub=… ───

#[derive(Clone)]
struct StubEntitlementState {
    expected_basic: String,
    mode: Arc<Mutex<StubEntitlementMode>>,
    calls: Arc<Mutex<usize>>,
    last_auth: Arc<Mutex<Option<String>>>,
    last_accept: Arc<Mutex<Option<String>>>,
    last_sub: Arc<Mutex<Option<String>>>,
}

#[derive(Clone)]
enum StubEntitlementMode {
    Ok {
        plan: String,
        until: Option<String>,
        grace: bool,
        max_age: u64,
        stale_ok: u64,
    },
    Status(StatusCode),
    InvalidJson,
    Delay(std::time::Duration),
}

async fn stub_entitlement_handler(
    State(st): State<StubEntitlementState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let auth_hdr = headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let accept_hdr = headers.get(ACCEPT).and_then(|v| v.to_str().ok()).map(str::to_owned);
    let sub = q.get("sub").cloned();

    {
        *st.calls.lock().unwrap() += 1;
        *st.last_auth.lock().unwrap() = auth_hdr.clone();
        *st.last_accept.lock().unwrap() = accept_hdr;
        *st.last_sub.lock().unwrap() = sub.clone();
    }

    if auth_hdr.as_deref() != Some(st.expected_basic.as_str()) {
        return (StatusCode::UNAUTHORIZED, axum::Json(json!({ "error": "unauthorized" }))).into_response();
    }
    if sub.as_deref().is_none_or(str::is_empty) {
        return (StatusCode::NOT_FOUND, axum::Json(json!({ "error": "not_found" }))).into_response();
    }

    let mode = st.mode.lock().unwrap().clone();
    match mode {
        StubEntitlementMode::Ok {
            plan,
            until,
            grace,
            max_age,
            stale_ok,
        } => (
            StatusCode::OK,
            [(CACHE_CONTROL, "no-store")],
            axum::Json(json!({
                "plan": plan,
                "until": until,
                "grace": grace,
                "max_age": max_age,
                "stale_ok": stale_ok,
            })),
        )
            .into_response(),
        StubEntitlementMode::Status(status) => (status, "upstream error").into_response(),
        StubEntitlementMode::InvalidJson => (StatusCode::OK, "not valid json").into_response(),
        StubEntitlementMode::Delay(d) => {
            tokio::time::sleep(d).await;
            (StatusCode::SERVICE_UNAVAILABLE, "timed out").into_response()
        }
    }
}

async fn start_stub_entitlement_server(
    client_id: &str,
    client_secret: &str,
    mode: StubEntitlementMode,
) -> (String, StubEntitlementState) {
    let expected_basic = format!("Basic {}", BASE64_STD.encode(format!("{client_id}:{client_secret}")));
    let st = StubEntitlementState {
        expected_basic,
        mode: Arc::new(Mutex::new(mode)),
        calls: Arc::new(Mutex::new(0)),
        last_auth: Arc::new(Mutex::new(None)),
        last_accept: Arc::new(Mutex::new(None)),
        last_sub: Arc::new(Mutex::new(None)),
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("http://{addr}/api/apps/entitlement");
    let router = Router::new()
        .route("/api/apps/entitlement", get(stub_entitlement_handler))
        .with_state(st.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (url, st)
}

#[tokio::test]
async fn entitlement_always_yes_and_suite_http_client_caching_and_stale_fallback() {
    // 1. AlwaysEntitled (self-hosted default).
    let always = AlwaysEntitled;
    assert!(!always.requires_subject());
    assert_eq!(always.check("any-sub").await.unwrap(), EntitlementStatus::SelfHosted);

    // 2. SuiteEntitlement validates URL and credentials configuration.
    assert!(matches!(
        SuiteEntitlement::new("not-a-url", "cid", "sec"),
        Err(EntitlementError::Config(_))
    ));
    assert!(matches!(
        SuiteEntitlement::new("ftp://suite.example/api/apps/entitlement", "cid", "sec"),
        Err(EntitlementError::Config(_))
    ));
    assert!(matches!(
        SuiteEntitlement::new("https://suite.example/api/apps/entitlement", "", "sec"),
        Err(EntitlementError::Config(_))
    ));
    assert!(matches!(
        SuiteEntitlement::new("https://suite.example/api/apps/entitlement", "cid", ""),
        Err(EntitlementError::Config(_))
    ));

    // 3. Fake suite entitlement server on 127.0.0.1:0 with injectable clock.
    let now = Arc::new(Mutex::new(Utc::now().trunc_subsecs(0)));
    let clock_ref = now.clone();
    let clock: visibooks_server::Clock = Arc::new(move || *clock_ref.lock().unwrap());

    let until_past = (*now.lock().unwrap() + Duration::seconds(10)).to_rfc3339();
    let (url, stub) = start_stub_entitlement_server(
        TEST_ISSUER_CLIENT_ID,
        TEST_ISSUER_CLIENT_SECRET,
        StubEntitlementMode::Ok {
            plan: "bundle".into(),
            until: Some(until_past),
            grace: true,
            max_age: 60,
            stale_ok: 300,
        },
    )
    .await;

    let client = SuiteEntitlement::new(&url, TEST_ISSUER_CLIENT_ID, TEST_ISSUER_CLIENT_SECRET)
        .unwrap()
        .with_clock(clock.clone())
        .with_http_client(
            reqwest::Client::builder()
                .timeout(std::time::Duration::from_millis(120))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
        );

    // First call hits server with exact HTTP Basic header and `?sub=...`.
    let got = client.check("sub-alice").await.unwrap();
    assert_eq!(got.plan_name(), Some("bundle"));
    assert!(got.is_paid());
    assert_eq!(
        got,
        EntitlementStatus::Suite {
            info: EntitlementInfo {
                plan: Plan::Bundle,
                until: Some(*now.lock().unwrap() + Duration::seconds(10)),
                grace: true,
                max_age: 60,
                stale_ok: 300,
            },
            stale: false,
        }
    );
    assert_eq!(*stub.calls.lock().unwrap(), 1);
    assert_eq!(
        stub.last_auth.lock().unwrap().as_deref(),
        Some(stub.expected_basic.as_str())
    );
    assert_eq!(stub.last_accept.lock().unwrap().as_deref(), Some("application/json"));
    assert_eq!(stub.last_sub.lock().unwrap().as_deref(), Some("sub-alice"));

    // Cache hit within max_age (even AFTER `until` has passed: never schedule on `until`!).
    *now.lock().unwrap() += Duration::seconds(59);
    let cached = client.check("sub-alice").await.unwrap();
    assert_eq!(cached, got);
    assert_eq!(*stub.calls.lock().unwrap(), 1, "must hit cache within max_age");

    // Per-person cache isolation: another subject still queries the server.
    let bob = client.check("sub-bob").await.unwrap();
    assert_eq!(bob.plan_name(), Some("bundle"));
    assert_eq!(*stub.calls.lock().unwrap(), 2);

    // Past max_age (60s) -> refreshes from server and picks up plan change to `free`.
    *stub.mode.lock().unwrap() = StubEntitlementMode::Ok {
        plan: "free".into(),
        until: None,
        grace: false,
        max_age: 60,
        stale_ok: 300,
    };
    *now.lock().unwrap() += Duration::seconds(1); // t = 60s
    let refreshed = client.check("sub-alice").await.unwrap();
    assert_eq!(refreshed.plan_name(), Some("free"));
    assert!(!refreshed.is_paid());
    assert_eq!(*stub.calls.lock().unwrap(), 3);

    // 5xx past max_age, within stale_ok -> keeps last known answer (stale = true).
    *stub.mode.lock().unwrap() = StubEntitlementMode::Status(StatusCode::SERVICE_UNAVAILABLE);
    *now.lock().unwrap() += Duration::seconds(100); // t = 160s (100s since last fetch <= 300s stale_ok)
    let stale_5xx = client.check("sub-alice").await.unwrap();
    assert_eq!(
        stale_5xx,
        EntitlementStatus::Suite {
            info: EntitlementInfo {
                plan: Plan::Free,
                until: None,
                grace: false,
                max_age: 60,
                stale_ok: 300,
            },
            stale: true,
        }
    );

    // Timeout within stale_ok -> also keeps last known answer.
    *stub.mode.lock().unwrap() = StubEntitlementMode::Delay(std::time::Duration::from_millis(300));
    *now.lock().unwrap() += Duration::seconds(50); // t = 210s (150s since last fetch <= 300s stale_ok)
    let stale_timeout = client.check("sub-alice").await.unwrap();
    assert_eq!(stale_timeout, stale_5xx);

    // Past stale_ok (301s since last fetch) -> fails with error (read-only trigger).
    *stub.mode.lock().unwrap() = StubEntitlementMode::Status(StatusCode::BAD_GATEWAY);
    *now.lock().unwrap() += Duration::seconds(151); // t = 361s (301s since fetch at t=60 > 300s)
    assert!(matches!(
        client.check("sub-alice").await,
        Err(EntitlementError::UnexpectedStatus { status: 502 })
    ));

    // No answer ever for a brand new subject while upstream is down -> fails immediately.
    assert!(matches!(
        client.check("sub-never-seen").await,
        Err(EntitlementError::UnexpectedStatus { status: 502 })
    ));

    // Wrong Basic credentials -> 401 (no stale fallback even if cached).
    let wrong_client = SuiteEntitlement::new(&url, TEST_ISSUER_CLIENT_ID, "wrong-secret")
        .unwrap()
        .with_clock(clock.clone());
    assert!(matches!(
        wrong_client.check("sub-alice").await,
        Err(EntitlementError::UnexpectedStatus { status: 401 })
    ));

    // Unknown plan or invalid JSON -> InvalidResponse (never treated as a plan).
    *stub.mode.lock().unwrap() = StubEntitlementMode::Ok {
        plan: "enterprise".into(),
        until: None,
        grace: false,
        max_age: 60,
        stale_ok: 300,
    };
    assert!(matches!(
        client.check("sub-alice").await,
        Err(EntitlementError::InvalidResponse(_))
    ));

    *stub.mode.lock().unwrap() = StubEntitlementMode::InvalidJson;
    assert!(matches!(
        client.check("sub-alice").await,
        Err(EntitlementError::InvalidResponse(_))
    ));

    // Invalid max_age=0 or stale_ok < max_age -> InvalidResponse.
    *stub.mode.lock().unwrap() = StubEntitlementMode::Ok {
        plan: "bundle".into(),
        until: None,
        grace: false,
        max_age: 60,
        stale_ok: 30,
    };
    assert!(matches!(
        client.check("sub-alice").await,
        Err(EntitlementError::InvalidResponse(_))
    ));
}

#[tokio::test]
async fn server_enters_read_only_past_stale_ok_allowing_reads_reports_and_ledger_export() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let owner_id = match owner {
        visibooks_server::Actor::Person { person_id } => person_id,
        _ => unreachable!(),
    };
    let company_id = app.company(&owner).await;
    app.open_books(&owner, company_id, "2025-01-01").await;

    let (url, stub) = start_stub_entitlement_server(
        TEST_ISSUER_CLIENT_ID,
        TEST_ISSUER_CLIENT_SECRET,
        StubEntitlementMode::Ok {
            plan: "free".into(),
            until: None,
            grace: false,
            max_age: 60,
            stale_ok: 300,
        },
    )
    .await;
    app.state.entitlement = Arc::new(
        SuiteEntitlement::new(&url, TEST_ISSUER_CLIENT_ID, TEST_ISSUER_CLIENT_SECRET)
            .unwrap()
            .with_clock(app.state.clock.clone()),
    );

    // 1. `plan: "free"` still allows writes (app access is only from the claim, never `plan`).
    let (status, _, _) = send(
        &app,
        Request::post("/api/companies")
            .header("x-dev-person", owner_id.to_string())
            .header("content-type", "application/json")
            .body(Body::from(json!({ "name": "Free Plan Co" }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, _, _) = send(
        &app,
        Request::post(format!("/api/companies/{company_id}/commands/account.create"))
            .header("x-dev-person", owner_id.to_string())
            .header("content-type", "application/json")
            .body(Body::from(
                json!({ "input": { "name": "Checking", "account_type": "asset", "sub_type": "bank" } }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // Both calls were within max_age -> only 1 upstream call total!
    assert_eq!(*stub.calls.lock().unwrap(), 1);

    // 2. Upstream returns 503 after max_age, within stale_ok -> writes STILL work using stale cache.
    *stub.mode.lock().unwrap() = StubEntitlementMode::Status(StatusCode::SERVICE_UNAVAILABLE);
    app.set_now(app.now() + Duration::seconds(120));

    let (status, _, _) = send(
        &app,
        Request::post(format!("/api/companies/{company_id}/commands/account.create"))
            .header("x-dev-person", owner_id.to_string())
            .header("content-type", "application/json")
            .body(Body::from(
                json!({ "input": { "name": "Savings", "account_type": "asset", "sub_type": "bank" } }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // 3. Past stale_ok (301s after initial fetch) -> READ-ONLY mode!
    app.set_now(app.now() + Duration::seconds(200)); // total 320s > 300s stale_ok

    // Write commands (both commit and preview) refuse with 503 `entitlement_unavailable`.
    let (status, _, body) = send(
        &app,
        Request::post(format!("/api/companies/{company_id}/commands/account.create"))
            .header("x-dev-person", owner_id.to_string())
            .header("content-type", "application/json")
            .body(Body::from(
                json!({ "input": { "name": "Blocked", "account_type": "asset" } }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"]["code"], "entitlement_unavailable");

    let (status, _, body) = send(
        &app,
        Request::post(format!("/api/companies/{company_id}/commands/company.rename"))
            .header("x-dev-person", owner_id.to_string())
            .header("content-type", "application/json")
            .body(Body::from(
                json!({ "input": { "name": "Blocked Rename" }, "preview": true }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"]["code"], "entitlement_unavailable");

    // POST /api/companies refuses with 503 `entitlement_unavailable`.
    let (status, _, body) = send(
        &app,
        Request::post("/api/companies")
            .header("x-dev-person", owner_id.to_string())
            .header("content-type", "application/json")
            .body(Body::from(json!({ "name": "Blocked Co" }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"]["code"], "entitlement_unavailable");

    // Reads, reports, and ledger export STILL WORK!
    let (status, _, _) = send(
        &app,
        Request::get("/api/companies")
            .header("x-dev-person", owner_id.to_string())
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _, co_body) = send(
        &app,
        Request::post(format!("/api/companies/{company_id}/commands/company.get"))
            .header("x-dev-person", owner_id.to_string())
            .header("content-type", "application/json")
            .body(Body::from(json!({ "input": {} }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(co_body["company"]["id"], company_id.to_string());

    let (status, _, tb_body) = send(
        &app,
        Request::post(format!("/api/companies/{company_id}/commands/report.trial_balance"))
            .header("x-dev-person", owner_id.to_string())
            .header("content-type", "application/json")
            .body(Body::from(json!({ "input": {} }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(tb_body["accounts"].is_array());

    let (status, _, export_body) = send(
        &app,
        Request::post(format!("/api/companies/{company_id}/commands/ledger_export.create"))
            .header("x-dev-person", owner_id.to_string())
            .header("content-type", "application/json")
            .body(Body::from(json!({ "input": {} }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "ledger_export.create must work while read-only: {export_body}"
    );
    let download_url = export_body["download_url"].as_str().expect("download_url");
    let dl_res = visibooks_server::router(app.state.clone())
        .oneshot(Request::get(download_url).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(dl_res.status(), StatusCode::OK);

    let (status, _, list_body) = send(
        &app,
        Request::post(format!("/api/companies/{company_id}/commands/ledger_export.list"))
            .header("x-dev-person", owner_id.to_string())
            .header("content-type", "application/json")
            .body(Body::from(json!({ "input": {} }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list_body["exports"].as_array().unwrap().len(), 1);

    // 4. Upstream recovers with `bundle` -> writes work again immediately.
    *stub.mode.lock().unwrap() = StubEntitlementMode::Ok {
        plan: "bundle".into(),
        until: None,
        grace: false,
        max_age: 60,
        stale_ok: 300,
    };
    let (status, _, _) = send(
        &app,
        Request::post(format!("/api/companies/{company_id}/commands/account.create"))
            .header("x-dev-person", owner_id.to_string())
            .header("content-type", "application/json")
            .body(Body::from(
                json!({ "input": { "name": "Recovered", "account_type": "asset" } }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn server_enforces_read_only_entitlement_over_mcp_when_never_answered() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let company_id = app.company(&owner).await;
    let (_, agent_key) = app
        .agent(company_id, &owner, &[Permission::Read, Permission::Prepare])
        .await;

    // Start with the provider already down (no answer ever cached).
    let (url, stub) = start_stub_entitlement_server(
        TEST_ISSUER_CLIENT_ID,
        TEST_ISSUER_CLIENT_SECRET,
        StubEntitlementMode::Status(StatusCode::BAD_GATEWAY),
    )
    .await;
    app.state.entitlement = Arc::new(
        SuiteEntitlement::new(&url, TEST_ISSUER_CLIENT_ID, TEST_ISSUER_CLIENT_SECRET)
            .unwrap()
            .with_clock(app.state.clock.clone()),
    );

    // MCP read tool STILL WORKS even with no entitlement answer ever.
    let mcp_read = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": "company_get", "arguments": {} }
    });
    let (status, _, body) = send(
        &app,
        Request::post("/mcp")
            .header(AUTHORIZATION, format!("Bearer {agent_key}"))
            .header("content-type", "application/json")
            .body(Body::from(mcp_read.to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["result"]["isError"].is_null());
    assert_eq!(
        body["result"]["structuredContent"]["company"]["id"],
        company_id.to_string()
    );

    // MCP write tool refuses with `entitlement_unavailable`.
    let mcp_write = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "contact_create",
            "arguments": { "name": "Blocked Vendor", "contact_type": "vendor" }
        }
    });
    let (status, _, body) = send(
        &app,
        Request::post("/mcp")
            .header(AUTHORIZATION, format!("Bearer {agent_key}"))
            .header("content-type", "application/json")
            .body(Body::from(mcp_write.to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["result"]["isError"], true);
    let err: Value = serde_json::from_str(body["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(err["code"], "entitlement_unavailable");

    // Once provider answers 200 OK (`bundle`), MCP write tool succeeds.
    *stub.mode.lock().unwrap() = StubEntitlementMode::Ok {
        plan: "bundle".into(),
        until: None,
        grace: false,
        max_age: 60,
        stale_ok: 300,
    };
    let (status, _, body) = send(
        &app,
        Request::post("/mcp")
            .header(AUTHORIZATION, format!("Bearer {agent_key}"))
            .header("content-type", "application/json")
            .body(Body::from(mcp_write.to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["result"]["isError"].is_null(), "expected success: {body}");
}

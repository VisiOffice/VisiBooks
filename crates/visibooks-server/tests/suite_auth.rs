mod common;

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::header::{AUTHORIZATION, COOKIE, ORIGIN};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{Duration, SubsecRound, Utc};
use common::TestApp;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::Row;
use tokio::net::TcpListener;
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::permissions::Permission;
use visibooks_server::auth::{self, IdentityResolutionError, SuiteAuthConfig};
use visibooks_server::entitlement::{
    AlwaysEntitled, Entitlement, EntitlementDecision, EntitlementError, EntitlementQuery, SuiteEntitlement,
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

#[derive(Clone)]
struct StubEntitlementState {
    mode: Arc<Mutex<StubEntitlementMode>>,
    last_auth: Arc<Mutex<Option<String>>>,
    last_query: Arc<Mutex<Option<EntitlementQuery>>>,
}

#[derive(Clone)]
enum StubEntitlementMode {
    Allow { plan: Option<String> },
    Deny { reason: String },
    Status(StatusCode),
    InvalidJson,
}

async fn stub_entitlement_handler(
    State(st): State<StubEntitlementState>,
    headers: HeaderMap,
    axum::Json(query): axum::Json<EntitlementQuery>,
) -> Response {
    *st.last_auth.lock().unwrap() = headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    *st.last_query.lock().unwrap() = Some(query);

    let mode = st.mode.lock().unwrap().clone();
    match mode {
        StubEntitlementMode::Allow { plan } => axum::Json(json!({ "allowed": true, "plan": plan })).into_response(),
        StubEntitlementMode::Deny { reason } => {
            axum::Json(json!({ "allowed": false, "reason": reason })).into_response()
        }
        StubEntitlementMode::Status(status) => (status, "upstream error").into_response(),
        StubEntitlementMode::InvalidJson => (StatusCode::OK, "not valid json").into_response(),
    }
}

async fn start_stub_entitlement_server(mode: StubEntitlementMode) -> (String, StubEntitlementState) {
    let st = StubEntitlementState {
        mode: Arc::new(Mutex::new(mode)),
        last_auth: Arc::new(Mutex::new(None)),
        last_query: Arc::new(Mutex::new(None)),
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("http://{addr}/entitlements/check");
    let router = Router::new()
        .route("/entitlements/check", post(stub_entitlement_handler))
        .with_state(st.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (url, st)
}

#[tokio::test]
async fn entitlement_always_yes_and_suite_http_client() {
    // 1. AlwaysEntitled (self-hosted default) always allows.
    let always = AlwaysEntitled;
    let q = EntitlementQuery::for_company(Uuid::new_v4()).with_feature("books");
    assert_eq!(always.check(&q).await.unwrap(), EntitlementDecision::allow());

    // 2. SuiteEntitlement validates URL configuration.
    assert!(matches!(
        SuiteEntitlement::new("not-a-url"),
        Err(EntitlementError::Config(_))
    ));
    assert!(matches!(
        SuiteEntitlement::new("ftp://suite.example/check"),
        Err(EntitlementError::Config(_))
    ));

    // 3. SuiteEntitlement against a stub server: allow, deny, error status, invalid JSON, transport error.
    let (url, stub) = start_stub_entitlement_server(StubEntitlementMode::Allow {
        plan: Some("pro".into()),
    })
    .await;
    let client = SuiteEntitlement::new(&url).unwrap().with_bearer_token("ent-secret-1");

    let company_id = Uuid::new_v4();
    let query = EntitlementQuery::for_person("https://suite.example", "sub-1")
        .with_company(company_id)
        .with_feature("books");
    let dec = client.check(&query).await.unwrap();
    assert_eq!(
        dec,
        EntitlementDecision {
            allowed: true,
            reason: None,
            plan: Some("pro".into()),
        }
    );
    assert_eq!(stub.last_auth.lock().unwrap().as_deref(), Some("Bearer ent-secret-1"));
    assert_eq!(stub.last_query.lock().unwrap().as_ref(), Some(&query));

    // Deny response.
    *stub.mode.lock().unwrap() = StubEntitlementMode::Deny {
        reason: "subscription inactive".into(),
    };
    let dec = client.check(&query).await.unwrap();
    assert_eq!(dec, EntitlementDecision::deny("subscription inactive"));

    // Unexpected HTTP status fails closed.
    *stub.mode.lock().unwrap() = StubEntitlementMode::Status(StatusCode::INTERNAL_SERVER_ERROR);
    assert!(matches!(
        client.check(&query).await,
        Err(EntitlementError::UnexpectedStatus { status: 500 })
    ));

    // Malformed JSON fails closed.
    *stub.mode.lock().unwrap() = StubEntitlementMode::InvalidJson;
    assert!(matches!(
        client.check(&query).await,
        Err(EntitlementError::InvalidResponse(_))
    ));

    // Unreachable server fails closed with Transport error.
    let dead_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_addr = dead_listener.local_addr().unwrap();
    drop(dead_listener);
    let dead_client = SuiteEntitlement::new(format!("http://{dead_addr}/check")).unwrap();
    assert!(matches!(
        dead_client.check(&query).await,
        Err(EntitlementError::Transport(_))
    ));
}

#[tokio::test]
async fn server_enforces_suite_entitlement_on_company_and_command_routes() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let owner_id = match owner {
        visibooks_server::Actor::Person { person_id } => person_id,
        _ => unreachable!(),
    };
    let company_id = app.company(&owner).await;

    let (url, stub) = start_stub_entitlement_server(StubEntitlementMode::Allow { plan: None }).await;
    app.state.entitlement = Arc::new(SuiteEntitlement::new(&url).unwrap());

    // Allowed: company creation and command succeed.
    let (status, _, _) = send(
        &app,
        Request::post("/api/companies")
            .header("x-dev-person", owner_id.to_string())
            .header("content-type", "application/json")
            .body(Body::from(json!({ "name": "Entitled Co" }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, _, _) = send(
        &app,
        Request::post(format!("/api/companies/{company_id}/commands/company.get"))
            .header("x-dev-person", owner_id.to_string())
            .header("content-type", "application/json")
            .body(Body::from(json!({ "input": {} }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Denied: returns 403 not_entitled.
    *stub.mode.lock().unwrap() = StubEntitlementMode::Deny {
        reason: "plan required".into(),
    };
    let (status, _, body) = send(
        &app,
        Request::post("/api/companies")
            .header("x-dev-person", owner_id.to_string())
            .header("content-type", "application/json")
            .body(Body::from(json!({ "name": "Blocked Co" }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "not_entitled");
    assert_eq!(body["error"]["message"], "plan required");

    let (status, _, body) = send(
        &app,
        Request::post(format!("/api/companies/{company_id}/commands/company.get"))
            .header("x-dev-person", owner_id.to_string())
            .header("content-type", "application/json")
            .body(Body::from(json!({ "input": {} }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "not_entitled");

    // Upstream failure fails closed with 503 entitlement_unavailable.
    *stub.mode.lock().unwrap() = StubEntitlementMode::Status(StatusCode::BAD_GATEWAY);
    let (status, _, body) = send(
        &app,
        Request::post(format!("/api/companies/{company_id}/commands/company.get"))
            .header("x-dev-person", owner_id.to_string())
            .header("content-type", "application/json")
            .body(Body::from(json!({ "input": {} }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"]["code"], "entitlement_unavailable");
}

#[tokio::test]
async fn server_enforces_suite_entitlement_over_mcp() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let company_id = app.company(&owner).await;
    let (_, agent_key) = app.agent(company_id, &owner, &[Permission::Read]).await;

    let (url, stub) = start_stub_entitlement_server(StubEntitlementMode::Allow { plan: None }).await;
    app.state.entitlement = Arc::new(SuiteEntitlement::new(&url).unwrap());

    let mcp_call = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": "company_get", "arguments": {} }
    });

    // Allowed: MCP tool call succeeds.
    let (status, _, body) = send(
        &app,
        Request::post("/mcp")
            .header(AUTHORIZATION, format!("Bearer {agent_key}"))
            .header("content-type", "application/json")
            .body(Body::from(mcp_call.to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["result"]["isError"].is_null());
    assert_eq!(
        body["result"]["structuredContent"]["company"]["id"],
        company_id.to_string()
    );
    assert_eq!(
        *stub.last_query.lock().unwrap(),
        Some(EntitlementQuery::for_company(company_id))
    );

    // Denied: MCP tool call is refused with `not_entitled`.
    *stub.mode.lock().unwrap() = StubEntitlementMode::Deny {
        reason: "plan required".into(),
    };
    let (status, _, body) = send(
        &app,
        Request::post("/mcp")
            .header(AUTHORIZATION, format!("Bearer {agent_key}"))
            .header("content-type", "application/json")
            .body(Body::from(mcp_call.to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["result"]["isError"], true);
    let err: Value = serde_json::from_str(body["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(err["code"], "not_entitled");
    assert_eq!(err["message"], "plan required");

    // Upstream failure: MCP fails closed with `entitlement_unavailable`.
    *stub.mode.lock().unwrap() = StubEntitlementMode::Status(StatusCode::BAD_GATEWAY);
    let (status, _, body) = send(
        &app,
        Request::post("/mcp")
            .header(AUTHORIZATION, format!("Bearer {agent_key}"))
            .header("content-type", "application/json")
            .body(Body::from(mcp_call.to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["result"]["isError"], true);
    let err: Value = serde_json::from_str(body["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(err["code"], "entitlement_unavailable");
}

//! Integration tests for issue #230: companies in Visi suite organisations,
//! computed owner/admin roles, membership caching and expiry, multi-org company
//! listing, and hosted Rails import against a local fake organisations API.

mod common;

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::header::AUTHORIZATION;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use chrono::{Duration, Utc};
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgPool, Row};
use tokio::net::TcpListener;
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::organisation::{OrgMember, OrgRole};
use visibooks_domain::permissions::Role;
use visibooks_import_rails::{
    DEFAULT_ISSUER, HostedImportTarget, ImportOptions, default_importers, run_hosted_import_on_pools,
};
use visibooks_server::Actor;
use visibooks_server::auth;
use visibooks_server::organisations::OrganisationsClient;
use visibooks_store::{access, import};
use webauth::Identity;

const TEST_CLIENT_ID: &str = "test_books_client";
const TEST_CLIENT_SECRET: &str = "test_books_secret";

#[derive(Clone)]
struct FakeOrg {
    id: Uuid,
    name: String,
    app_enabled: bool,
    members: Vec<OrgMember>,
}

#[derive(Clone)]
struct FakeOrgsState {
    expected_auth: String,
    orgs: Arc<Mutex<HashMap<Uuid, FakeOrg>>>,
    known_subjects: Arc<Mutex<Vec<String>>>,
    orgs_requests: Arc<AtomicUsize>,
    members_requests: Arc<AtomicUsize>,
    members_page_size: Arc<Mutex<usize>>,
    /// The suite answers at most this many organisations per person.
    list_cap: Arc<Mutex<usize>>,
}

impl FakeOrgsState {
    fn new() -> Self {
        let raw = format!("{TEST_CLIENT_ID}:{TEST_CLIENT_SECRET}");
        let expected_auth = format!("Basic {}", STANDARD.encode(raw));
        Self {
            expected_auth,
            orgs: Arc::new(Mutex::new(HashMap::new())),
            known_subjects: Arc::new(Mutex::new(Vec::new())),
            orgs_requests: Arc::new(AtomicUsize::new(0)),
            members_requests: Arc::new(AtomicUsize::new(0)),
            members_page_size: Arc::new(Mutex::new(200)),
            list_cap: Arc::new(Mutex::new(20)),
        }
    }

    fn add_org(&self, id: Uuid, name: &str, app_enabled: bool) {
        self.orgs.lock().unwrap().insert(
            id,
            FakeOrg {
                id,
                name: name.to_owned(),
                app_enabled,
                members: Vec::new(),
            },
        );
    }

    fn set_app_enabled(&self, org_id: Uuid, enabled: bool) {
        if let Some(org) = self.orgs.lock().unwrap().get_mut(&org_id) {
            org.app_enabled = enabled;
        }
    }

    fn set_member(&self, org_id: Uuid, sub: &str, name: &str, email: &str, role: OrgRole) {
        {
            let mut known = self.known_subjects.lock().unwrap();
            if !known.iter().any(|s| s == sub) {
                known.push(sub.to_owned());
            }
        }
        let mut orgs = self.orgs.lock().unwrap();
        let org = orgs.get_mut(&org_id).expect("org exists");
        if let Some(existing) = org.members.iter_mut().find(|m| m.sub == sub) {
            existing.name = name.to_owned();
            existing.email = email.to_owned();
            existing.role = role;
        } else {
            org.members.push(OrgMember {
                sub: sub.to_owned(),
                name: name.to_owned(),
                email: email.to_owned(),
                role,
                joined_at: Some(Utc::now()),
            });
        }
    }

    fn remove_member(&self, org_id: Uuid, sub: &str) {
        if let Some(org) = self.orgs.lock().unwrap().get_mut(&org_id) {
            org.members.retain(|m| m.sub != sub);
        }
    }

    fn register_subject(&self, sub: &str) {
        let mut known = self.known_subjects.lock().unwrap();
        if !known.iter().any(|s| s == sub) {
            known.push(sub.to_owned());
        }
    }

    fn orgs_request_count(&self) -> usize {
        self.orgs_requests.load(Ordering::SeqCst)
    }

    fn members_request_count(&self) -> usize {
        self.members_requests.load(Ordering::SeqCst)
    }
}

#[derive(Deserialize)]
struct OrgsQuery {
    sub: Option<String>,
    organisation_id: Option<Uuid>,
}

#[derive(Deserialize)]
struct MembersQuery {
    limit: Option<usize>,
    cursor: Option<String>,
}

fn check_basic_auth(headers: &HeaderMap, expected: &str) -> bool {
    headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v == expected)
}

async fn fake_get_organisations(
    State(st): State<FakeOrgsState>,
    headers: HeaderMap,
    Query(q): Query<OrgsQuery>,
) -> Response {
    st.orgs_requests.fetch_add(1, Ordering::SeqCst);
    if !check_basic_auth(&headers, &st.expected_auth) {
        return (StatusCode::UNAUTHORIZED, axum::Json(json!({ "error": "unauthorized" }))).into_response();
    }
    let Some(sub) = q.sub.filter(|s| !s.is_empty()) else {
        return (StatusCode::NOT_FOUND, axum::Json(json!({ "error": "not_found" }))).into_response();
    };
    let is_known = st.known_subjects.lock().unwrap().iter().any(|s| s == &sub);
    if !is_known {
        return (StatusCode::NOT_FOUND, axum::Json(json!({ "error": "not_found" }))).into_response();
    }

    let orgs_guard = st.orgs.lock().unwrap();
    if let Some(target_id) = q.organisation_id {
        let Some(org) = orgs_guard.get(&target_id) else {
            return (StatusCode::FORBIDDEN, axum::Json(json!({ "error": "not_a_member" }))).into_response();
        };
        let Some(member) = org.members.iter().find(|m| m.sub == sub) else {
            return (StatusCode::FORBIDDEN, axum::Json(json!({ "error": "not_a_member" }))).into_response();
        };
        return axum::Json(json!({
            "entitlement": { "plan": "bundle", "until": null, "grace": false, "max_age": 300, "stale_ok": 86400 },
            "organisations": [{
                "organisation_id": org.id,
                "name": org.name,
                "role": member.role.as_str(),
                "storage_limit_bytes": 16106127360_i64,
                "sign_in_policy": {
                    "allowed_methods": ["password", "passkey"],
                    "require_passkey": false,
                    "session_max_age": 2592000
                },
                "sharing": { "external": "allowed" },
                "app_enabled": org.app_enabled
            }]
        }))
        .into_response();
    }

    let mut items: Vec<Value> = orgs_guard
        .values()
        .filter_map(|org| {
            let member = org.members.iter().find(|m| m.sub == sub)?;
            Some(json!({
                "organisation_id": org.id,
                "name": org.name,
                "role": member.role.as_str(),
                "storage_limit_bytes": 16106127360_i64,
                "sign_in_policy": {
                    "allowed_methods": ["password", "passkey"],
                    "require_passkey": false,
                    "session_max_age": 2592000
                },
                "sharing": { "external": "allowed" },
                "app_enabled": org.app_enabled
            }))
        })
        .collect();
    items.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    items.truncate(*st.list_cap.lock().unwrap());

    axum::Json(json!({
        "entitlement": { "plan": "bundle", "until": null, "grace": false, "max_age": 300, "stale_ok": 86400 },
        "organisations": items
    }))
    .into_response()
}

async fn fake_get_org_members(
    State(st): State<FakeOrgsState>,
    headers: HeaderMap,
    Path(org_id): Path<Uuid>,
    Query(q): Query<MembersQuery>,
) -> Response {
    st.members_requests.fetch_add(1, Ordering::SeqCst);
    if !check_basic_auth(&headers, &st.expected_auth) {
        return (StatusCode::UNAUTHORIZED, axum::Json(json!({ "error": "unauthorized" }))).into_response();
    }
    let orgs_guard = st.orgs.lock().unwrap();
    let Some(org) = orgs_guard.get(&org_id) else {
        return (StatusCode::NOT_FOUND, axum::Json(json!({ "error": "not_found" }))).into_response();
    };
    if !org.app_enabled {
        return (StatusCode::FORBIDDEN, axum::Json(json!({ "error": "app_not_enabled" }))).into_response();
    }

    let forced_page_size = *st.members_page_size.lock().unwrap();
    let limit = q.limit.unwrap_or(200).min(forced_page_size).max(1);
    let offset: usize = match q.cursor {
        None => 0,
        Some(ref c) => match c.strip_prefix("page:").and_then(|n| n.parse::<usize>().ok()) {
            Some(o) => o,
            None => {
                return (
                    StatusCode::BAD_REQUEST,
                    axum::Json(json!({ "error": "invalid_cursor" })),
                )
                    .into_response();
            }
        },
    };
    let slice: Vec<&OrgMember> = org.members.iter().skip(offset).take(limit).collect();
    let next_cursor = if offset + slice.len() < org.members.len() {
        Some(format!("page:{}", offset + slice.len()))
    } else {
        None
    };

    axum::Json(json!({
        "organisation_id": org_id,
        "members": slice,
        "next_cursor": next_cursor
    }))
    .into_response()
}

async fn start_fake_orgs_server() -> (String, FakeOrgsState) {
    let st = FakeOrgsState::new();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    let router = Router::new()
        .route("/api/apps/organisations", get(fake_get_organisations))
        .route("/api/apps/organisations/{id}/members", get(fake_get_org_members))
        .with_state(st.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (base_url, st)
}

fn person_id(actor: &Actor) -> Uuid {
    match actor {
        Actor::Person { person_id } => *person_id,
        _ => panic!("expected Actor::Person"),
    }
}

async fn suite_person(app: &TestApp, issuer: &str, sub: &str, email: &str, name: &str) -> Actor {
    let mut tx = app.store.begin_unscoped().await.unwrap();
    let p = access::upsert_person(&mut tx, issuer, sub, email, name, app.now())
        .await
        .unwrap();
    tx.commit().await.unwrap();
    Actor::Person { person_id: p.id }
}

async fn send(app: &TestApp, req: Request<Body>) -> (StatusCode, Value) {
    let res = visibooks_server::router(app.state.clone()).oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, body)
}

async fn post_company(app: &TestApp, actor: &Actor, body: Value) -> (StatusCode, Value) {
    send(
        app,
        Request::post("/api/companies")
            .header("x-dev-person", person_id(actor).to_string())
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap(),
    )
    .await
}

async fn get_companies(app: &TestApp, actor: &Actor) -> (StatusCode, Value) {
    send(
        app,
        Request::get("/api/companies")
            .header("x-dev-person", person_id(actor).to_string())
            .body(Body::empty())
            .unwrap(),
    )
    .await
}

async fn grant_count_for(app: &TestApp, company_id: Uuid) -> i64 {
    let mut tx = app.store.begin_unscoped().await.unwrap();
    let n = access::grant_count(&mut tx, company_id).await.unwrap();
    tx.rollback().await.ok();
    n
}

#[tokio::test]
async fn hosted_company_create_requires_org_and_admin_or_owner_and_writes_no_grants() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let (base_url, fake) = start_fake_orgs_server().await;

    // Self-hosted rejects `organisation_id` and continues creating with NULL as today.
    let self_hosted_owner = app.person("Self Hosted").await;
    let (s, _) = post_company(
        &app,
        &self_hosted_owner,
        json!({ "name": "Bad Org", "organisation_id": Uuid::new_v4() }),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);

    let (s, self_co) = post_company(&app, &self_hosted_owner, json!({ "name": "Self Co" })).await;
    assert_eq!(s, StatusCode::CREATED);
    assert!(self_co["company"].get("organisation_id").is_none());

    // Switch to hosted mode.
    app.state.organisations = Some(Arc::new(
        OrganisationsClient::new(&base_url, TEST_CLIENT_ID, TEST_CLIENT_SECRET).unwrap(),
    ));

    let org_enabled = Uuid::new_v4();
    let org_disabled = Uuid::new_v4();
    fake.add_org(org_enabled, "Northwind", true);
    fake.add_org(org_disabled, "Disabled Org", false);

    let owner_sub = format!("sub-owner-{}", Uuid::new_v4());
    let admin_sub = format!("sub-admin-{}", Uuid::new_v4());
    let member_sub = format!("sub-member-{}", Uuid::new_v4());
    let outsider_sub = format!("sub-outsider-{}", Uuid::new_v4());

    fake.set_member(
        org_enabled,
        &owner_sub,
        "Olive Owner",
        "olive@example.test",
        OrgRole::Owner,
    );
    fake.set_member(org_enabled, &admin_sub, "Ada Admin", "ada@example.test", OrgRole::Admin);
    fake.set_member(
        org_enabled,
        &member_sub,
        "Max Member",
        "max@example.test",
        OrgRole::Member,
    );
    fake.set_member(
        org_disabled,
        &owner_sub,
        "Olive Owner",
        "olive@example.test",
        OrgRole::Owner,
    );
    fake.register_subject(&outsider_sub);

    let owner = suite_person(&app, &base_url, &owner_sub, "olive@example.test", "Olive Owner").await;
    let admin = suite_person(&app, &base_url, &admin_sub, "ada@example.test", "Ada Admin").await;
    let member = suite_person(&app, &base_url, &member_sub, "max@example.test", "Max Member").await;
    let outsider = suite_person(&app, &base_url, &outsider_sub, "out@example.test", "Outsider").await;

    // Missing organisation_id -> 422 organisation_id_required.
    let (s, body) = post_company(&app, &owner, json!({ "name": "Missing Org Co" })).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "organisation_id_required");

    // Regular member cannot create a company.
    let (s, _) = post_company(
        &app,
        &member,
        json!({ "name": "Member Co", "organisation_id": org_enabled }),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // Non-member (`not_a_member`) cannot create a company.
    let (s, _) = post_company(
        &app,
        &outsider,
        json!({ "name": "Outsider Co", "organisation_id": org_enabled }),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // Organisation with `app_enabled: false` cannot create a company.
    let (s, _) = post_company(
        &app,
        &owner,
        json!({ "name": "Disabled Co", "organisation_id": org_disabled }),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // Org owner creates a company: returns computed `owner` and writes ZERO rows to `grants`.
    let (s, owner_co) = post_company(
        &app,
        &owner,
        json!({ "name": "Owner Books", "organisation_id": org_enabled }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    assert_eq!(owner_co["company"]["organisation_id"], org_enabled.to_string());
    assert_eq!(owner_co["role"], "owner");
    assert_eq!(owner_co["permissions"]["admin"], true);
    let c1: Uuid = owner_co["company"]["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(grant_count_for(&app, c1).await, 0);

    // Org admin creates a second company in the same org: returns computed `admin` and writes ZERO rows to `grants`.
    let (s, admin_co) = post_company(
        &app,
        &admin,
        json!({ "name": "Admin Books", "organisation_id": org_enabled }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    assert_eq!(admin_co["company"]["organisation_id"], org_enabled.to_string());
    assert_eq!(admin_co["role"], "admin");
    assert_eq!(admin_co["permissions"]["admin"], true);
    let c2: Uuid = admin_co["company"]["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(grant_count_for(&app, c2).await, 0);

    // Wrong Basic credentials fail closed with 503 organisations_unavailable.
    app.state.organisations = Some(Arc::new(
        OrganisationsClient::new(&base_url, TEST_CLIENT_ID, "wrong-secret").unwrap(),
    ));
    let (s, body) = post_company(
        &app,
        &owner,
        json!({ "name": "Bad Auth Co", "organisation_id": org_enabled }),
    )
    .await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"]["code"], "organisations_unavailable");
}

#[tokio::test]
async fn hosted_access_computed_owner_admin_granted_member_ungranted_and_stale_grant() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let (base_url, fake) = start_fake_orgs_server().await;
    app.state.organisations = Some(Arc::new(
        OrganisationsClient::new(&base_url, TEST_CLIENT_ID, TEST_CLIENT_SECRET).unwrap(),
    ));

    let org_id = Uuid::new_v4();
    fake.add_org(org_id, "Granite LLC", true);

    let owner_sub = format!("sub-owner-{}", Uuid::new_v4());
    let admin_sub = format!("sub-admin-{}", Uuid::new_v4());
    let granted_sub = format!("sub-granted-{}", Uuid::new_v4());
    let ungranted_sub = format!("sub-ungranted-{}", Uuid::new_v4());
    let stale_sub = format!("sub-stale-{}", Uuid::new_v4());

    fake.set_member(org_id, &owner_sub, "Olive Owner", "olive@example.test", OrgRole::Owner);
    fake.set_member(org_id, &admin_sub, "Ada Admin", "ada@example.test", OrgRole::Admin);
    fake.set_member(
        org_id,
        &granted_sub,
        "Gina Granted",
        "gina@example.test",
        OrgRole::Member,
    );
    fake.set_member(
        org_id,
        &ungranted_sub,
        "Uma Ungranted",
        "uma@example.test",
        OrgRole::Member,
    );
    fake.register_subject(&stale_sub); // NOT a member of org_id

    let owner = suite_person(&app, &base_url, &owner_sub, "olive@example.test", "Olive Owner").await;
    let admin = suite_person(&app, &base_url, &admin_sub, "ada@example.test", "Ada Admin").await;
    let granted = suite_person(&app, &base_url, &granted_sub, "gina@example.test", "Gina Granted").await;
    let ungranted = suite_person(&app, &base_url, &ungranted_sub, "uma@example.test", "Uma Ungranted").await;
    let stale = suite_person(&app, &base_url, &stale_sub, "sam@example.test", "Sam Stale").await;

    let (s, co1_res) = post_company(
        &app,
        &owner,
        json!({ "name": "Granite Ops", "organisation_id": org_id }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    let c1: Uuid = co1_res["company"]["id"].as_str().unwrap().parse().unwrap();

    let (s, co2_res) = post_company(
        &app,
        &owner,
        json!({ "name": "Granite HoldCo", "organisation_id": org_id }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    let c2: Uuid = co2_res["company"]["id"].as_str().unwrap().parse().unwrap();

    // 1. Computed owner: full access without any stored grant row.
    let info = TestApp::ok(app.run(&owner, c1, "company.get", empty()).await);
    assert_eq!(info["access"]["role"], "owner");
    assert_eq!(info["access"]["permissions"]["admin"], true);
    TestApp::ok(
        app.run(&owner, c1, "company.rename", json!({ "name": "Granite Operations" }))
            .await,
    );

    // Computed owner can run ledger_export.create (rechecks role inside command) and intercompany accounts.
    app.open_books(&owner, c1, "2026-01-01").await;
    TestApp::ok(
        app.run(
            &owner,
            c1,
            "account.create",
            json!({
                "number": "1900",
                "name": "Due from HoldCo",
                "account_type": "asset",
                "counterparty_company_id": c2
            }),
        )
        .await,
    );
    TestApp::ok(app.run(&owner, c1, "ledger_export.create", empty()).await);

    // 2. Computed admin: admin access without any stored grant row, but cannot grant `owner`.
    let admin_info = TestApp::ok(app.run(&admin, c1, "company.get", empty()).await);
    assert_eq!(admin_info["access"]["role"], "admin");
    assert_eq!(admin_info["access"]["permissions"]["admin"], true);
    assert_eq!(
        code(
            app.run(
                &admin,
                c1,
                "grant.set",
                json!({ "person_id": person_id(&granted), "role": "owner" })
            )
            .await
        ),
        "owner_required"
    );
    TestApp::ok(
        app.run(
            &admin,
            c1,
            "grant.set",
            json!({ "person_id": person_id(&granted), "role": "accountant" }),
        )
        .await,
    );
    TestApp::ok(app.run(&admin, c1, "ledger_export.create", empty()).await);

    // Computed owner CAN grant and then remove an explicit `owner` grant without hitting `last_owner`.
    TestApp::ok(
        app.run(
            &owner,
            c1,
            "grant.set",
            json!({ "person_id": person_id(&granted), "role": "owner" }),
        )
        .await,
    );
    TestApp::ok(
        app.run(
            &owner,
            c1,
            "grant.set",
            json!({ "person_id": person_id(&granted), "role": "accountant" }),
        )
        .await,
    );

    // Confirm neither org owner nor org admin was ever written to `grants`.
    let mut tx = app.store.begin_unscoped().await.unwrap();
    assert_eq!(access::role_of(&mut tx, c1, person_id(&owner)).await.unwrap(), None);
    assert_eq!(access::role_of(&mut tx, c1, person_id(&admin)).await.unwrap(), None);
    tx.rollback().await.ok();

    // 3. Granted member (`accountant`): can read & prepare/post, refused on admin commands.
    let g_info = TestApp::ok(app.run(&granted, c1, "company.get", empty()).await);
    assert_eq!(g_info["access"]["role"], "accountant");
    assert_eq!(g_info["access"]["permissions"]["post"], true);
    assert_eq!(g_info["access"]["permissions"]["admin"], false);
    assert_eq!(
        code(app.run(&granted, c1, "company.rename", json!({ "name": "Nope" })).await),
        "forbidden"
    );
    assert_eq!(code(app.run(&granted, c1, "grant.list", empty()).await), "forbidden");

    // 4. Member with NO grant: refused as `not_found`.
    assert_eq!(code(app.run(&ungranted, c1, "company.get", empty()).await), "not_found");

    // 5. Non-member with a STALE grant (even `owner`): refused as `not_found`!
    app.grant(c1, &stale, Role::Owner).await;
    assert_eq!(code(app.run(&stale, c1, "company.get", empty()).await), "not_found");
    assert_eq!(
        code(app.run(&stale, c1, "company.rename", json!({ "name": "Stolen" })).await),
        "not_found"
    );
}

#[tokio::test]
async fn hosted_membership_cache_hits_and_expires_after_five_minutes() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let (base_url, fake) = start_fake_orgs_server().await;
    app.state.organisations = Some(Arc::new(
        OrganisationsClient::new(&base_url, TEST_CLIENT_ID, TEST_CLIENT_SECRET).unwrap(),
    ));

    let org_id = Uuid::new_v4();
    fake.add_org(org_id, "Cache Co", true);

    let owner_sub = format!("sub-owner-{}", Uuid::new_v4());
    let admin_sub = format!("sub-admin-{}", Uuid::new_v4());
    let member_sub = format!("sub-member-{}", Uuid::new_v4());
    fake.set_member(org_id, &owner_sub, "Owner", "owner@example.test", OrgRole::Owner);
    fake.set_member(org_id, &admin_sub, "Admin", "admin@example.test", OrgRole::Admin);
    fake.set_member(org_id, &member_sub, "Member", "member@example.test", OrgRole::Member);

    let owner = suite_person(&app, &base_url, &owner_sub, "owner@example.test", "Owner").await;
    let admin = suite_person(&app, &base_url, &admin_sub, "admin@example.test", "Admin").await;
    let member = suite_person(&app, &base_url, &member_sub, "member@example.test", "Member").await;

    let (s, co_res) = post_company(
        &app,
        &owner,
        json!({ "name": "Cache Books", "organisation_id": org_id }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    let company_id: Uuid = co_res["company"]["id"].as_str().unwrap().parse().unwrap();
    app.grant(company_id, &member, Role::Accountant).await;

    let before_count = fake.orgs_request_count();

    // First command by `member` hits fake org server once and populates the 5-minute cache.
    TestApp::ok(app.run(&member, company_id, "company.get", empty()).await);
    assert_eq!(fake.orgs_request_count(), before_count + 1);

    // Repeated calls within 5 minutes use the cache (no additional HTTP call).
    TestApp::ok(app.run(&member, company_id, "company.get", empty()).await);
    assert_eq!(fake.orgs_request_count(), before_count + 1);

    // Also warm cache for `admin`.
    TestApp::ok(app.run(&admin, company_id, "company.get", empty()).await);
    assert_eq!(fake.orgs_request_count(), before_count + 2);

    // Now: `member` leaves the organisation, and `admin` is demoted to regular `member` (with no grant).
    fake.remove_member(org_id, &member_sub);
    fake.set_member(org_id, &admin_sub, "Admin", "admin@example.test", OrgRole::Member);

    // At +4m 59s, cached membership is still fresh.
    let t0 = app.now();
    app.set_now(t0 + Duration::seconds(299));
    TestApp::ok(app.run(&member, company_id, "company.get", empty()).await);
    TestApp::ok(app.run(&admin, company_id, "company.get", empty()).await);
    assert_eq!(fake.orgs_request_count(), before_count + 2);

    // At +5m 01s, cache expires: both re-fetch and lose access!
    app.set_now(t0 + Duration::seconds(301));
    assert_eq!(
        code(app.run(&member, company_id, "company.get", empty()).await),
        "not_found"
    );
    assert_eq!(
        code(app.run(&admin, company_id, "company.get", empty()).await),
        "not_found"
    );
    assert_eq!(fake.orgs_request_count(), before_count + 4);

    // Flip `app_enabled` off on the org: `owner` loses access once cache expires too.
    TestApp::ok(app.run(&owner, company_id, "company.get", empty()).await);
    fake.set_app_enabled(org_id, false);
    app.set_now(t0 + Duration::seconds(602));
    assert_eq!(
        code(app.run(&owner, company_id, "company.get", empty()).await),
        "not_found"
    );
}

#[tokio::test]
async fn hosted_company_list_spans_enabled_organisations_and_drops_revoked_and_disabled() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let (base_url, fake) = start_fake_orgs_server().await;
    app.state.organisations = Some(Arc::new(
        OrganisationsClient::new(&base_url, TEST_CLIENT_ID, TEST_CLIENT_SECRET).unwrap(),
    ));

    let org_a = Uuid::new_v4();
    let org_b = Uuid::new_v4();
    let org_c = Uuid::new_v4();
    let org_disabled = Uuid::new_v4();
    let org_left = Uuid::new_v4();
    fake.add_org(org_a, "Org A", true);
    fake.add_org(org_b, "Org B", true);
    fake.add_org(org_c, "Org C", true);
    fake.add_org(org_disabled, "Org Disabled", false);
    fake.add_org(org_left, "Org Left", true);

    let bookkeeper_sub = format!("sub-bk-{}", Uuid::new_v4());
    fake.set_member(
        org_a,
        &bookkeeper_sub,
        "Pat Bookkeeper",
        "pat@example.test",
        OrgRole::Owner,
    );
    fake.set_member(
        org_b,
        &bookkeeper_sub,
        "Pat Bookkeeper",
        "pat@example.test",
        OrgRole::Admin,
    );
    fake.set_member(
        org_c,
        &bookkeeper_sub,
        "Pat Bookkeeper",
        "pat@example.test",
        OrgRole::Member,
    );
    fake.set_member(
        org_disabled,
        &bookkeeper_sub,
        "Pat Bookkeeper",
        "pat@example.test",
        OrgRole::Owner,
    );
    // Pat is NOT a member of `org_left`.

    let pat = suite_person(&app, &base_url, &bookkeeper_sub, "pat@example.test", "Pat Bookkeeper").await;
    let pat_id = person_id(&pat);

    let mut tx = app.store.begin_unscoped().await.unwrap();
    let c_a1 = access::create_company_in_organisation(&mut tx, "Alpha One", "USD", 1, org_a, app.now())
        .await
        .unwrap();
    let c_a2 = access::create_company_in_organisation(&mut tx, "Alpha Two", "USD", 1, org_a, app.now())
        .await
        .unwrap();
    let c_b1 = access::create_company_in_organisation(&mut tx, "Beta One", "USD", 1, org_b, app.now())
        .await
        .unwrap();
    let c_c_granted = access::create_company_in_organisation(&mut tx, "Client Granted", "USD", 1, org_c, app.now())
        .await
        .unwrap();
    let c_c_ungranted = access::create_company_in_organisation(&mut tx, "Client Hidden", "USD", 1, org_c, app.now())
        .await
        .unwrap();
    let c_disabled =
        access::create_company_in_organisation(&mut tx, "Disabled Org Co", "USD", 1, org_disabled, app.now())
            .await
            .unwrap();
    let c_left = access::create_company_in_organisation(&mut tx, "Left Org Co", "USD", 1, org_left, app.now())
        .await
        .unwrap();
    let c_unlinked = access::create_company(&mut tx, "Standalone Granted", pat_id, app.now())
        .await
        .unwrap();
    access::set_grant(&mut tx, c_c_granted.id, pat_id, Role::Accountant, app.now())
        .await
        .unwrap();
    access::set_grant(&mut tx, c_disabled.id, pat_id, Role::Owner, app.now())
        .await
        .unwrap();
    access::set_grant(&mut tx, c_left.id, pat_id, Role::Viewer, app.now())
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let (status, body) = get_companies(&app, &pat).await;
    assert_eq!(status, StatusCode::OK);
    let companies = body["companies"].as_array().unwrap();

    let got: Vec<(Uuid, &str, Option<&str>)> = companies
        .iter()
        .map(|c| {
            (
                c["id"].as_str().unwrap().parse::<Uuid>().unwrap(),
                c["role"].as_str().unwrap(),
                c.get("organisation_id").and_then(Value::as_str),
            )
        })
        .collect();

    assert_eq!(got.len(), 5, "got: {got:?}");
    let org_a_s = org_a.to_string();
    let org_b_s = org_b.to_string();
    let org_c_s = org_c.to_string();
    assert!(got.contains(&(c_a1.id, "owner", Some(org_a_s.as_str()))));
    assert!(got.contains(&(c_a2.id, "owner", Some(org_a_s.as_str()))));
    assert!(got.contains(&(c_b1.id, "admin", Some(org_b_s.as_str()))));
    assert!(got.contains(&(c_c_granted.id, "accountant", Some(org_c_s.as_str()))));
    assert!(got.contains(&(c_unlinked.id, "owner", None)));

    // Excluded: ungranted company in member org, disabled org, and left org with stale grant.
    assert!(!got.iter().any(|(id, _, _)| *id == c_c_ungranted.id));
    assert!(!got.iter().any(|(id, _, _)| *id == c_disabled.id));
    assert!(!got.iter().any(|(id, _, _)| *id == c_left.id));
}

async fn create_fake_rails_schema(pool: &PgPool) {
    let ddl = [
        "CREATE SCHEMA IF NOT EXISTS rails",
        "CREATE TABLE IF NOT EXISTS rails.teams (
            id bigint PRIMARY KEY,
            name varchar NOT NULL,
            slug varchar NOT NULL,
            currency varchar NOT NULL DEFAULT 'USD',
            fiscal_year_start_month integer NOT NULL DEFAULT 1,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.users (
            id bigint PRIMARY KEY,
            email varchar NOT NULL,
            name varchar,
            slug varchar NOT NULL,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.memberships (
            id bigint PRIMARY KEY,
            team_id bigint NOT NULL,
            user_id bigint NOT NULL,
            role integer NOT NULL DEFAULT 0,
            books_role integer,
            books_scopes varchar[],
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.api_keys (
            id bigint PRIMARY KEY,
            user_id bigint NOT NULL,
            name varchar NOT NULL,
            key_prefix varchar NOT NULL,
            key_digest varchar NOT NULL UNIQUE,
            scopes jsonb DEFAULT '[]'::jsonb,
            books_owner_type varchar,
            books_owner_id bigint,
            expires_at timestamp,
            paused_at timestamp,
            paused_by_id bigint,
            revoked_at timestamp,
            revoked_by_id bigint,
            last_used_at timestamp,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
    ];
    for stmt in ddl {
        sqlx::query(stmt).execute(pool).await.unwrap();
    }
}

#[tokio::test]
async fn hosted_rails_importer_refuses_unauthorized_and_matches_members_reports_to_invite_skips_agent_keys() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let (base_url, fake) = start_fake_orgs_server().await;
    // Force multi-page pagination (page size 2) on `/api/apps/organisations/{id}/members`.
    *fake.members_page_size.lock().unwrap() = 2;

    app.state.organisations = Some(Arc::new(
        OrganisationsClient::new(&base_url, TEST_CLIENT_ID, TEST_CLIENT_SECRET).unwrap(),
    ));

    let pool = app.store.pool().clone();
    create_fake_rails_schema(&pool).await;

    let ts = app.now().naive_utc();
    let team_id: i64 = 9001;
    let u_owner: i64 = 101;
    let u_admin: i64 = 102;
    let u_controller: i64 = 103;
    let u_viewer: i64 = 104;
    let u_unmatched_1: i64 = 105;
    let u_unmatched_2: i64 = 106;

    sqlx::query(
        "INSERT INTO rails.teams (id, name, slug, currency, fiscal_year_start_month, created_at, updated_at)
         VALUES ($1, 'Legacy Northwind Co', 'legacy-northwind', 'USD', 1, $2, $2)",
    )
    .bind(team_id)
    .bind(ts)
    .execute(&pool)
    .await
    .unwrap();

    for (uid, email, name) in [
        (u_owner, "OLIVE@example.test", "Olive Legacy"),
        (u_admin, "ada@example.test", "Ada Legacy"),
        (u_controller, "Bob.Ctrl@Example.Test", "Bob Controller"),
        (u_viewer, "cara@example.test", "Cara Viewer"),
        (u_unmatched_1, "former@example.test", "Former Staff"),
        (u_unmatched_2, "outside@example.test", "Outside CPA"),
    ] {
        sqlx::query(
            "INSERT INTO rails.users (id, email, name, slug, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $5)",
        )
        .bind(uid)
        .bind(email)
        .bind(name)
        .bind(format!("u-{uid}"))
        .bind(ts)
        .execute(&pool)
        .await
        .unwrap();
    }

    for (mid, uid, role, books_role) in [
        (201_i64, u_owner, 2, Some(4)),       // admin in Rails -> org owner (computed, no grant)
        (202_i64, u_admin, 2, Some(4)),       // admin in Rails -> org admin (computed, no grant)
        (203_i64, u_controller, 1, Some(3)),  // controller -> accountant grant
        (204_i64, u_viewer, 0, Some(0)),      // viewer -> viewer grant
        (205_i64, u_unmatched_1, 1, Some(3)), // not in org -> to_invite (accountant)
        (206_i64, u_unmatched_2, 0, Some(1)), // auditor -> to_invite (viewer)
    ] {
        sqlx::query(
            "INSERT INTO rails.memberships (id, team_id, user_id, role, books_role, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $6)",
        )
        .bind(mid)
        .bind(team_id)
        .bind(uid)
        .bind(role)
        .bind(books_role)
        .bind(ts)
        .execute(&pool)
        .await
        .unwrap();
    }

    // Seed an active Rails API key that MUST NOT be carried across on hosted import.
    sqlx::query(
        "INSERT INTO rails.api_keys (
             id, user_id, name, key_prefix, key_digest, scopes,
             books_owner_type, books_owner_id, created_at, updated_at
         ) VALUES (
             301, $1, 'Old Nightly Bot', 'vk_000000301', 'digest_301', '[\"agent:read\"]'::jsonb,
             'Team', $2, $3, $3
         )",
    )
    .bind(u_owner)
    .bind(team_id)
    .bind(ts)
    .execute(&pool)
    .await
    .unwrap();

    let org_id = Uuid::new_v4();
    let other_org_id = Uuid::new_v4();
    fake.add_org(org_id, "Northwind Suite Org", true);
    fake.add_org(other_org_id, "Other Org", true);

    let owner_sub = format!("sub-imp-owner-{}", Uuid::new_v4());
    let admin_sub = format!("sub-imp-admin-{}", Uuid::new_v4());
    let ctrl_sub = format!("sub-imp-ctrl-{}", Uuid::new_v4());
    let viewer_sub = format!("sub-imp-viewer-{}", Uuid::new_v4());
    let outsider_sub = format!("sub-imp-outsider-{}", Uuid::new_v4());

    fake.set_member(org_id, &owner_sub, "Olive Suite", "olive@example.test", OrgRole::Owner);
    fake.set_member(org_id, &admin_sub, "Ada Suite", "ada@example.test", OrgRole::Admin);
    fake.set_member(org_id, &ctrl_sub, "Bob Suite", "bob.ctrl@example.test", OrgRole::Member);
    fake.set_member(org_id, &viewer_sub, "Cara Suite", "cara@example.test", OrgRole::Member);
    fake.set_member(
        other_org_id,
        &owner_sub,
        "Olive Suite",
        "olive@example.test",
        OrgRole::Owner,
    );
    fake.register_subject(&outsider_sub);

    let opts = ImportOptions {
        rails_url: String::new(),
        target_url: String::new(),
        rails_company_id: team_id,
        dry_run: false,
        rails_schema: Some("rails".into()),
        issuer: DEFAULT_ISSUER.into(),
        now: app.now(),
    };

    let make_target = |target_org: Uuid, runner: &str, secret: &str| HostedImportTarget {
        organisation_id: target_org,
        runner_subject: runner.to_owned(),
        suite_issuer: base_url.clone(),
        organisations_url: base_url.clone(),
        client_id: TEST_CLIENT_ID.to_owned(),
        client_secret: secret.to_owned(),
    };

    // 1. Refused when runner is NOT a member of the target organisation.
    let err = run_hosted_import_on_pools(
        &pool,
        &app.store,
        &opts,
        &make_target(org_id, &outsider_sub, TEST_CLIENT_SECRET),
        default_importers(),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("not a member"), "{err}");

    // 2. Refused when runner is only a regular `member` (not owner/admin).
    let err = run_hosted_import_on_pools(
        &pool,
        &app.store,
        &opts,
        &make_target(org_id, &ctrl_sub, TEST_CLIENT_SECRET),
        default_importers(),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("owner or admin"), "{err}");

    // 3. Refused when `app_enabled` is false.
    fake.set_app_enabled(org_id, false);
    let err = run_hosted_import_on_pools(
        &pool,
        &app.store,
        &opts,
        &make_target(org_id, &owner_sub, TEST_CLIENT_SECRET),
        default_importers(),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("not enabled"), "{err}");
    fake.set_app_enabled(org_id, true);

    // 4. Refused with invalid HTTP Basic credentials.
    let err = run_hosted_import_on_pools(
        &pool,
        &app.store,
        &opts,
        &make_target(org_id, &owner_sub, "wrong-secret"),
        default_importers(),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("401"), "{err}");

    // Verify NOTHING was written to VisiBooks after all four refusals.
    let mut tx = app.store.begin_unscoped().await.unwrap();
    assert!(
        import::find_company_by_rails_id(&mut tx, "teams", team_id)
            .await
            .unwrap()
            .is_none()
    );
    tx.rollback().await.ok();

    // 5. Succeeds when runner is an admin of the target organisation.
    let members_before = fake.members_request_count();
    let report = run_hosted_import_on_pools(
        &pool,
        &app.store,
        &opts,
        &make_target(org_id, &admin_sub, TEST_CLIENT_SECRET),
        default_importers(),
    )
    .await
    .unwrap();
    assert_eq!(report.organisation_id, Some(org_id));
    // 4 members with page size 2 required 2 paginated requests.
    assert_eq!(fake.members_request_count() - members_before, 2);

    // Verify company row has `organisation_id = Some(org_id)`.
    let mut tx = app.store.begin(report.company_id).await.unwrap();
    let company = access::get_company(&mut tx, report.company_id).await.unwrap().unwrap();
    assert_eq!(company.name, "Legacy Northwind Co");
    assert_eq!(company.organisation_id, Some(org_id));

    // Matched members imported into `people` under `(suite_issuer, member.sub)`.
    let p_owner = import::lookup_id(&mut tx, report.company_id, "users", u_owner)
        .await
        .unwrap()
        .expect("owner matched");
    let p_admin = import::lookup_id(&mut tx, report.company_id, "users", u_admin)
        .await
        .unwrap()
        .expect("admin matched");
    let p_ctrl = import::lookup_id(&mut tx, report.company_id, "users", u_controller)
        .await
        .unwrap()
        .expect("controller matched");
    let p_viewer = import::lookup_id(&mut tx, report.company_id, "users", u_viewer)
        .await
        .unwrap()
        .expect("viewer matched");

    // Unmatched Rails users were NOT imported into `people`.
    assert!(
        import::lookup_id(&mut tx, report.company_id, "users", u_unmatched_1)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        import::lookup_id(&mut tx, report.company_id, "users", u_unmatched_2)
            .await
            .unwrap()
            .is_none()
    );
    let unmatched_people_count: i64 = sqlx::query(
        "SELECT count(*) AS n FROM people WHERE lower(email) IN ('former@example.test', 'outside@example.test')",
    )
    .fetch_one(&mut *tx)
    .await
    .unwrap()
    .get("n");
    assert_eq!(unmatched_people_count, 0);

    // Org owner & admin have NO stored `grants` rows (computed!), while org members got their old roles!
    assert_eq!(
        access::role_of(&mut tx, report.company_id, p_owner).await.unwrap(),
        None
    );
    assert_eq!(
        access::role_of(&mut tx, report.company_id, p_admin).await.unwrap(),
        None
    );
    assert_eq!(
        access::role_of(&mut tx, report.company_id, p_ctrl).await.unwrap(),
        Some(Role::Accountant)
    );
    assert_eq!(
        access::role_of(&mut tx, report.company_id, p_viewer).await.unwrap(),
        Some(Role::Viewer)
    );

    // Agent keys were NOT imported (zero rows in `agent_keys`).
    let keys = access::list_agent_keys(&mut tx, report.company_id, true).await.unwrap();
    assert!(keys.is_empty(), "agent keys must not be imported on hosted imports");
    tx.rollback().await.ok();

    assert_eq!(report.table("api_keys").unwrap().imported, 0);
    assert_eq!(report.table("api_keys").unwrap().skipped, 1);
    assert!(
        report
            .flagged
            .iter()
            .any(|f| f.table == "api_keys" && f.code == "agent_key_not_imported")
    );

    // Unmatched Rails users are listed in `report.to_invite` with their old roles AND flagged.
    assert_eq!(report.to_invite.len(), 2);
    assert!(report.to_invite.iter().any(|u| {
        u.rails_user_id == u_unmatched_1 && u.email == "former@example.test" && u.role == Role::Accountant
    }));
    assert!(
        report.to_invite.iter().any(|u| {
            u.rails_user_id == u_unmatched_2 && u.email == "outside@example.test" && u.role == Role::Viewer
        })
    );
    assert_eq!(report.flagged.iter().filter(|f| f.code == "to_invite").count(), 2);

    // 6. Idempotent rerun succeeds with 0 new rows and still 0 agent keys.
    let rerun = run_hosted_import_on_pools(
        &pool,
        &app.store,
        &opts,
        &make_target(org_id, &owner_sub, TEST_CLIENT_SECRET),
        default_importers(),
    )
    .await
    .unwrap();
    assert_eq!(rerun.company_id, report.company_id);
    assert_eq!(rerun.totals.imported, 0);
    assert_eq!(rerun.totals.updated, 0);

    // 7. Re-importing the same Rails company into a DIFFERENT organisation is refused.
    let err = run_hosted_import_on_pools(
        &pool,
        &app.store,
        &opts,
        &make_target(other_org_id, &owner_sub, TEST_CLIENT_SECRET),
        default_importers(),
    )
    .await
    .unwrap_err();
    assert!(format!("{err:#}").contains("belongs to organisation"), "{err:#}");

    // 8. End-to-end check on the hosted server:
    //    - Matched owner (computed), admin (computed), controller (accountant), viewer all work.
    //    - An unmatched user signing in via OIDC with `former@example.test` gets NO access!
    let owner_actor = Actor::Person { person_id: p_owner };
    let admin_actor = Actor::Person { person_id: p_admin };
    let ctrl_actor = Actor::Person { person_id: p_ctrl };
    let viewer_actor = Actor::Person { person_id: p_viewer };

    assert_eq!(
        TestApp::ok(app.run(&owner_actor, report.company_id, "company.get", empty()).await)["access"]["role"],
        "owner"
    );
    assert_eq!(
        TestApp::ok(app.run(&admin_actor, report.company_id, "company.get", empty()).await)["access"]["role"],
        "admin"
    );
    assert_eq!(
        TestApp::ok(app.run(&ctrl_actor, report.company_id, "company.get", empty()).await)["access"]["role"],
        "accountant"
    );
    assert_eq!(
        TestApp::ok(app.run(&viewer_actor, report.company_id, "company.get", empty()).await)["access"]["role"],
        "viewer"
    );

    let former_sub = format!("sub-former-{}", Uuid::new_v4());
    fake.register_subject(&former_sub);
    let former_resolved = auth::resolve_identity(
        &app.store,
        &Identity {
            issuer: base_url.clone(),
            subject: former_sub,
            email: "former@example.test".into(),
            name: "Former Staff".into(),
            apps: None,
        },
        app.now(),
    )
    .await
    .unwrap();
    let former_actor = Actor::Person {
        person_id: former_resolved.person.id,
    };
    assert_eq!(
        code(app.run(&former_actor, report.company_id, "company.get", empty()).await),
        "not_found"
    );
}

#[tokio::test]
async fn hosted_company_list_checks_granted_companies_beyond_the_suites_twenty_organisation_answer() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let (base_url, fake) = start_fake_orgs_server().await;
    app.state.organisations = Some(Arc::new(
        OrganisationsClient::new(&base_url, TEST_CLIENT_ID, TEST_CLIENT_SECRET).unwrap(),
    ));

    let sub = format!("sub-firm-{}", Uuid::new_v4());
    // Twenty client organisations sort before the last one, so the suite's
    // capped answer leaves out "Zulu Client".
    let mut early_orgs = Vec::new();
    for i in 0..20 {
        let org = Uuid::new_v4();
        fake.add_org(org, &format!("Client {i:02}"), true);
        fake.set_member(org, &sub, "Firm Bookkeeper", "firm@example.test", OrgRole::Member);
        early_orgs.push(org);
    }
    let org_zulu = Uuid::new_v4();
    fake.add_org(org_zulu, "Zulu Client", true);
    fake.set_member(org_zulu, &sub, "Firm Bookkeeper", "firm@example.test", OrgRole::Member);
    let org_gone = Uuid::new_v4();
    fake.add_org(org_gone, "Zz Former Client", true);

    let firm = suite_person(&app, &base_url, &sub, "firm@example.test", "Firm Bookkeeper").await;
    let firm_id = person_id(&firm);

    let mut tx = app.store.begin_unscoped().await.unwrap();
    let early = access::create_company_in_organisation(&mut tx, "Early Books", "USD", 1, early_orgs[0], app.now())
        .await
        .unwrap();
    let zulu = access::create_company_in_organisation(&mut tx, "Zulu Books", "USD", 1, org_zulu, app.now())
        .await
        .unwrap();
    let gone = access::create_company_in_organisation(&mut tx, "Former Books", "USD", 1, org_gone, app.now())
        .await
        .unwrap();
    for c in [&early, &zulu, &gone] {
        access::set_grant(&mut tx, c.id, firm_id, Role::Accountant, app.now())
            .await
            .unwrap();
    }
    tx.commit().await.unwrap();

    let (status, body) = get_companies(&app, &firm).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let ids: Vec<Uuid> = body["companies"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap().parse().unwrap())
        .collect();
    assert!(ids.contains(&early.id), "{ids:?}");
    assert!(
        ids.contains(&zulu.id),
        "a granted company in an organisation past the suite's 20-organisation answer must still be listed: {ids:?}"
    );
    assert!(
        !ids.contains(&gone.id),
        "a stale grant without membership stays hidden: {ids:?}"
    );
}

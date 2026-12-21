//! Integration tests for issue #231: suite membership webhooks, hourly
//! reconciliation, suite-backed invitations with pending grants, and paid seat
//! additions/refusals against a local fake suite server (`axum` on `127.0.0.1:0`).

mod common;

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::header::{AUTHORIZATION, LOCATION};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use chrono::{Duration, Utc};
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::organisation::{OrgMember, OrgRole, normalize_email};
use visibooks_domain::permissions::Role;
use visibooks_domain::suite_membership::sign_webhook;
use visibooks_server::Actor;
use visibooks_server::auth::{self, DEFAULT_APP_ACCESS_CLAIM, DEFAULT_APP_KEY, SuiteAuthConfig};
use visibooks_server::mailer::RecordingMailer;
use visibooks_server::organisations::OrganisationsClient;
use visibooks_server::suite_membership::{
    MEMBERSHIP_WEBHOOK_PATH, MembershipReconciler, WebhookConfig, reconcile_organisations,
};
use visibooks_store::access;

const TEST_CLIENT_ID: &str = "test_books_client";
const TEST_CLIENT_SECRET: &str = "test_books_secret";
const TEST_WEBHOOK_SECRET: &str = "test-webhook-signing-secret-0123456789";
const TEST_WEBHOOK_PREV_SECRET: &str = "test-webhook-previous-secret-9876543210";

#[derive(Clone)]
struct FakeOrg {
    id: Uuid,
    name: String,
    app_enabled: bool,
    members: Vec<OrgMember>,
    pending_invitations: HashMap<String, (Uuid, chrono::DateTime<Utc>)>,
    seat_behavior: SeatBehavior,
}

#[derive(Clone)]
enum SeatBehavior {
    Covered {
        seat_count: i64,
        seats_used: i64,
        max_seats: i64,
    },
    Added {
        seat_count: i64,
        seats_used: i64,
        max_seats: i64,
    },
    Refused {
        status: u16,
        error: String,
    },
}

#[derive(Clone)]
struct FakeSuiteState {
    expected_auth: String,
    orgs: Arc<Mutex<HashMap<Uuid, FakeOrg>>>,
    known_subjects: Arc<Mutex<Vec<String>>>,
    invite_refusal: Arc<Mutex<Option<(u16, String)>>>,
    last_invite_open_url: Arc<Mutex<Option<String>>>,
    invite_calls: Arc<AtomicUsize>,
    seat_calls: Arc<AtomicUsize>,
    members_page_size: Arc<Mutex<usize>>,
}

impl FakeSuiteState {
    fn new() -> Self {
        let raw = format!("{TEST_CLIENT_ID}:{TEST_CLIENT_SECRET}");
        let expected_auth = format!("Basic {}", STANDARD.encode(raw));
        Self {
            expected_auth,
            orgs: Arc::new(Mutex::new(HashMap::new())),
            known_subjects: Arc::new(Mutex::new(Vec::new())),
            invite_refusal: Arc::new(Mutex::new(None)),
            last_invite_open_url: Arc::new(Mutex::new(None)),
            invite_calls: Arc::new(AtomicUsize::new(0)),
            seat_calls: Arc::new(AtomicUsize::new(0)),
            members_page_size: Arc::new(Mutex::new(200)),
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
                pending_invitations: HashMap::new(),
                seat_behavior: SeatBehavior::Covered {
                    seat_count: 5,
                    seats_used: 2,
                    max_seats: 10,
                },
            },
        );
    }

    fn set_app_enabled(&self, org_id: Uuid, enabled: bool) {
        if let Some(org) = self.orgs.lock().unwrap().get_mut(&org_id) {
            org.app_enabled = enabled;
        }
    }

    fn set_seat_behavior(&self, org_id: Uuid, behavior: SeatBehavior) {
        if let Some(org) = self.orgs.lock().unwrap().get_mut(&org_id) {
            org.seat_behavior = behavior;
        }
    }

    fn set_invite_refusal(&self, refusal: Option<(u16, &str)>) {
        *self.invite_refusal.lock().unwrap() = refusal.map(|(s, e)| (s, e.to_owned()));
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
}

fn check_basic_auth(headers: &HeaderMap, expected: &str) -> bool {
    headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v == expected)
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FakeInviteRequest {
    organisation_id: Uuid,
    inviter_sub: String,
    email: String,
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    open_url: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FakeSeatRequest {
    organisation_id: Uuid,
    sub: String,
}

async fn fake_get_organisations(
    State(st): State<FakeSuiteState>,
    headers: HeaderMap,
    Query(q): Query<OrgsQuery>,
) -> Response {
    if !check_basic_auth(&headers, &st.expected_auth) {
        return (StatusCode::UNAUTHORIZED, axum::Json(json!({ "error": "unauthorized" }))).into_response();
    }
    let Some(sub) = q.sub.filter(|s| !s.is_empty()) else {
        return (StatusCode::NOT_FOUND, axum::Json(json!({ "error": "not_found" }))).into_response();
    };
    if !st.known_subjects.lock().unwrap().iter().any(|s| s == &sub) {
        return (StatusCode::NOT_FOUND, axum::Json(json!({ "error": "not_found" }))).into_response();
    }

    let orgs = st.orgs.lock().unwrap();
    if let Some(target_id) = q.organisation_id {
        let Some(org) = orgs.get(&target_id) else {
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
                "app_enabled": org.app_enabled
            }]
        }))
        .into_response();
    }

    let items: Vec<Value> = orgs
        .values()
        .filter_map(|org| {
            let member = org.members.iter().find(|m| m.sub == sub)?;
            Some(json!({
                "organisation_id": org.id,
                "name": org.name,
                "role": member.role.as_str(),
                "app_enabled": org.app_enabled
            }))
        })
        .collect();
    axum::Json(json!({
        "entitlement": { "plan": "bundle", "until": null, "grace": false, "max_age": 300, "stale_ok": 86400 },
        "organisations": items
    }))
    .into_response()
}

async fn fake_get_org_members(
    State(st): State<FakeSuiteState>,
    headers: HeaderMap,
    Path(org_id): Path<Uuid>,
    Query(q): Query<MembersQuery>,
) -> Response {
    if !check_basic_auth(&headers, &st.expected_auth) {
        return (StatusCode::UNAUTHORIZED, axum::Json(json!({ "error": "unauthorized" }))).into_response();
    }
    let orgs = st.orgs.lock().unwrap();
    let Some(org) = orgs.get(&org_id) else {
        // Return 503 for orgs not registered on this test's fake server so
        // parallel tests sharing the same database never mutate each other's
        // companies during a full `reconcile_organisations` sweep.
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(json!({ "error": "unavailable" })),
        )
            .into_response();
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

async fn fake_post_org_invitation(
    State(st): State<FakeSuiteState>,
    headers: HeaderMap,
    axum::Json(req): axum::Json<FakeInviteRequest>,
) -> Response {
    st.invite_calls.fetch_add(1, Ordering::SeqCst);
    if !check_basic_auth(&headers, &st.expected_auth) {
        return (StatusCode::UNAUTHORIZED, axum::Json(json!({ "error": "unauthorized" }))).into_response();
    }
    if req.role.as_deref().unwrap_or("member") != "member" {
        return (StatusCode::BAD_REQUEST, axum::Json(json!({ "error": "invalid_role" }))).into_response();
    }
    *st.last_invite_open_url.lock().unwrap() = req.open_url.clone();

    if let Some((status, err)) = st.invite_refusal.lock().unwrap().clone() {
        return (
            StatusCode::from_u16(status).unwrap(),
            axum::Json(json!({ "error": err })),
        )
            .into_response();
    }

    let mut orgs = st.orgs.lock().unwrap();
    let Some(org) = orgs.get_mut(&req.organisation_id) else {
        return (StatusCode::NOT_FOUND, axum::Json(json!({ "error": "not_found" }))).into_response();
    };
    let inviter = org.members.iter().find(|m| m.sub == req.inviter_sub);
    if !inviter.is_some_and(|m| m.role.can_manage_companies()) {
        return (
            StatusCode::FORBIDDEN,
            axum::Json(json!({ "error": "inviter_not_admin" })),
        )
            .into_response();
    }
    if !org.app_enabled {
        return (StatusCode::FORBIDDEN, axum::Json(json!({ "error": "app_not_enabled" }))).into_response();
    }

    let norm_email = normalize_email(&req.email);
    if let Some(member) = org.members.iter().find(|m| normalize_email(&m.email) == norm_email) {
        return axum::Json(json!({
            "status": "already_member",
            "sub": member.sub
        }))
        .into_response();
    }

    if let Some((inv_id, expires_at)) = org.pending_invitations.get(&norm_email).copied() {
        return axum::Json(json!({
            "status": "invited",
            "invitation_id": inv_id,
            "role": "member",
            "expires_at": expires_at,
            "email_sent": false
        }))
        .into_response();
    }

    let inv_id = Uuid::new_v4();
    let expires_at = Utc::now() + Duration::days(7);
    org.pending_invitations.insert(norm_email, (inv_id, expires_at));
    axum::Json(json!({
        "status": "invited",
        "invitation_id": inv_id,
        "role": "member",
        "expires_at": expires_at,
        "email_sent": true
    }))
    .into_response()
}

async fn fake_post_org_seats(
    State(st): State<FakeSuiteState>,
    headers: HeaderMap,
    axum::Json(req): axum::Json<FakeSeatRequest>,
) -> Response {
    st.seat_calls.fetch_add(1, Ordering::SeqCst);
    if !check_basic_auth(&headers, &st.expected_auth) {
        return (StatusCode::UNAUTHORIZED, axum::Json(json!({ "error": "unauthorized" }))).into_response();
    }
    let orgs = st.orgs.lock().unwrap();
    let Some(org) = orgs.get(&req.organisation_id) else {
        return (StatusCode::FORBIDDEN, axum::Json(json!({ "error": "not_a_member" }))).into_response();
    };
    if !org.members.iter().any(|m| m.sub == req.sub) {
        return (StatusCode::FORBIDDEN, axum::Json(json!({ "error": "not_a_member" }))).into_response();
    }
    match &org.seat_behavior {
        SeatBehavior::Covered {
            seat_count,
            seats_used,
            max_seats,
        } => axum::Json(json!({
            "added": false,
            "organisation_id": req.organisation_id,
            "sub": req.sub,
            "seat_count": seat_count,
            "seats_used": seats_used,
            "max_seats": max_seats
        }))
        .into_response(),
        SeatBehavior::Added {
            seat_count,
            seats_used,
            max_seats,
        } => axum::Json(json!({
            "added": true,
            "organisation_id": req.organisation_id,
            "sub": req.sub,
            "seat_count": seat_count,
            "seats_used": seats_used,
            "max_seats": max_seats
        }))
        .into_response(),
        SeatBehavior::Refused { status, error } => (
            StatusCode::from_u16(*status).unwrap(),
            axum::Json(json!({ "error": error })),
        )
            .into_response(),
    }
}

async fn start_fake_suite_server() -> (String, FakeSuiteState) {
    let st = FakeSuiteState::new();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    let issuer_for_oidc = base_url.clone();
    let router = Router::new()
        .route(
            "/.well-known/openid-configuration",
            get(move || {
                let iss = issuer_for_oidc.clone();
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
        )
        .route("/api/apps/organisations", get(fake_get_organisations))
        .route("/api/apps/organisations/{id}/members", get(fake_get_org_members))
        .route("/api/apps/organisation-invitations", post(fake_post_org_invitation))
        .route("/api/apps/organisation-seats", post(fake_post_org_seats))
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

async fn create_org_company(app: &TestApp, name: &str, org_id: Uuid) -> Uuid {
    let mut tx = app.store.begin_unscoped().await.unwrap();
    let c = access::create_company_in_organisation(&mut tx, name, "USD", 1, org_id, app.now())
        .await
        .unwrap();
    tx.commit().await.unwrap();
    c.id
}

async fn send(app: &TestApp, req: Request<Body>) -> (StatusCode, HeaderMap, Value) {
    let res = visibooks_server::router(app.state.clone()).oneshot(req).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, headers, body)
}

async fn post_signed_webhook(
    app: &TestApp,
    secret: &[u8],
    timestamp: i64,
    event_id_header: Option<&str>,
    body: &Value,
) -> (StatusCode, Value) {
    let raw = serde_json::to_vec(body).unwrap();
    let ts_str = timestamp.to_string();
    let sig = sign_webhook(secret, &ts_str, &raw);
    let mut builder = Request::post(MEMBERSHIP_WEBHOOK_PATH)
        .header("content-type", "application/json")
        .header("visi-webhook-timestamp", ts_str)
        .header("visi-webhook-signature", sig);
    if let Some(id) = event_id_header {
        builder = builder.header("visi-webhook-id", id);
    }
    let (status, _, val) = send(app, builder.body(Body::from(raw)).unwrap()).await;
    (status, val)
}

async fn rest_with_key(app: &TestApp, raw_key: &str, company_id: Uuid, cmd: &str) -> (StatusCode, Value) {
    let req = Request::post(format!("/api/companies/{company_id}/commands/{cmd}"))
        .header("authorization", format!("Bearer {raw_key}"))
        .header("content-type", "application/json")
        .body(Body::from(json!({ "input": {} }).to_string()))
        .unwrap();
    let (status, _, val) = send(app, req).await;
    (status, val)
}

#[tokio::test]
async fn self_hosted_does_not_mount_webhook_or_invitation_routes_and_refuses_invite() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let recorder = Arc::new(RecordingMailer::default());
    app.state.mailer = recorder.clone();
    // Even if a webhook config somehow existed, self-hosted (no issuer/organisations) does not mount it.
    app.state.membership_webhook = Some(Arc::new(WebhookConfig::new(TEST_WEBHOOK_SECRET).unwrap()));

    let owner = app.person("Self Owner").await;
    let c = app.company(&owner).await;

    let body = json!({
        "id": Uuid::new_v4(),
        "type": "app.enabled",
        "occurred_at": app.now(),
        "organisation_id": Uuid::new_v4(),
    });
    let (status, _) =
        post_signed_webhook(&app, TEST_WEBHOOK_SECRET.as_bytes(), app.now().timestamp(), None, &body).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _, _) = send(
        &app,
        Request::get(format!("/invitations/{}", Uuid::new_v4()))
            .header("x-dev-person", person_id(&owner).to_string())
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _, _) = send(
        &app,
        Request::post(format!("/api/invitations/{}/accept", Uuid::new_v4()))
            .header("x-dev-person", person_id(&owner).to_string())
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // grant.invite refuses on self-hosted and sends zero mail.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "grant.invite",
                json!({ "email": "new@example.test", "role": "accountant" }),
            )
            .await
        ),
        "invitations_unavailable"
    );
    assert!(recorder.sent().is_empty());
}

#[tokio::test]
async fn webhook_rejects_bad_signature_stale_timestamp_and_dedupes_replayed_id() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let (base_url, fake) = start_fake_suite_server().await;
    app.state.organisations = Some(Arc::new(
        OrganisationsClient::new(&base_url, TEST_CLIENT_ID, TEST_CLIENT_SECRET).unwrap(),
    ));
    app.state.membership_webhook = Some(Arc::new(
        WebhookConfig::new(TEST_WEBHOOK_SECRET)
            .unwrap()
            .with_previous(TEST_WEBHOOK_PREV_SECRET)
            .unwrap(),
    ));

    let org_id = Uuid::new_v4();
    fake.add_org(org_id, "Acme Org", true);
    let owner_sub = format!("sub-owner-{}", Uuid::new_v4());
    let leaver_sub = format!("sub-leaver-{}", Uuid::new_v4());
    fake.set_member(org_id, &owner_sub, "Owner", "owner@example.test", OrgRole::Owner);
    fake.set_member(org_id, &leaver_sub, "Leaver", "leaver@example.test", OrgRole::Member);

    let owner = suite_person(&app, &base_url, &owner_sub, "owner@example.test", "Owner").await;
    let leaver = suite_person(&app, &base_url, &leaver_sub, "leaver@example.test", "Leaver").await;
    let c = create_org_company(&app, "Acme Books", org_id).await;
    app.grant(c, &leaver, Role::Accountant).await;

    let event_id = Uuid::new_v4();
    let payload = json!({
        "id": event_id,
        "type": "member.left",
        "occurred_at": app.now(),
        "organisation_id": org_id,
        "sub": leaver_sub,
        "unknown_future_field": "ignored"
    });

    // 1. Bad signature -> 401 and leaver keeps grant.
    let (s, err) = post_signed_webhook(
        &app,
        b"wrong-secret",
        app.now().timestamp(),
        Some(&event_id.to_string()),
        &payload,
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert_eq!(err["error"]["code"], "invalid_webhook_signature");
    TestApp::ok(app.run(&leaver, c, "company.get", empty()).await);

    // 2. Stale timestamp (> 300s old and > 300s in future) -> 401.
    for skew in [-301, 301] {
        let (s, err) = post_signed_webhook(
            &app,
            TEST_WEBHOOK_SECRET.as_bytes(),
            app.now().timestamp() + skew,
            Some(&event_id.to_string()),
            &payload,
        )
        .await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
        assert_eq!(err["error"]["code"], "stale_webhook_timestamp");
    }

    // 3. Mismatched Visi-Webhook-Id header -> 400.
    let (s, err) = post_signed_webhook(
        &app,
        TEST_WEBHOOK_SECRET.as_bytes(),
        app.now().timestamp(),
        Some(&Uuid::new_v4().to_string()),
        &payload,
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(err["error"]["code"], "webhook_id_mismatch");

    // 4. Valid signed webhook using previous secret (rotation) succeeds and removes grant.
    let (s, ok) = post_signed_webhook(
        &app,
        TEST_WEBHOOK_PREV_SECRET.as_bytes(),
        app.now().timestamp(),
        Some(&event_id.to_string()),
        &payload,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(ok["duplicate"], false);

    let grants_after = TestApp::ok(app.run(&owner, c, "grant.list", empty()).await);
    assert_eq!(grants_after["grants"].as_array().unwrap().len(), 0);

    // Re-grant leaver, then replay the SAME event_id -> 200 duplicate=true, MUST NOT remove grant again!
    app.grant(c, &leaver, Role::Viewer).await;
    let (s, dup) = post_signed_webhook(
        &app,
        TEST_WEBHOOK_SECRET.as_bytes(),
        app.now().timestamp() + 10,
        Some(&event_id.to_string()),
        &payload,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(dup["duplicate"], true);

    let grants_after_replay = TestApp::ok(app.run(&owner, c, "grant.list", empty()).await);
    assert_eq!(grants_after_replay["grants"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn member_left_revokes_only_leavers_keys_flags_other_keys_and_app_disabled_suspends_all() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let (base_url, fake) = start_fake_suite_server().await;
    app.state.organisations = Some(Arc::new(
        OrganisationsClient::new(&base_url, TEST_CLIENT_ID, TEST_CLIENT_SECRET).unwrap(),
    ));
    app.state.membership_webhook = Some(Arc::new(WebhookConfig::new(TEST_WEBHOOK_SECRET).unwrap()));

    let org_a = Uuid::new_v4();
    let org_b = Uuid::new_v4();
    fake.add_org(org_a, "Org A", true);
    fake.add_org(org_b, "Org B", true);

    let owner_sub = format!("sub-owner-{}", Uuid::new_v4());
    let leaver_sub = format!("sub-leaver-{}", Uuid::new_v4());
    fake.set_member(org_a, &owner_sub, "Owner", "owner@example.test", OrgRole::Owner);
    fake.set_member(org_a, &leaver_sub, "Leaver", "leaver@example.test", OrgRole::Admin);
    fake.set_member(org_b, &owner_sub, "Owner", "owner@example.test", OrgRole::Owner);
    fake.set_member(org_b, &leaver_sub, "Leaver", "leaver@example.test", OrgRole::Admin);

    let owner = suite_person(&app, &base_url, &owner_sub, "owner@example.test", "Owner").await;
    let leaver = suite_person(&app, &base_url, &leaver_sub, "leaver@example.test", "Leaver").await;

    let c_a1 = create_org_company(&app, "Org A One", org_a).await;
    let c_a2 = create_org_company(&app, "Org A Two", org_a).await;
    let c_b1 = create_org_company(&app, "Org B One", org_b).await;

    // Explicit grants for leaver on c_a1, c_a2, and c_b1.
    app.grant(c_a1, &leaver, Role::Admin).await;
    app.grant(c_a2, &leaver, Role::Accountant).await;
    app.grant(c_b1, &leaver, Role::Admin).await;

    // Agent keys created by leaver vs owner across Org A and Org B.
    let leaver_k1 = TestApp::ok(
        app.run(
            &leaver,
            c_a1,
            "agent_key.create",
            json!({ "name": "Leaver Key A1", "scopes": ["read"] }),
        )
        .await,
    );
    let leaver_raw_k1 = leaver_k1["raw_key"].as_str().unwrap().to_owned();

    let leaver_k2 = TestApp::ok(
        app.run(
            &leaver,
            c_a2,
            "agent_key.create",
            json!({ "name": "Leaver Key A2", "scopes": ["read"] }),
        )
        .await,
    );
    let leaver_raw_k2 = leaver_k2["raw_key"].as_str().unwrap().to_owned();

    let owner_k1 = TestApp::ok(
        app.run(
            &owner,
            c_a1,
            "agent_key.create",
            json!({ "name": "Owner Key A1", "scopes": ["read"] }),
        )
        .await,
    );
    let owner_raw_k1 = owner_k1["raw_key"].as_str().unwrap().to_owned();
    let owner_k1_id: Uuid = owner_k1["agent_key"]["id"].as_str().unwrap().parse().unwrap();

    let leaver_kb = TestApp::ok(
        app.run(
            &leaver,
            c_b1,
            "agent_key.create",
            json!({ "name": "Leaver Key B1", "scopes": ["read"] }),
        )
        .await,
    );
    let leaver_raw_kb = leaver_kb["raw_key"].as_str().unwrap().to_owned();

    // Warm membership cache for leaver on Org A.
    TestApp::ok(app.run(&leaver, c_a1, "company.get", empty()).await);

    // Leaver leaves Org A in suite + webhook delivered.
    fake.remove_member(org_a, &leaver_sub);
    let ev_left = Uuid::new_v4();
    let (s, _) = post_signed_webhook(
        &app,
        TEST_WEBHOOK_SECRET.as_bytes(),
        app.now().timestamp(),
        Some(&ev_left.to_string()),
        &json!({
            "id": ev_left,
            "type": "member.left",
            "occurred_at": app.now(),
            "organisation_id": org_a,
            "sub": leaver_sub,
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    // 1. Leaver immediately loses access to Org A companies (cache dropped; grants removed).
    assert_eq!(code(app.run(&leaver, c_a1, "company.get", empty()).await), "not_found");
    assert_eq!(code(app.run(&leaver, c_a2, "company.get", empty()).await), "not_found");
    let grants_a1 = TestApp::ok(app.run(&owner, c_a1, "grant.list", empty()).await);
    assert!(grants_a1["grants"].as_array().unwrap().is_empty());

    // 2. ONLY leaver's keys in Org A are revoked.
    let (s, body) = rest_with_key(&app, &leaver_raw_k1, c_a1, "company.get").await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "agent_key_revoked");
    let (s, body) = rest_with_key(&app, &leaver_raw_k2, c_a2, "company.get").await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "agent_key_revoked");

    // 3. Owner's key in Org A still works AND is flagged for owner review!
    let (s, _) = rest_with_key(&app, &owner_raw_k1, c_a1, "company.get").await;
    assert_eq!(s, StatusCode::OK);
    let keys_a1 = TestApp::ok(app.run(&owner, c_a1, "agent_key.list", empty()).await);
    assert_eq!(keys_a1["agent_keys"].as_array().unwrap().len(), 1);
    assert_eq!(keys_a1["agent_keys"][0]["id"], owner_k1_id.to_string());
    assert!(keys_a1["agent_keys"][0]["review_flagged_at"].is_string());
    assert_eq!(keys_a1["agent_keys"][0]["review_reason"], "member_left");

    // Owner can clear the review flag via agent_key.update.
    let cleared = TestApp::ok(
        app.run(
            &owner,
            c_a1,
            "agent_key.update",
            json!({ "key_id": owner_k1_id, "clear_review": true }),
        )
        .await,
    );
    assert!(cleared["agent_key"]["review_flagged_at"].is_null());
    assert!(cleared["agent_key"]["review_reason"].is_null());

    // 4. Org B is completely untouched (leaver's grant and key in Org B still work).
    TestApp::ok(app.run(&leaver, c_b1, "company.get", empty()).await);
    let (s, _) = rest_with_key(&app, &leaver_raw_kb, c_b1, "company.get").await;
    assert_eq!(s, StatusCode::OK);

    // 5. `member.role_changed` drops cached membership immediately.
    let admin_sub = format!("sub-admin-{}", Uuid::new_v4());
    fake.set_member(org_a, &admin_sub, "Ada", "ada@example.test", OrgRole::Admin);
    let ada = suite_person(&app, &base_url, &admin_sub, "ada@example.test", "Ada").await;
    // Warm cache as org admin.
    let info = TestApp::ok(app.run(&ada, c_a1, "company.get", empty()).await);
    assert_eq!(info["access"]["role"], "admin");
    // Demote in suite; still cached before webhook.
    fake.set_member(org_a, &admin_sub, "Ada", "ada@example.test", OrgRole::Member);
    TestApp::ok(app.run(&ada, c_a1, "company.get", empty()).await);
    // Deliver member.role_changed -> cache dropped -> immediate refusal (no explicit grant).
    let ev_role = Uuid::new_v4();
    let (s, _) = post_signed_webhook(
        &app,
        TEST_WEBHOOK_SECRET.as_bytes(),
        app.now().timestamp(),
        Some(&ev_role.to_string()),
        &json!({
            "id": ev_role,
            "type": "member.role_changed",
            "occurred_at": app.now(),
            "organisation_id": org_a,
            "sub": admin_sub,
            "role": "member",
            "old_role": "admin",
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(code(app.run(&ada, c_a1, "company.get", empty()).await), "not_found");

    // 6. `app.disabled` suspends every agent key in Org A and drops Org A cache,
    //    while leaving Org B untouched.
    TestApp::ok(app.run(&owner, c_a1, "company.get", empty()).await); // warm owner cache
    fake.set_app_enabled(org_a, false);
    let ev_disabled = Uuid::new_v4();
    let (s, _) = post_signed_webhook(
        &app,
        TEST_WEBHOOK_SECRET.as_bytes(),
        app.now().timestamp(),
        Some(&ev_disabled.to_string()),
        &json!({
            "id": ev_disabled,
            "type": "app.disabled",
            "occurred_at": app.now(),
            "organisation_id": org_a,
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    // Owner's key in Org A is now suspended (`agent_key_paused`), NOT revoked.
    let (s, body) = rest_with_key(&app, &owner_raw_k1, c_a1, "company.get").await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "agent_key_paused");
    // Owner loses access immediately (cache dropped).
    assert_eq!(code(app.run(&owner, c_a1, "company.get", empty()).await), "not_found");
    // Org B's key still works.
    let (s, _) = rest_with_key(&app, &leaver_raw_kb, c_b1, "company.get").await;
    assert_eq!(s, StatusCode::OK);

    // 7. `app.enabled` and `member.joined` do nothing beyond cache.
    let seats_before = fake.seat_calls.load(Ordering::SeqCst);
    fake.set_app_enabled(org_a, true);
    for (ty, extra) in [
        ("app.enabled", json!({})),
        ("member.joined", json!({ "sub": owner_sub, "role": "owner" })),
    ] {
        let ev_id = Uuid::new_v4();
        let mut body = json!({
            "id": ev_id,
            "type": ty,
            "occurred_at": app.now(),
            "organisation_id": org_a,
        });
        if let Some(map) = extra.as_object() {
            for (k, v) in map {
                body[k] = v.clone();
            }
        }
        let (s, _) = post_signed_webhook(
            &app,
            TEST_WEBHOOK_SECRET.as_bytes(),
            app.now().timestamp(),
            Some(&ev_id.to_string()),
            &body,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
    }
    assert_eq!(fake.seat_calls.load(Ordering::SeqCst), seats_before);
    // Owner's access works again, while suspended key stays paused until resumed by owner.
    TestApp::ok(app.run(&owner, c_a1, "company.get", empty()).await);
    let (s, body) = rest_with_key(&app, &owner_raw_k1, c_a1, "company.get").await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "agent_key_paused");
}

#[tokio::test]
async fn hourly_reconciler_catches_missed_leaves_and_disabled_orgs_across_pages() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let (base_url, fake) = start_fake_suite_server().await;
    *fake.members_page_size.lock().unwrap() = 1; // Force multi-page pagination!
    app.state.organisations = Some(Arc::new(
        OrganisationsClient::new(&base_url, TEST_CLIENT_ID, TEST_CLIENT_SECRET).unwrap(),
    ));

    let org_live = Uuid::new_v4();
    let org_disabled = Uuid::new_v4();
    fake.add_org(org_live, "Live Org", true);
    fake.add_org(org_disabled, "Disabled Org", true);

    let owner_sub = format!("sub-owner-{}", Uuid::new_v4());
    let stayer_sub = format!("sub-stayer-{}", Uuid::new_v4());
    let missed_leaver_sub = format!("sub-missed-{}", Uuid::new_v4());

    fake.set_member(org_live, &owner_sub, "Owner", "owner@example.test", OrgRole::Owner);
    fake.set_member(org_live, &stayer_sub, "Stayer", "stayer@example.test", OrgRole::Member);
    fake.set_member(
        org_live,
        &missed_leaver_sub,
        "Missed",
        "missed@example.test",
        OrgRole::Admin,
    );
    fake.set_member(org_disabled, &owner_sub, "Owner", "owner@example.test", OrgRole::Owner);

    let owner = suite_person(&app, &base_url, &owner_sub, "owner@example.test", "Owner").await;
    let stayer = suite_person(&app, &base_url, &stayer_sub, "stayer@example.test", "Stayer").await;
    let missed = suite_person(&app, &base_url, &missed_leaver_sub, "missed@example.test", "Missed").await;

    let c_live = create_org_company(&app, "Live Books", org_live).await;
    let c_dis = create_org_company(&app, "Disabled Books", org_disabled).await;
    app.grant(c_live, &stayer, Role::Accountant).await;
    app.grant(c_live, &missed, Role::Admin).await;

    let missed_key = TestApp::ok(
        app.run(
            &missed,
            c_live,
            "agent_key.create",
            json!({ "name": "Missed Key", "scopes": ["read"] }),
        )
        .await,
    )["raw_key"]
        .as_str()
        .unwrap()
        .to_owned();
    let owner_key = TestApp::ok(
        app.run(
            &owner,
            c_live,
            "agent_key.create",
            json!({ "name": "Owner Key", "scopes": ["read"] }),
        )
        .await,
    )["raw_key"]
        .as_str()
        .unwrap()
        .to_owned();
    let dis_key = TestApp::ok(
        app.run(
            &owner,
            c_dis,
            "agent_key.create",
            json!({ "name": "Dis Key", "scopes": ["read"] }),
        )
        .await,
    )["raw_key"]
        .as_str()
        .unwrap()
        .to_owned();

    // Remove `missed` from `org_live` and switch off `org_disabled` WITHOUT webhooks.
    fake.remove_member(org_live, &missed_leaver_sub);
    fake.set_app_enabled(org_disabled, false);

    let report = reconcile_organisations(&app.state).await.unwrap();
    assert!(report.organisations_checked >= 2);
    assert_eq!(report.members_removed, 1);
    assert_eq!(report.grants_removed, 1);
    assert_eq!(report.keys_revoked, 1);
    assert_eq!(report.keys_flagged, 1);
    assert_eq!(report.organisations_disabled, 1);
    assert_eq!(report.keys_suspended, 1);

    // Missed leaver's key is revoked; owner's key in Live Org works and is flagged;
    // stayer kept their grant; Disabled Org's key is suspended.
    let (s, body) = rest_with_key(&app, &missed_key, c_live, "company.get").await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "agent_key_revoked");

    let (s, _) = rest_with_key(&app, &owner_key, c_live, "company.get").await;
    assert_eq!(s, StatusCode::OK);
    let keys_live = TestApp::ok(app.run(&owner, c_live, "agent_key.list", empty()).await);
    assert_eq!(keys_live["agent_keys"][0]["review_reason"], "member_left");

    TestApp::ok(app.run(&stayer, c_live, "company.get", empty()).await);

    let (s, body) = rest_with_key(&app, &dis_key, c_dis, "company.get").await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "agent_key_paused");

    // Background reconciler starts and shuts down cleanly.
    let reconciler = MembershipReconciler::start_with_interval(app.state.clone(), std::time::Duration::from_millis(20));
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    reconciler.close().await;
}

#[tokio::test]
async fn invitations_grant_current_members_store_pending_grants_and_refuse_every_mismatch() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let (base_url, fake) = start_fake_suite_server().await;
    let recorder = Arc::new(RecordingMailer::default());
    app.state.mailer = recorder.clone();
    app.state.organisations = Some(Arc::new(
        OrganisationsClient::new(&base_url, TEST_CLIENT_ID, TEST_CLIENT_SECRET).unwrap(),
    ));
    app.state.public_origin = Some("https://books.example.test".into());

    let org_a = Uuid::new_v4();
    let org_b = Uuid::new_v4();
    fake.add_org(org_a, "Org A", true);
    fake.add_org(org_b, "Org B", true);

    let owner_sub = format!("sub-owner-{}", Uuid::new_v4());
    let admin_sub = format!("sub-admin-{}", Uuid::new_v4());
    let existing_sub = format!("sub-existing-{}", Uuid::new_v4());
    let other_org_a_sub = format!("sub-other-a-{}", Uuid::new_v4());
    let worker_sub = format!("sub-worker-{}", Uuid::new_v4());

    fake.set_member(org_a, &owner_sub, "Owner", "owner@example.test", OrgRole::Owner);
    fake.set_member(org_a, &admin_sub, "Admin", "admin@example.test", OrgRole::Admin);
    fake.set_member(
        org_a,
        &existing_sub,
        "Existing Member",
        "existing@example.test",
        OrgRole::Member,
    );
    fake.set_member(
        org_a,
        &other_org_a_sub,
        "Other Member",
        "wrong-email@example.test",
        OrgRole::Member,
    );
    // Worker initially belongs ONLY to Org B (not Org A!).
    fake.set_member(org_b, &worker_sub, "Worker", "worker@example.test", OrgRole::Member);

    let owner = suite_person(&app, &base_url, &owner_sub, "owner@example.test", "Owner").await;
    let admin = suite_person(&app, &base_url, &admin_sub, "admin@example.test", "Admin").await;
    let other_org_a = suite_person(
        &app,
        &base_url,
        &other_org_a_sub,
        "wrong-email@example.test",
        "Other Member",
    )
    .await;
    let worker = suite_person(&app, &base_url, &worker_sub, "worker@example.test", "Worker").await;

    let c_a = create_org_company(&app, "Org A Books", org_a).await;
    let _c_b = create_org_company(&app, "Org B Books", org_b).await;

    // Preview does NOT call the suite's invitation or seat endpoints.
    let invites_before = fake.invite_calls.load(Ordering::SeqCst);
    let preview = TestApp::ok(
        app.preview(
            &owner,
            c_a,
            "grant.invite",
            json!({ "company_id": c_a, "email": "worker@example.test", "role": "accountant" }),
        )
        .await,
    );
    assert_eq!(preview["preview"], true);
    assert_eq!(fake.invite_calls.load(Ordering::SeqCst), invites_before);

    // Admin cannot invite someone as owner.
    assert_eq!(
        code(
            app.run(
                &admin,
                c_a,
                "grant.invite",
                json!({ "email": "worker@example.test", "role": "owner" }),
            )
            .await
        ),
        "owner_required"
    );

    // 1. Current member gets the grant AT ONCE (and open_url uses HTTPS public_origin).
    fake.set_seat_behavior(
        org_a,
        SeatBehavior::Added {
            seat_count: 5,
            seats_used: 5,
            max_seats: 10,
        },
    );
    let granted_now = TestApp::ok(
        app.run(
            &admin,
            c_a,
            "grant.invite",
            json!({ "company_id": c_a, "email": "Existing@Example.Test", "role": "accountant" }),
        )
        .await,
    );
    assert_eq!(granted_now["status"], "granted");
    assert_eq!(granted_now["grant"]["role"], "accountant");
    assert_eq!(granted_now["seat"]["status"], "added");
    assert_eq!(granted_now["seat"]["added"], true);
    assert_eq!(
        fake.last_invite_open_url.lock().unwrap().as_deref(),
        Some(format!("https://books.example.test/invitations/accept?company_id={c_a}").as_str())
    );

    // 2. Non-member is invited through the suite and stored as a pending grant keyed by invitation_id.
    let invited = TestApp::ok(
        app.run(
            &owner,
            c_a,
            "grant.invite",
            json!({ "company_id": c_a, "email": "worker@example.test", "role": "accountant" }),
        )
        .await,
    );
    assert_eq!(invited["status"], "invited");
    assert_eq!(invited["email_sent"], true);
    let invitation_id: Uuid = invited["pending_grant"]["invitation_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(invited["pending_grant"]["email"], "worker@example.test");
    assert_eq!(invited["pending_grant"]["organisation_id"], org_a.to_string());
    assert_eq!(invited["pending_grant"]["role"], "accountant");

    // VisiBooks NEVER sends invitation mail itself.
    assert!(recorder.sent().is_empty());

    // Pending grant is visible in grant.list.
    let listed = TestApp::ok(app.run(&owner, c_a, "grant.list", empty()).await);
    assert_eq!(listed["pending_grants"].as_array().unwrap().len(), 1);
    assert_eq!(listed["pending_grants"][0]["invitation_id"], invitation_id.to_string());

    // 3. Mismatch 1: WRONG ORGANISATION (matching invitation_id and verified email,
    //    but worker is only in Org B, NOT Org A!) -> refused!
    let (s, err) = send_accept(&app, &worker, invitation_id, Some(c_a), None).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(err["error"]["code"], "not_organisation_member");
    assert_eq!(code(app.run(&worker, c_a, "company.get", empty()).await), "not_found");

    // Also without company_id: worker is only in Org B, so Org A's pending grant is never claimed!
    let (s, err) = send_accept(&app, &worker, invitation_id, None, None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(err["error"]["code"], "invitation_not_found");

    // 4. Mismatch 2: WRONG EMAIL (matching invitation_id and member of Org A,
    //    but verified email is wrong-email@example.test!) -> refused!
    let (s, err) = send_accept(&app, &other_org_a, invitation_id, Some(c_a), None).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(err["error"]["code"], "invitation_email_mismatch");
    assert_eq!(
        code(app.run(&other_org_a, c_a, "company.get", empty()).await),
        "not_found"
    );

    // Now worker accepts the suite org invitation and becomes a member of Org A!
    fake.set_member(org_a, &worker_sub, "Worker", "worker@example.test", OrgRole::Member);

    // 5. Mismatch 3: WRONG INVITATION ID (matching email and member of Org A,
    //    but wrong invitation UUID!) -> refused!
    let (s, err) = send_accept(&app, &worker, Uuid::new_v4(), Some(c_a), None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(err["error"]["code"], "invitation_not_found");
    assert_eq!(code(app.run(&worker, c_a, "company.get", empty()).await), "not_found");

    // 6. Mismatch 4: Wrong explicit organisation_id -> refused!
    let (s, err) = send_accept(&app, &worker, invitation_id, Some(c_a), Some(org_b)).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(err["error"]["code"], "invitation_organisation_mismatch");
    assert_eq!(code(app.run(&worker, c_a, "company.get", empty()).await), "not_found");

    // 7. MATCHING invitation_id + verified email + confirmed Org A membership ->
    //    turns pending grant into a real grant!
    fake.set_seat_behavior(
        org_a,
        SeatBehavior::Covered {
            seat_count: 6,
            seats_used: 5,
            max_seats: 10,
        },
    );
    let (s, accepted) = send_accept(&app, &worker, invitation_id, Some(c_a), None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(accepted["grant"]["role"], "accountant");
    assert_eq!(accepted["seat"]["status"], "covered");
    assert_eq!(accepted["seat"]["added"], false);

    // Worker can now access c_a as accountant, and pending grant is gone from open list.
    let info = TestApp::ok(app.run(&worker, c_a, "company.get", empty()).await);
    assert_eq!(info["access"]["role"], "accountant");
    let listed = TestApp::ok(app.run(&owner, c_a, "grant.list", empty()).await);
    assert!(listed["pending_grants"].as_array().unwrap().is_empty());

    // Re-accepting the same invitation id is refused with 409 invitation_already_accepted.
    let (s, err) = send_accept(&app, &worker, invitation_id, Some(c_a), None).await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert_eq!(err["error"]["code"], "invitation_already_accepted");

    // Authenticated GET /invitations/accept?invitation_id=...&company_id=... works and sets no-store/no-referrer,
    // and an expired invitation is refused with 422 invitation_expired.
    let exp_inv = TestApp::ok(
        app.run(
            &owner,
            c_a,
            "grant.invite",
            json!({ "email": "late@example.test", "role": "viewer" }),
        )
        .await,
    );
    let exp_inv_id: Uuid = exp_inv["pending_grant"]["invitation_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let late_sub = format!("sub-late-{}", Uuid::new_v4());
    fake.set_member(org_a, &late_sub, "Late", "late@example.test", OrgRole::Member);
    let late = suite_person(&app, &base_url, &late_sub, "late@example.test", "Late").await;
    let saved_now = app.now();
    app.set_now(Utc::now() + Duration::days(30));
    let (s, headers, err) = send(
        &app,
        Request::get(format!(
            "/invitations/accept?invitation_id={exp_inv_id}&company_id={c_a}"
        ))
        .header("x-dev-person", person_id(&late).to_string())
        .body(Body::empty())
        .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(err["error"]["code"], "invitation_expired");
    assert_eq!(headers.get("cache-control").unwrap(), "no-store");
    assert_eq!(headers.get("referrer-policy").unwrap(), "no-referrer");
    app.set_now(saved_now);

    // Once within expiry window, GET /invitations/{id} claims the pending grant.
    let (s, _, ok_get) = send(
        &app,
        Request::get(format!("/invitations/{exp_inv_id}?company_id={c_a}"))
            .header("x-dev-person", person_id(&late).to_string())
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(ok_get["grant"]["role"], "viewer");

    // Agent key cannot call grant.invite (person_only).
    let (agent, _) = app
        .agent(
            c_a,
            &owner,
            &[
                visibooks_domain::permissions::Permission::Read,
                visibooks_domain::permissions::Permission::Prepare,
                visibooks_domain::permissions::Permission::Post,
            ],
        )
        .await;
    assert_eq!(
        code(
            app.run(
                &agent,
                c_a,
                "grant.invite",
                json!({ "email": "bot-attempt@example.test", "role": "viewer" }),
            )
            .await
        ),
        "person_only"
    );

    // Suite invitation refusals are returned as plain sentences.
    for (status, suite_code) in [
        (403, "inviter_not_admin"),
        (403, "signin_required"),
        (403, "app_not_enabled"),
        (429, "too_many_invitations"),
        (503, "mail_unavailable"),
    ] {
        fake.set_invite_refusal(Some((status, suite_code)));
        let err = app
            .run(
                &owner,
                c_a,
                "grant.invite",
                json!({ "email": "another@example.test", "role": "viewer" }),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), suite_code);
        assert!(err.to_string().ends_with('.'), "expected plain sentence: {err}");
    }
    fake.set_invite_refusal(None);

    // Unauthenticated browser GET /invitations/{id} with webauth redirects to OIDC sign-in.
    let auth = auth::init_suite_auth(
        SuiteAuthConfig {
            issuer: base_url.clone(),
            client_id: TEST_CLIENT_ID.into(),
            client_secret: TEST_CLIENT_SECRET.into(),
            public_origin: "http://127.0.0.1:8090".into(),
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
    .unwrap();
    app.state.webauth = Some(auth.clone());

    let (s, headers, _) = send(
        &app,
        Request::get(format!("/invitations/{invitation_id}?company_id={c_a}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::SEE_OTHER);
    let loc = headers.get(LOCATION).unwrap().to_str().unwrap();
    assert!(loc.starts_with(&format!("{base_url}/oidc/authorize?")), "got {loc}");
    auth.close().await;
}

#[tokio::test]
async fn seat_refusals_return_plain_sentences_and_preserve_membership() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let (base_url, fake) = start_fake_suite_server().await;
    app.state.organisations = Some(Arc::new(
        OrganisationsClient::new(&base_url, TEST_CLIENT_ID, TEST_CLIENT_SECRET).unwrap(),
    ));

    let org_id = Uuid::new_v4();
    fake.add_org(org_id, "Billing Org", true);
    let owner_sub = format!("sub-owner-{}", Uuid::new_v4());
    fake.set_member(org_id, &owner_sub, "Owner", "owner@example.test", OrgRole::Owner);
    let owner = suite_person(&app, &base_url, &owner_sub, "owner@example.test", "Owner").await;
    let c = create_org_company(&app, "Billing Books", org_id).await;

    // Test every required seat refusal on both already-member grant.invite and pending-grant acceptance.
    let cases = [
        (403, "seats_not_allowed", "Apps can add seats"),
        (409, "seat_limit_reached", "maximum seat cap"),
        (409, "no_payment_method", "payment method on file"),
    ];

    for (idx, (status, err_code, expected_phrase)) in cases.iter().enumerate() {
        fake.set_seat_behavior(
            org_id,
            SeatBehavior::Refused {
                status: *status,
                error: (*err_code).to_owned(),
            },
        );

        // 1. Existing member via grant.invite: grant succeeds, plain-sentence seat refusal returned & logged.
        let existing_sub = format!("sub-seat-existing-{idx}-{}", Uuid::new_v4());
        let existing_email = format!("existing-{idx}@example.test");
        fake.set_member(org_id, &existing_sub, "Existing", &existing_email, OrgRole::Member);
        let res = TestApp::ok(
            app.run(
                &owner,
                c,
                "grant.invite",
                json!({ "email": existing_email, "role": "viewer" }),
            )
            .await,
        );
        assert_eq!(res["status"], "granted");
        assert_eq!(res["seat"]["status"], "refused");
        assert_eq!(res["seat"]["added"], false);
        assert_eq!(res["seat"]["code"], *err_code);
        let msg = res["seat"]["message"].as_str().unwrap();
        assert!(
            msg.contains(expected_phrase),
            "unexpected message for {err_code}: {msg}"
        );
        assert!(msg.ends_with('.'));

        // 2. Invited non-member accepting pending grant: grant succeeds, plain-sentence seat refusal returned.
        let invited_email = format!("invited-{idx}@example.test");
        let inv = TestApp::ok(
            app.run(
                &owner,
                c,
                "grant.invite",
                json!({ "email": invited_email, "role": "accountant" }),
            )
            .await,
        );
        let inv_id: Uuid = inv["pending_grant"]["invitation_id"].as_str().unwrap().parse().unwrap();

        let invited_sub = format!("sub-seat-invited-{idx}-{}", Uuid::new_v4());
        fake.set_member(org_id, &invited_sub, "Invited", &invited_email, OrgRole::Member);
        let invited_person = suite_person(&app, &base_url, &invited_sub, &invited_email, "Invited").await;

        let (s, accepted) = send_accept(&app, &invited_person, inv_id, Some(c), None).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(accepted["grant"]["role"], "accountant");
        assert_eq!(accepted["seat"]["status"], "refused");
        assert_eq!(accepted["seat"]["code"], *err_code);
        let accept_msg = accepted["seat"]["message"].as_str().unwrap();
        assert!(
            accept_msg.contains(expected_phrase),
            "unexpected accept message for {err_code}: {accept_msg}"
        );
        // Person keeps access to the company even when automatic seat add was refused.
        TestApp::ok(app.run(&invited_person, c, "company.get", empty()).await);
    }

    // Verify seat_refused audit events were recorded for the owner.
    let events = TestApp::ok(app.run(&owner, c, "event.list", empty()).await);
    let refused_codes: Vec<&str> = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "grant.seat_refused")
        .filter_map(|e| e["payload"]["code"].as_str())
        .collect();
    for (_, err_code, _) in cases {
        assert!(
            refused_codes.contains(&err_code),
            "expected grant.seat_refused event for {err_code}, got {refused_codes:?}"
        );
    }
}

async fn send_accept(
    app: &TestApp,
    actor: &Actor,
    invitation_id: Uuid,
    company_id: Option<Uuid>,
    organisation_id: Option<Uuid>,
) -> (StatusCode, Value) {
    let mut body = serde_json::Map::new();
    if let Some(cid) = company_id {
        body.insert("company_id".into(), json!(cid));
    }
    if let Some(oid) = organisation_id {
        body.insert("organisation_id".into(), json!(oid));
    }
    let req = Request::post(format!("/api/invitations/{invitation_id}/accept"))
        .header("x-dev-person", person_id(actor).to_string())
        .header("content-type", "application/json")
        .body(Body::from(Value::Object(body).to_string()))
        .unwrap();
    let (status, _, val) = send(app, req).await;
    (status, val)
}

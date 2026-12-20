#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::header::{AUTHORIZATION, COOKIE, LOCATION, ORIGIN, SET_COOKIE};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD as BASE64_STD, URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use reqwest::cookie::{CookieStore, Jar};
use rsa::RsaPrivateKey;
use rsa::pkcs1::EncodeRsaPrivateKey;
use rsa::traits::PublicKeyParts;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;
use url::Url;
use webauth::{Auth, CALLBACK_PATH, Config, Hooks, SESSION_PATH, write_json};

pub const TEST_CLIENT_ID: &str = "vgc_fixturewebauthtest00000";
pub const TEST_SECRET: &str = "fixture-client-secret-for-tests";
pub const SUITE_COOKIE: &str = "fixture_suite";

#[derive(Debug, Clone)]
pub struct TestUser {
    pub subject: String,
    pub email: String,
    pub name: String,
    pub email_verified: bool,
}

pub fn test_users() -> HashMap<String, TestUser> {
    HashMap::from([
        (
            "alice".into(),
            TestUser {
                subject: "sub-alice-7f3a".into(),
                email: "alice@example.test".into(),
                name: "Alice Example".into(),
                email_verified: true,
            },
        ),
        (
            "bob".into(),
            TestUser {
                subject: "sub-bob-2c91".into(),
                email: "bob@example.test".into(),
                name: "Bob Example".into(),
                email_verified: true,
            },
        ),
        (
            "carol".into(),
            TestUser {
                subject: "sub-carol-5d04".into(),
                email: "carol@example.test".into(),
                name: "Carol Unverified".into(),
                email_verified: false,
            },
        ),
        (
            "mallory".into(),
            TestUser {
                subject: "sub-mallory-e8b6".into(),
                email: "alice@example.test".into(),
                name: "Mallory Same Email".into(),
                email_verified: true,
            },
        ),
    ])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    None,
    WrongCallbackIss,
    NoCallbackIss,
    ErrorCallback,
    WrongNonce,
    WrongAudience,
    WrongTokenIss,
    Expired,
    FutureIat,
    NoIat,
    Unverified,
    VerifiedAsString,
    NoEmail,
    NoSubject,
    NoSid,
    BadSignature,
    UnknownKid,
    NoIdToken,
}

impl Fault {
    pub fn as_str(self) -> &'static str {
        match self {
            Fault::None => "none",
            Fault::WrongCallbackIss => "wrong-callback-iss",
            Fault::NoCallbackIss => "no-callback-iss",
            Fault::ErrorCallback => "error-callback",
            Fault::WrongNonce => "wrong-nonce",
            Fault::WrongAudience => "wrong-audience",
            Fault::WrongTokenIss => "wrong-token-iss",
            Fault::Expired => "expired",
            Fault::FutureIat => "future-iat",
            Fault::NoIat => "no-iat",
            Fault::Unverified => "unverified-email",
            Fault::VerifiedAsString => "verified-as-string",
            Fault::NoEmail => "no-email",
            Fault::NoSubject => "no-subject",
            Fault::NoSid => "no-sid",
            Fault::BadSignature => "bad-signature",
            Fault::UnknownKid => "unknown-kid",
            Fault::NoIdToken => "no-id-token",
        }
    }
}

#[derive(Clone)]
pub struct TestClock {
    offset: Arc<Mutex<chrono::Duration>>,
}

impl TestClock {
    pub fn new() -> Self {
        Self {
            offset: Arc::new(Mutex::new(chrono::Duration::zero())),
        }
    }

    pub fn now(&self) -> DateTime<Utc> {
        Utc::now() + *self.offset.lock().unwrap()
    }

    pub fn advance(&self, d: chrono::Duration) {
        *self.offset.lock().unwrap() += d;
    }

    pub fn as_webauth_clock(&self) -> webauth::Clock {
        let c = self.clone();
        Arc::new(move || c.now())
    }
}

struct RsaMaterial {
    primary_der: Vec<u8>,
    primary_n: String,
    primary_e: String,
    other_der: Vec<u8>,
}

fn rsa_material() -> &'static RsaMaterial {
    static KEYS: OnceLock<RsaMaterial> = OnceLock::new();
    KEYS.get_or_init(|| {
        let mut rng = rand::thread_rng();
        let primary = RsaPrivateKey::new(&mut rng, 2048).expect("generate primary RSA key");
        let other = RsaPrivateKey::new(&mut rng, 2048).expect("generate other RSA key");
        let primary_der = primary.to_pkcs1_der().unwrap().as_bytes().to_vec();
        let other_der = other.to_pkcs1_der().unwrap().as_bytes().to_vec();
        let primary_n = URL_SAFE_NO_PAD.encode(primary.n().to_bytes_be());
        let primary_e = URL_SAFE_NO_PAD.encode(primary.e().to_bytes_be());
        RsaMaterial {
            primary_der,
            primary_n,
            primary_e,
            other_der,
        }
    })
}

fn rand_token() -> String {
    let mut buf = [0u8; 24];
    getrandom::fill(&mut buf).unwrap();
    URL_SAFE_NO_PAD.encode(buf)
}

#[derive(Clone)]
struct AuthRequest {
    redirect: String,
    state: String,
    nonce: String,
    challenge: String,
    user: String,
}

#[derive(Clone)]
struct IssuedCode {
    req: AuthRequest,
    sid: String,
    expires: DateTime<Utc>,
}

struct AccessTokenInfo {
    subject: String,
    email: String,
    name: String,
    user_key: String,
}

#[derive(Debug, Clone)]
pub enum ClaimPlacement {
    /// Emit `claim_name: value` in the ID token (and optionally userinfo).
    IdToken(String, Value),
    /// Omit from ID token; emit `claim_name: value` in `/oidc/userinfo`.
    UserinfoOnly(String, Value),
    /// Omit from both ID token and `/oidc/userinfo`.
    Absent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserinfoFault {
    None,
    ServerError,
    WrongSubject,
    InvalidJson,
}

struct IssuerState {
    client_id: String,
    client_secret: String,
    redirect_uri: String,
    users: HashMap<String, TestUser>,
    fault: Fault,
    codes: HashMap<String, IssuedCode>,
    access_tokens: HashMap<String, AccessTokenInfo>,
    exchanges: usize,
    userinfo_calls: usize,
    claim_placement: ClaimPlacement,
    userinfo_fault: UserinfoFault,
    suite: HashMap<String, String>,
    sids: HashMap<String, String>,
    last_sid: String,
    backchannel_uri: String,
}

pub struct LogoutTokenParts {
    pub claims: Map<String, Value>,
    pub typ: Option<String>,
    pub use_other_key: bool,
}

pub type LogoutTokenEdit = Box<dyn FnOnce(&mut LogoutTokenParts)>;

#[derive(Clone)]
pub struct FixtureIssuer {
    pub url: String,
    kid: String,
    clock: TestClock,
    state: Arc<Mutex<IssuerState>>,
}

impl FixtureIssuer {
    pub async fn start(clock: TestClock) -> Self {
        Self::start_with_client(TEST_CLIENT_ID, TEST_SECRET, test_users(), clock).await
    }

    pub async fn start_with_client(
        client_id: &str,
        client_secret: &str,
        users: HashMap<String, TestUser>,
        clock: TestClock,
    ) -> Self {
        tokio::task::spawn_blocking(rsa_material).await.unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{addr}");
        let issuer = Self {
            url,
            kid: "fixture-1".into(),
            clock,
            state: Arc::new(Mutex::new(IssuerState {
                client_id: client_id.into(),
                client_secret: client_secret.into(),
                redirect_uri: String::new(),
                users,
                fault: Fault::None,
                codes: HashMap::new(),
                access_tokens: HashMap::new(),
                exchanges: 0,
                userinfo_calls: 0,
                claim_placement: ClaimPlacement::Absent,
                userinfo_fault: UserinfoFault::None,
                suite: HashMap::new(),
                sids: HashMap::new(),
                last_sid: String::new(),
                backchannel_uri: String::new(),
            })),
        };
        let router = Router::new()
            .route("/.well-known/openid-configuration", get(issuer_discovery))
            .route("/oidc/jwks", get(issuer_jwks))
            .route("/oidc/authorize", get(issuer_authorize))
            .route("/oidc/token", post(issuer_token))
            .route("/oidc/userinfo", get(issuer_userinfo))
            .route("/oidc/signout", get(issuer_signout))
            .with_state(issuer.clone());
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        issuer
    }

    pub fn set_fault(&self, f: Fault) {
        self.state.lock().unwrap().fault = f;
    }

    pub fn set_redirect_uri(&self, uri: String) {
        self.state.lock().unwrap().redirect_uri = uri;
    }

    pub fn set_backchannel_logout_uri(&self, uri: String) {
        self.state.lock().unwrap().backchannel_uri = uri;
    }

    pub fn exchanges(&self) -> usize {
        self.state.lock().unwrap().exchanges
    }

    pub fn userinfo_calls(&self) -> usize {
        self.state.lock().unwrap().userinfo_calls
    }

    pub fn set_claim_placement(&self, placement: ClaimPlacement) {
        self.state.lock().unwrap().claim_placement = placement;
    }

    pub fn set_userinfo_fault(&self, fault: UserinfoFault) {
        self.state.lock().unwrap().userinfo_fault = fault;
    }

    pub fn last_sid(&self) -> String {
        self.state.lock().unwrap().last_sid.clone()
    }

    pub fn sign_in_suite(&self, user: &str) -> String {
        let cookie_val = rand_token();
        let sid = format!("sid-{}", rand_token());
        let mut st = self.state.lock().unwrap();
        st.suite.insert(cookie_val.clone(), user.to_owned());
        st.sids.insert(cookie_val.clone(), sid);
        cookie_val
    }

    pub fn suite_user(&self, cookie_val: &str) -> String {
        self.state
            .lock()
            .unwrap()
            .suite
            .get(cookie_val)
            .cloned()
            .unwrap_or_default()
    }

    pub fn suite_sid(&self, cookie_val: &str) -> String {
        self.state
            .lock()
            .unwrap()
            .sids
            .get(cookie_val)
            .cloned()
            .unwrap_or_default()
    }

    pub fn logout_token(&self, sub: &str, sid: &str, edit: Option<LogoutTokenEdit>) -> String {
        let now = self.clock.now();
        let client_id = self.state.lock().unwrap().client_id.clone();
        let mut claims = Map::new();
        claims.insert("iss".into(), json!(self.url));
        claims.insert("aud".into(), json!(client_id));
        claims.insert("iat".into(), json!(now.timestamp()));
        claims.insert("exp".into(), json!((now + chrono::Duration::minutes(2)).timestamp()));
        claims.insert("jti".into(), json!(rand_token()));
        claims.insert(
            "events".into(),
            json!({"http://schemas.openid.net/event/backchannel-logout": {}}),
        );
        if !sub.is_empty() {
            claims.insert("sub".into(), json!(sub));
        }
        if !sid.is_empty() {
            claims.insert("sid".into(), json!(sid));
        }
        let mut parts = LogoutTokenParts {
            claims,
            typ: Some("logout+jwt".into()),
            use_other_key: false,
        };
        if let Some(f) = edit {
            f(&mut parts);
        }
        let keys = rsa_material();
        let key = if parts.use_other_key {
            EncodingKey::from_rsa_der(&keys.other_der)
        } else {
            EncodingKey::from_rsa_der(&keys.primary_der)
        };
        let mut header = Header::new(Algorithm::RS256);
        header.kid = Some(self.kid.clone());
        header.typ = parts.typ;
        jsonwebtoken::encode(&header, &parts.claims, &key).unwrap()
    }
}

async fn issuer_discovery(State(iss): State<FixtureIssuer>) -> Response {
    write_json(
        StatusCode::OK,
        &json!({
            "issuer": iss.url,
            "authorization_endpoint": format!("{}/oidc/authorize", iss.url),
            "token_endpoint": format!("{}/oidc/token", iss.url),
            "jwks_uri": format!("{}/oidc/jwks", iss.url),
            "userinfo_endpoint": format!("{}/oidc/userinfo", iss.url),
            "response_types_supported": ["code"],
            "subject_types_supported": ["public"],
            "id_token_signing_alg_values_supported": ["RS256"],
            "scopes_supported": ["openid", "email", "profile"],
            "token_endpoint_auth_methods_supported": ["client_secret_basic"],
            "code_challenge_methods_supported": ["S256"],
            "claims_supported": ["iss", "sub", "aud", "exp", "iat", "nonce", "email", "email_verified", "name"],
            "authorization_response_iss_parameter_supported": true,
        }),
    )
}

async fn issuer_jwks(State(iss): State<FixtureIssuer>) -> Response {
    let keys = rsa_material();
    write_json(
        StatusCode::OK,
        &json!({
            "keys": [{
                "kty": "RSA",
                "kid": iss.kid,
                "alg": "RS256",
                "use": "sig",
                "n": keys.primary_n,
                "e": keys.primary_e,
            }]
        }),
    )
}

async fn issuer_authorize(
    State(iss): State<FixtureIssuer>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let (client_id, redirect_uri) = {
        let st = iss.state.lock().unwrap();
        (st.client_id.clone(), st.redirect_uri.clone())
    };
    if q.get("client_id").map(String::as_str) != Some(client_id.as_str())
        || q.get("redirect_uri").map(String::as_str) != Some(redirect_uri.as_str())
    {
        return (StatusCode::BAD_REQUEST, "unknown client or redirect URI").into_response();
    }
    let has_openid = q
        .get("scope")
        .is_some_and(|s| s.split_whitespace().any(|w| w == "openid"));
    let state = q.get("state").cloned().unwrap_or_default();
    let nonce = q.get("nonce").cloned().unwrap_or_default();
    let challenge = q.get("code_challenge").cloned().unwrap_or_default();
    if q.get("response_type").map(String::as_str) != Some("code")
        || !has_openid
        || state.is_empty()
        || nonce.is_empty()
        || challenge.is_empty()
        || q.get("code_challenge_method").map(String::as_str) != Some("S256")
    {
        return (
            StatusCode::BAD_REQUEST,
            "code flow with openid, state, nonce and S256 PKCE required",
        )
            .into_response();
    }

    let req = AuthRequest {
        redirect: redirect_uri,
        state,
        nonce,
        challenge,
        user: String::new(),
    };

    if q.get("prompt").map(String::as_str) == Some("none") {
        let suite_val = req_cookie(&headers, SUITE_COOKIE).unwrap_or_default();
        let suite_user = iss.suite_user(&suite_val);
        if !suite_user.is_empty() {
            return finish_authorize(&iss, &headers, req, &suite_user);
        }
        let mut back = Url::parse(&req.redirect).unwrap();
        back.query_pairs_mut()
            .append_pair("state", &req.state)
            .append_pair("iss", &iss.url)
            .append_pair("error", "login_required");
        return see_other(back.as_str());
    }

    if let Some(hint) = q.get("login_hint")
        && !hint.is_empty()
    {
        return finish_authorize(&iss, &headers, req, hint);
    }

    (StatusCode::OK, "login page").into_response()
}

fn finish_authorize(iss: &FixtureIssuer, headers: &HeaderMap, mut req: AuthRequest, user: &str) -> Response {
    let fault = {
        let st = iss.state.lock().unwrap();
        if !st.users.contains_key(user) {
            return (StatusCode::BAD_REQUEST, "unknown user").into_response();
        }
        st.fault
    };
    req.user = user.to_owned();
    let mut back = Url::parse(&req.redirect).unwrap();
    {
        let mut qp = back.query_pairs_mut();
        qp.append_pair("state", &req.state);
        match fault {
            Fault::WrongCallbackIss => {
                qp.append_pair("iss", &format!("{}/other", iss.url));
            }
            Fault::NoCallbackIss => {}
            _ => {
                qp.append_pair("iss", &iss.url);
            }
        }
        if fault == Fault::ErrorCallback {
            qp.append_pair("error", "access_denied");
        } else {
            let code = rand_token();
            let suite_cookie = req_cookie(headers, SUITE_COOKIE).unwrap_or_default();
            let mut st = iss.state.lock().unwrap();
            let sid = st
                .sids
                .get(&suite_cookie)
                .cloned()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("sid-{}", rand_token()));
            st.codes.insert(
                code.clone(),
                IssuedCode {
                    req: req.clone(),
                    sid,
                    expires: iss.clock.now() + chrono::Duration::seconds(60),
                },
            );
            qp.append_pair("code", &code);
        }
    }
    see_other(back.as_str())
}

async fn issuer_token(State(iss): State<FixtureIssuer>, headers: HeaderMap, body: String) -> Response {
    let basic = parse_basic_auth(&headers);
    let form: HashMap<String, String> = url::form_urlencoded::parse(body.as_bytes()).into_owned().collect();
    let (client_id, client_secret) = {
        let st = iss.state.lock().unwrap();
        (st.client_id.clone(), st.client_secret.clone())
    };
    let basic_ok = match basic {
        Some((id, secret)) => {
            !form.contains_key("client_secret")
                && id == client_id
                && bool::from(secret.as_bytes().ct_eq(client_secret.as_bytes()))
        }
        None => false,
    };
    if !basic_ok {
        return write_json(StatusCode::UNAUTHORIZED, &json!({"error": "invalid_client"}));
    }

    let code = form.get("code").cloned().unwrap_or_default();
    let now = iss.clock.now();
    let (issued, fault, user, claim_placement) = {
        let mut st = iss.state.lock().unwrap();
        let issued = st.codes.remove(&code);
        let fault = st.fault;
        let user = issued.as_ref().and_then(|c| st.users.get(&c.req.user).cloned());
        let claim_placement = st.claim_placement.clone();
        (issued, fault, user, claim_placement)
    };

    let Some(got) = issued else {
        return write_json(StatusCode::BAD_REQUEST, &json!({"error": "invalid_grant"}));
    };
    if form.get("grant_type").map(String::as_str) != Some("authorization_code")
        || now >= got.expires
        || form.get("redirect_uri").map(String::as_str) != Some(got.req.redirect.as_str())
    {
        return write_json(StatusCode::BAD_REQUEST, &json!({"error": "invalid_grant"}));
    }
    let verifier = form.get("code_verifier").map(String::as_str).unwrap_or("");
    let sum = Sha256::digest(verifier.as_bytes());
    if URL_SAFE_NO_PAD.encode(sum) != got.req.challenge {
        return write_json(StatusCode::BAD_REQUEST, &json!({"error": "invalid_grant"}));
    }
    let user = user.unwrap();

    let mut claims = Map::new();
    claims.insert("iss".into(), json!(iss.url));
    claims.insert("sub".into(), json!(user.subject));
    claims.insert("aud".into(), json!(client_id));
    claims.insert("exp".into(), json!((now + chrono::Duration::minutes(5)).timestamp()));
    claims.insert("iat".into(), json!(now.timestamp()));
    claims.insert("nonce".into(), json!(got.req.nonce));
    claims.insert("email".into(), json!(user.email));
    claims.insert("email_verified".into(), json!(user.email_verified));
    if !got.sid.is_empty() && fault != Fault::NoSid {
        claims.insert("sid".into(), json!(got.sid));
    }
    if !user.name.is_empty() {
        claims.insert("name".into(), json!(user.name));
    }
    if let ClaimPlacement::IdToken(ref claim_name, ref val) = claim_placement {
        claims.insert(claim_name.clone(), val.clone());
    }

    match fault {
        Fault::WrongNonce => {
            claims.insert("nonce".into(), json!(format!("not-{}", got.req.nonce)));
        }
        Fault::WrongAudience => {
            claims.insert("aud".into(), json!("another-client"));
        }
        Fault::WrongTokenIss => {
            claims.insert("iss".into(), json!(format!("{}/other", iss.url)));
        }
        Fault::Expired => {
            claims.insert("iat".into(), json!((now - chrono::Duration::minutes(10)).timestamp()));
            claims.insert("exp".into(), json!((now - chrono::Duration::minutes(5)).timestamp()));
        }
        Fault::FutureIat => {
            claims.insert("iat".into(), json!((now + chrono::Duration::minutes(10)).timestamp()));
            claims.insert("exp".into(), json!((now + chrono::Duration::minutes(15)).timestamp()));
        }
        Fault::NoIat => {
            claims.remove("iat");
        }
        Fault::Unverified => {
            claims.insert("email_verified".into(), json!(false));
        }
        Fault::VerifiedAsString => {
            claims.insert("email_verified".into(), json!("true"));
        }
        Fault::NoEmail => {
            claims.remove("email");
        }
        Fault::NoSubject => {
            claims.remove("sub");
        }
        _ => {}
    }

    let keys = rsa_material();
    let (der, kid) = match fault {
        Fault::BadSignature => (&keys.other_der, iss.kid.as_str()),
        Fault::UnknownKid => (&keys.other_der, "fixture-unknown"),
        _ => (&keys.primary_der, iss.kid.as_str()),
    };
    let mut header = Header::new(Algorithm::RS256);
    header.typ = Some("JWT".into());
    header.kid = Some(kid.to_owned());
    let id_token = jsonwebtoken::encode(&header, &claims, &EncodingKey::from_rsa_der(der)).unwrap();

    let access_token = rand_token();
    let mut out = Map::new();
    out.insert("access_token".into(), json!(access_token));
    out.insert("token_type".into(), json!("Bearer"));
    out.insert("expires_in".into(), json!(300));
    if fault != Fault::NoIdToken {
        out.insert("id_token".into(), json!(id_token));
    }

    {
        let mut st = iss.state.lock().unwrap();
        st.exchanges += 1;
        st.access_tokens.insert(
            access_token,
            AccessTokenInfo {
                subject: user.subject.clone(),
                email: user.email.clone(),
                name: user.name.clone(),
                user_key: got.req.user.clone(),
            },
        );
        if let Some(s) = claims.get("sid").and_then(Value::as_str) {
            st.last_sid = s.to_owned();
        }
    }

    write_json(StatusCode::OK, &out)
}

async fn issuer_userinfo(State(iss): State<FixtureIssuer>, headers: HeaderMap) -> Response {
    let bearer = headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .map(str::to_owned);

    let (info, placement, fault) = {
        let mut st = iss.state.lock().unwrap();
        st.userinfo_calls += 1;
        let info = bearer
            .as_deref()
            .and_then(|tok| st.access_tokens.get(tok))
            .map(|i| (i.subject.clone(), i.email.clone(), i.name.clone(), i.user_key.clone()));
        (info, st.claim_placement.clone(), st.userinfo_fault)
    };

    match fault {
        UserinfoFault::ServerError => return (StatusCode::INTERNAL_SERVER_ERROR, "userinfo failed").into_response(),
        UserinfoFault::InvalidJson => return (StatusCode::OK, "not-json").into_response(),
        UserinfoFault::None | UserinfoFault::WrongSubject => {}
    }

    let Some((subject, email, name, _user_key)) = info else {
        return write_json(StatusCode::UNAUTHORIZED, &json!({"error": "invalid_token"}));
    };

    let mut out = Map::new();
    let reported_sub = if fault == UserinfoFault::WrongSubject {
        "sub-somebody-else".to_owned()
    } else {
        subject
    };
    out.insert("sub".into(), json!(reported_sub));
    out.insert("email".into(), json!(email));
    out.insert("email_verified".into(), json!(true));
    if !name.is_empty() {
        out.insert("name".into(), json!(name));
    }
    if let ClaimPlacement::UserinfoOnly(claim_name, val) = placement {
        out.insert(claim_name, val);
    }
    write_json(StatusCode::OK, &out)
}

async fn issuer_signout(
    State(iss): State<FixtureIssuer>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Some(v) = req_cookie(&headers, SUITE_COOKIE)
        && !v.is_empty()
    {
        let (target, sub, sid) = {
            let mut st = iss.state.lock().unwrap();
            let sid = st.sids.remove(&v).unwrap_or_default();
            let user_name = st.suite.remove(&v).unwrap_or_default();
            let sub = st.users.get(&user_name).map(|u| u.subject.clone()).unwrap_or_default();
            (st.backchannel_uri.clone(), sub, sid)
        };
        if !target.is_empty() && !sid.is_empty() {
            let token = iss.logout_token(&sub, &sid, None);
            let client = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(5))
                .build()
                .unwrap();
            let _ = client
                .post(&target)
                .form(&[("logout_token", token.as_str())])
                .send()
                .await;
        }
    }

    let (client_id, redirect_uri) = {
        let st = iss.state.lock().unwrap();
        (st.client_id.clone(), st.redirect_uri.clone())
    };
    let mut resp = if q.get("client_id").map(String::as_str) == Some(client_id.as_str())
        && let Some(ret) = q.get("return_to")
        && same_origin_urls(ret, &redirect_uri)
    {
        see_other(ret)
    } else {
        (StatusCode::OK, "You are signed out.").into_response()
    };
    resp.headers_mut().append(
        SET_COOKIE,
        HeaderValue::from_str(&format!("{SUITE_COOKIE}=; Path=/; Max-Age=0")).unwrap(),
    );
    resp
}

fn same_origin_urls(raw: &str, registered: &str) -> bool {
    let (Ok(u), Ok(reg)) = (Url::parse(raw), Url::parse(registered)) else {
        return false;
    };
    u.username().is_empty()
        && u.password().is_none()
        && u.fragment().is_none()
        && u.scheme() == reg.scheme()
        && u.host() == reg.host()
        && u.port_or_known_default() == reg.port_or_known_default()
}

fn parse_basic_auth(headers: &HeaderMap) -> Option<(String, String)> {
    let val = headers.get(AUTHORIZATION)?.to_str().ok()?;
    let encoded = val.strip_prefix("Basic ")?;
    let bytes = BASE64_STD.decode(encoded).ok()?;
    let s = String::from_utf8(bytes).ok()?;
    let (id, secret) = s.split_once(':')?;
    Some((id.to_owned(), secret.to_owned()))
}

fn req_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    for hv in headers.get_all(COOKIE) {
        let Ok(raw) = hv.to_str() else { continue };
        for pair in raw.split(';') {
            if let Some((k, v)) = pair.trim().split_once('=')
                && k.trim() == name
            {
                return Some(v.trim().to_owned());
            }
        }
    }
    None
}

fn see_other(location: &str) -> Response {
    let mut resp = StatusCode::SEE_OTHER.into_response();
    resp.headers_mut()
        .insert(LOCATION, HeaderValue::from_str(location).unwrap());
    resp
}

pub struct Harness {
    pub issuer: FixtureIssuer,
    pub auth: Auth,
    pub app_url: String,
    pub clock: TestClock,
    pub sign_ins: Arc<Mutex<Vec<String>>>,
    pub ended: Arc<Mutex<Vec<String>>>,
    pub failures: Arc<Mutex<Vec<String>>>,
}

impl Harness {
    pub async fn start(configure: impl FnOnce(&mut Config)) -> Self {
        Self::start_with_hooks(configure, |h| h).await
    }

    pub async fn start_with_hooks(
        configure: impl FnOnce(&mut Config),
        configure_hooks: impl FnOnce(Hooks) -> Hooks,
    ) -> Self {
        let clock = TestClock::new();
        let issuer = FixtureIssuer::start(clock.clone()).await;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let app_addr = listener.local_addr().unwrap();
        let app_url = format!("http://{app_addr}");
        issuer.set_redirect_uri(format!("{app_url}{CALLBACK_PATH}"));

        let sign_ins = Arc::new(Mutex::new(Vec::new()));
        let ended = Arc::new(Mutex::new(Vec::new()));
        let failures = Arc::new(Mutex::new(Vec::new()));

        let failures_log = failures.clone();
        let mut cfg = Config {
            issuer: issuer.url.clone(),
            client_id: TEST_CLIENT_ID.into(),
            client_secret: TEST_SECRET.into(),
            public_origin: app_url.clone(),
            session_ttl: Duration::from_secs(3600),
            clock: Some(clock.as_webauth_clock()),
            logger: Some(Arc::new(move |msg| {
                failures_log.lock().unwrap().push(msg.to_owned());
            })),
            ..Config::default()
        };
        configure(&mut cfg);

        let sign_ins_hook = sign_ins.clone();
        let ended_hook = ended.clone();
        let hooks = Hooks::new()
            .on_sign_in(move |s, intent, return_path| {
                sign_ins_hook
                    .lock()
                    .unwrap()
                    .push(format!("{} {} {}", s.identity.subject, intent, return_path));
                if let Some(tok) = intent.strip_prefix("invite:") {
                    format!("/joined/{tok}")
                } else {
                    return_path.to_owned()
                }
            })
            .on_session_ended(move |s| {
                ended_hook.lock().unwrap().push(s.id.clone());
            });
        let hooks = configure_hooks(hooks);

        let auth = Auth::new(cfg, hooks).await.expect("webauth::Auth::new");

        let auth_me = auth.clone();
        let auth_invite = auth.clone();
        let auth_doc = auth.clone();
        let auth_signup = auth.clone();
        let auth_unsafe = auth.clone();

        let router = Router::new()
            .merge(auth.router())
            .route(
                "/me",
                get(move |headers: HeaderMap| {
                    let auth = auth_me.clone();
                    async move {
                        let Some(s) = auth.current(&headers).await else {
                            return write_json(StatusCode::UNAUTHORIZED, &json!({"error": "Signed_Out"}));
                        };
                        write_json(
                            StatusCode::OK,
                            &json!({
                                "id": s.id,
                                "issuer": s.identity.issuer,
                                "subject": s.identity.subject,
                                "email": s.identity.email,
                                "apps": s.identity.apps,
                                "sid": s.sid,
                            }),
                        )
                    }
                }),
            )
            .route(
                "/invite/{token}",
                get(move |Path(token): Path<String>, headers: HeaderMap| {
                    let auth = auth_invite.clone();
                    async move { auth.begin_login(&headers, "/", &format!("invite:{token}"), true) }
                }),
            )
            .route(
                "/signup-handler",
                get(move |method: Method, uri: Uri, headers: HeaderMap| {
                    let auth = auth_signup.clone();
                    async move { auth.handle_signup(&method, &uri, &headers).await }
                }),
            )
            .route(
                "/d/{id}",
                any(
                    move |Path(id): Path<String>, method: Method, uri: Uri, headers: HeaderMap| {
                        let auth = auth_doc.clone();
                        async move {
                            let req_uri = uri
                                .path_and_query()
                                .map(|pq| pq.as_str().to_owned())
                                .unwrap_or_else(|| uri.path().to_owned());
                            let Some(s) = auth.current(&headers).await else {
                                if let Some(resp) = auth.quick_check(&method, &headers, &req_uri).await {
                                    return resp;
                                }
                                return (StatusCode::UNAUTHORIZED, format!("prompt:{req_uri}")).into_response();
                            };
                            (StatusCode::OK, format!("doc:{id}:{}", s.identity.subject)).into_response()
                        }
                    },
                ),
            )
            .route(
                "/unsafe-check",
                get(
                    move |method: Method, Query(q): Query<HashMap<String, String>>, headers: HeaderMap| {
                        let auth = auth_unsafe.clone();
                        async move {
                            let target = q.get("target").map(String::as_str).unwrap_or("");
                            if let Some(resp) = auth.quick_check(&method, &headers, target).await {
                                return resp;
                            }
                            (StatusCode::OK, "prompt").into_response()
                        }
                    },
                ),
            )
            .route(
                "/",
                get(|uri: Uri| async move {
                    let q = uri.query().unwrap_or("");
                    (StatusCode::OK, format!("root:{q}"))
                }),
            );

        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        Self {
            issuer,
            auth,
            app_url,
            clock,
            sign_ins,
            ended,
            failures,
        }
    }

    pub fn browser(&self) -> Browser {
        let jar = Arc::new(Jar::default());
        self.browser_with_jar(jar)
    }

    pub fn browser_with_jar(&self, jar: Arc<Jar>) -> Browser {
        let client = reqwest::Client::builder()
            .cookie_provider(jar.clone())
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap();
        Browser {
            app_url: self.app_url.clone(),
            issuer_url: self.issuer.url.clone(),
            jar,
            client,
        }
    }

    pub fn recorded_sign_ins(&self) -> Vec<String> {
        self.sign_ins.lock().unwrap().clone()
    }

    pub fn recorded_ended(&self) -> Vec<String> {
        self.ended.lock().unwrap().clone()
    }

    pub fn recorded_failures(&self) -> Vec<String> {
        self.failures.lock().unwrap().clone()
    }

    pub async fn post_logout(&self, token: &str) -> TestResponse {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let resp = client
            .post(format!("{}{}", self.app_url, webauth::BACKCHANNEL_LOGOUT_PATH))
            .form(&[("logout_token", token)])
            .send()
            .await
            .unwrap();
        TestResponse::from_reqwest(resp).await
    }

    pub async fn signed_in_with_sid(&self, user: &str) -> (Browser, String) {
        let b = self.browser();
        b.sign_in("/auth/login", user).await;
        assert!(b.signed_in().await, "{user} did not sign in");
        let sid = self.issuer.last_sid();
        assert!(!sid.is_empty(), "fixture issued no sid");
        (b, sid)
    }
}

pub struct TestResponse {
    pub status: u16,
    pub location: String,
    pub headers: reqwest::header::HeaderMap,
    pub body: String,
    pub json: Value,
}

impl TestResponse {
    pub async fn from_reqwest(resp: reqwest::Response) -> Self {
        let status = resp.status().as_u16();
        let headers = resp.headers().clone();
        let location = headers
            .get(LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned();
        let body = resp.text().await.unwrap_or_default();
        let json = serde_json::from_str(&body).unwrap_or(Value::Null);
        Self {
            status,
            location,
            headers,
            body,
            json,
        }
    }

    pub fn set_cookies(&self) -> Vec<String> {
        self.headers
            .get_all(SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok().map(str::to_owned))
            .collect()
    }

    pub fn set_cookie_named(&self, name: &str) -> Option<String> {
        let prefix = format!("{name}=");
        self.set_cookies().into_iter().find(|c| c.starts_with(&prefix))
    }
}

pub struct Browser {
    pub app_url: String,
    pub issuer_url: String,
    pub jar: Arc<Jar>,
    pub client: reqwest::Client,
}

impl Browser {
    pub async fn do_req(&self, method: Method, target: &str, origin: Option<&str>) -> TestResponse {
        let url = if target.starts_with('/') {
            format!("{}{}", self.app_url, target)
        } else {
            target.to_owned()
        };
        let mut req = self.client.request(method, &url);
        if let Some(o) = origin {
            req = req.header(ORIGIN, o);
        }
        let resp = req.send().await.unwrap();
        TestResponse::from_reqwest(resp).await
    }

    pub async fn get(&self, path: &str) -> TestResponse {
        self.do_req(Method::GET, path, None).await
    }

    pub async fn post(&self, path: &str) -> TestResponse {
        self.do_req(Method::POST, path, Some(&self.app_url)).await
    }

    pub async fn begin(&self, path: &str) -> String {
        let r = self.get(path).await;
        assert!(
            r.status == 303 && r.location.starts_with(&format!("{}/oidc/authorize?", self.issuer_url)),
            "GET {path}: {} to {:?}, want redirect to issuer",
            r.status,
            r.location
        );
        r.location
    }

    pub async fn approve(&self, authorize: &str, user: &str) -> String {
        let mut u = Url::parse(authorize).unwrap();
        u.query_pairs_mut().append_pair("login_hint", user);
        let r = self.get(u.as_str()).await;
        assert!(
            r.status == 303 && r.location.starts_with(&format!("{}{}?", self.app_url, CALLBACK_PATH)),
            "issuer answered {} to {:?}: {}",
            r.status,
            r.location,
            r.body
        );
        r.location
    }

    pub async fn sign_in(&self, path: &str, user: &str) -> String {
        let auth = self.begin(path).await;
        let cb = self.approve(&auth, user).await;
        let r = self.get(&cb).await;
        assert_eq!(r.status, 303, "callback status {}, body: {}", r.status, r.body);
        r.location
    }

    pub async fn session(&self) -> TestResponse {
        let r = self.get(SESSION_PATH).await;
        assert_eq!(r.status, 200);
        assert_eq!(
            r.headers.get("cache-control").and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        r
    }

    pub async fn signed_in(&self) -> bool {
        self.session().await.json["signedIn"] == Value::Bool(true)
    }

    pub fn app_cookie_header(&self) -> String {
        let u = Url::parse(&self.app_url).unwrap();
        self.jar
            .cookies(&u)
            .and_then(|hv| hv.to_str().ok().map(str::to_owned))
            .unwrap_or_default()
    }

    pub fn app_cookies(&self) -> HashMap<String, String> {
        let mut out = HashMap::new();
        for pair in self.app_cookie_header().split(';') {
            if let Some((k, v)) = pair.trim().split_once('=') {
                out.insert(k.trim().to_owned(), v.trim().to_owned());
            }
        }
        out
    }

    pub fn issuer_cookie(&self, name: &str) -> String {
        let u = Url::parse(&self.issuer_url).unwrap();
        let header = self
            .jar
            .cookies(&u)
            .and_then(|hv| hv.to_str().ok().map(str::to_owned))
            .unwrap_or_default();
        for pair in header.split(';') {
            if let Some((k, v)) = pair.trim().split_once('=')
                && k.trim() == name
            {
                return v.trim().to_owned();
            }
        }
        String::new()
    }

    pub fn set_issuer_cookie(&self, name: &str, value: &str) {
        let u = Url::parse(&self.issuer_url).unwrap();
        self.jar.add_cookie_str(&format!("{name}={value}; Path=/"), &u);
    }

    pub fn set_app_cookie(&self, cookie_str: &str) {
        let u = Url::parse(&self.app_url).unwrap();
        self.jar.add_cookie_str(cookie_str, &u);
    }

    pub async fn follow(&self, start: &str) -> (TestResponse, Vec<String>) {
        let mut next = start.to_owned();
        let mut seen = Vec::new();
        for _ in 0..12 {
            if next.starts_with('/') {
                next = format!("{}{}", self.app_url, next);
            }
            seen.push(next.clone());
            let r = self.get(&next).await;
            if r.status != 303 && r.status != 302 {
                return (r, seen);
            }
            let base = Url::parse(&next).unwrap();
            next = base.join(&r.location).unwrap().to_string();
        }
        panic!("too many redirects: {seen:?}");
    }
}

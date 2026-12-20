mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::header::{HeaderName, HeaderValue, ORIGIN};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::IntoResponse;
use chrono::{DateTime, Utc};
use reqwest::cookie::Jar;
use serde_json::json;
use url::Url;
use webauth::{
    Auth, BoxFuture, CALLBACK_PATH, Config, FAILED_PATH, Hooks, Identity, LOGIN_PATH, LOGOUT_PATH, MemoryStore,
    SIGNUP_PATH, Session, SessionStore, StoreError, ValidCache, safe_return,
};

use common::{ClaimPlacement, Fault, Harness, TEST_CLIENT_ID, UserinfoFault};

#[tokio::test]
async fn sign_in_and_out() {
    let h = Harness::start(|_| {}).await;
    let b = h.browser();

    assert!(!b.signed_in().await, "signed in before signing in");
    let sess = b.session().await;
    assert_eq!(sess.json["login"], LOGIN_PATH);
    assert_eq!(sess.json["signup"], SIGNUP_PATH);
    assert_eq!(b.get("/me").await.status, 401);

    let landed = b.sign_in("/auth/login?return=/d/plans", "alice").await;
    assert_eq!(landed, "/d/plans");

    let r = b.session().await;
    assert_eq!(r.json["signedIn"], true);
    assert_eq!(r.json["user"]["email"], "alice@example.test");
    assert_eq!(r.json["user"]["name"], "Alice Example");
    DateTime::parse_from_rfc3339(r.json["expiresAt"].as_str().unwrap()).expect("expiresAt must be RFC3339");

    let me = b.get("/me").await;
    assert_eq!(me.status, 200);
    assert_eq!(me.json["issuer"], h.issuer.url);
    assert_eq!(me.json["subject"], "sub-alice-7f3a");
    let id = me.json["id"].as_str().unwrap().to_owned();
    assert!(h.auth.valid(&id).await, "live session must be valid");

    for (_, val) in b.app_cookies() {
        assert!(!id.contains(&val) && id != val, "session ID must not be cookie value");
    }

    assert_eq!(h.recorded_sign_ins(), vec!["sub-alice-7f3a  /d/plans"]);

    assert_eq!(b.post(LOGOUT_PATH).await.status, 204);
    assert!(!b.signed_in().await);
    assert!(!h.auth.valid(&id).await);
    assert_eq!(h.recorded_ended(), vec![id]);

    assert_eq!(b.get(LOGOUT_PATH).await.status, 405);
    assert_eq!(b.do_req(Method::POST, LOGIN_PATH, Some(&h.app_url)).await.status, 405);
    h.auth.close().await;
}

#[tokio::test]
async fn sign_in_replaces_the_session() {
    let h = Harness::start(|_| {}).await;
    let b = h.browser();
    b.sign_in("/auth/login", "alice").await;
    let first = b.get("/me").await.json["id"].as_str().unwrap().to_owned();

    b.sign_in("/auth/login", "bob").await;
    let me = b.get("/me").await;
    assert_eq!(me.json["subject"], "sub-bob-2c91");
    assert_ne!(me.json["id"].as_str().unwrap(), first);
    assert!(!h.auth.valid(&first).await, "replaced session must not be valid");
    assert_eq!(h.recorded_ended(), vec![first]);
    h.auth.close().await;
}

#[tokio::test]
async fn intent_reaches_after_sign_in() {
    let h = Harness::start(|_| {}).await;
    let b = h.browser();
    let authorize = b.begin("/invite/tok123").await;
    assert!(authorize.contains("screen_hint=signup"));
    assert!(!authorize.contains("tok123"), "intent must stay server-side");

    let cb = b.approve(&authorize, "bob").await;
    let r = b.get(&cb).await;
    assert_eq!(r.location, "/joined/tok123");
    assert_eq!(h.recorded_sign_ins(), vec!["sub-bob-2c91 invite:tok123 /"]);
    h.auth.close().await;
}

#[tokio::test]
async fn signup_asks_for_the_signup_page() {
    let h = Harness::start(|_| {}).await;
    let b = h.browser();
    assert!(b.begin(SIGNUP_PATH).await.contains("screen_hint=signup"));
    assert!(!b.begin(LOGIN_PATH).await.contains("screen_hint"));
    h.auth.close().await;
}

#[tokio::test]
async fn session_expires() {
    let h = Harness::start(|_| {}).await;
    let b = h.browser();
    b.sign_in("/auth/login", "alice").await;
    let id = b.get("/me").await.json["id"].as_str().unwrap().to_owned();

    h.clock.advance(chrono::Duration::minutes(59));
    assert!(b.signed_in().await);
    assert!(h.auth.valid(&id).await);

    h.clock.advance(chrono::Duration::minutes(2));
    assert!(!b.signed_in().await);
    assert!(!h.auth.valid(&id).await);
    h.auth.close().await;
}

#[tokio::test]
async fn login_negative_cases() {
    let h = Harness::start(|_| {}).await;

    async fn assert_failed(b: &common::Browser, callback: &str) {
        let r = b.get(callback).await;
        assert_eq!(r.status, 303);
        assert_eq!(r.location, FAILED_PATH);
        assert!(!b.signed_in().await, "failed sign-in must not create a session");
    }

    let faults = [
        Fault::WrongCallbackIss,
        Fault::NoCallbackIss,
        Fault::ErrorCallback,
        Fault::WrongNonce,
        Fault::WrongAudience,
        Fault::WrongTokenIss,
        Fault::Expired,
        Fault::FutureIat,
        Fault::NoIat,
        Fault::Unverified,
        Fault::VerifiedAsString,
        Fault::NoEmail,
        Fault::NoSubject,
        Fault::BadSignature,
        Fault::UnknownKid,
        Fault::NoIdToken,
    ];
    for f in faults {
        h.issuer.set_fault(f);
        let b = h.browser();
        let cb = b.approve(&b.begin("/auth/login").await, "alice").await;
        assert_failed(&b, &cb).await;
        h.issuer.set_fault(Fault::None);
    }

    // unverified account (carol)
    {
        let b = h.browser();
        let cb = b.approve(&b.begin("/auth/login").await, "carol").await;
        assert_failed(&b, &cb).await;
    }

    // state replay
    {
        let b = h.browser();
        let cb = b.approve(&b.begin("/auth/login").await, "alice").await;
        assert_eq!(b.get(&cb).await.location, "/");
        b.post(LOGOUT_PATH).await;
        assert_failed(&b, &cb).await;
    }

    // other browser (CSRF / login fixation)
    {
        let victim = h.browser();
        let attacker = h.browser();
        let cb = attacker.approve(&attacker.begin("/auth/login").await, "mallory").await;
        victim.begin("/auth/login").await;
        assert_failed(&victim, &cb).await;
    }

    // no binding cookie
    {
        let b = h.browser();
        let cb = b.approve(&b.begin("/auth/login").await, "alice").await;
        assert_failed(&h.browser(), &cb).await;
    }

    // unknown and missing state
    {
        let b = h.browser();
        b.begin("/auth/login").await;
        let mut u1 = Url::parse(&format!("{}{CALLBACK_PATH}", h.app_url)).unwrap();
        u1.query_pairs_mut()
            .append_pair("code", "x")
            .append_pair("iss", &h.issuer.url)
            .append_pair("state", "made-up");
        assert_failed(&b, u1.as_str()).await;

        let mut u2 = Url::parse(&format!("{}{CALLBACK_PATH}", h.app_url)).unwrap();
        u2.query_pairs_mut()
            .append_pair("code", "x")
            .append_pair("iss", &h.issuer.url);
        assert_failed(&b, u2.as_str()).await;
    }

    // expired transaction
    {
        let b = h.browser();
        let cb = b.approve(&b.begin("/auth/login").await, "alice").await;
        h.clock.advance(chrono::Duration::minutes(11));
        assert_failed(&b, &cb).await;
    }

    // code replay
    {
        let b = h.browser();
        let cb = b.approve(&b.begin("/auth/login").await, "alice").await;
        let u = Url::parse(&cb).unwrap();
        let code = u.query_pairs().find(|(k, _)| k == "code").unwrap().1.into_owned();
        b.get(&cb).await;

        let second = b.approve(&b.begin("/auth/login").await, "alice").await;
        let mut v = Url::parse(&second).unwrap();
        let pairs: Vec<(String, String)> = v
            .query_pairs()
            .map(|(k, val)| {
                if k == "code" {
                    (k.into_owned(), code.clone())
                } else {
                    (k.into_owned(), val.into_owned())
                }
            })
            .collect();
        v.query_pairs_mut().clear().extend_pairs(pairs);
        b.post(LOGOUT_PATH).await;
        assert_failed(&b, v.as_str()).await;
    }

    // open redirect
    for bad in [
        "//evil.example/x",
        "https://evil.example",
        "/\\evil.example",
        "javascript:alert(1)",
        "evil",
    ] {
        let b = h.browser();
        let mut u = Url::parse(&format!("{}{LOGIN_PATH}", h.app_url)).unwrap();
        u.query_pairs_mut().append_pair("return", bad);
        let path = format!("{}?{}", u.path(), u.query().unwrap());
        assert_eq!(b.sign_in(&path, "alice").await, "/");
    }

    // simultaneous tabs
    {
        let b = h.browser();
        let first = b.approve(&b.begin("/auth/login?return=/d/first").await, "alice").await;
        let second = b.approve(&b.begin("/auth/login?return=/d/second").await, "alice").await;
        assert_eq!(b.get(&second).await.location, "/d/second");
        assert_eq!(b.get(&first).await.location, "/d/first");
        assert!(b.signed_in().await);
    }

    // logout needs same origin
    {
        let b = h.browser();
        b.sign_in("/auth/login", "alice").await;
        assert_eq!(
            b.do_req(Method::POST, LOGOUT_PATH, Some("https://evil.example"))
                .await
                .status,
            403
        );
        assert_eq!(b.do_req(Method::POST, LOGOUT_PATH, None).await.status, 403);
        assert!(b.signed_in().await);
    }

    // authorization request parameters
    {
        let b = h.browser();
        let u = Url::parse(&b.begin("/auth/login").await).unwrap();
        let q: std::collections::HashMap<String, String> = u.query_pairs().into_owned().collect();
        assert_eq!(q.get("client_id").map(String::as_str), Some(TEST_CLIENT_ID));
        assert_eq!(
            q.get("redirect_uri").map(String::as_str),
            Some(format!("{}{CALLBACK_PATH}", h.app_url).as_str())
        );
        assert_eq!(q.get("response_type").map(String::as_str), Some("code"));
        assert_eq!(q.get("code_challenge_method").map(String::as_str), Some("S256"));
        assert_eq!(q.get("scope").map(String::as_str), Some("openid email profile"));
        assert!(!q.get("state").unwrap().is_empty());
        assert!(!q.get("nonce").unwrap().is_empty());
        assert_eq!(q.get("code_challenge").unwrap().len(), 43);
        assert!(!q.contains_key("code_verifier"));
    }

    let failures = h.recorded_failures();
    assert!(!failures.is_empty());
    assert!(failures[0].starts_with("webauth: sign-in failed: "));
    h.auth.close().await;
}

#[tokio::test]
async fn pending_sign_ins_are_limited() {
    let h = Harness::start(|_| {}).await;
    let b = h.browser();
    for _ in 0..16 {
        b.begin("/auth/login").await;
    }
    assert_eq!(b.get("/auth/login").await.status, 429);
    // Another browser is not held back.
    h.browser().begin("/auth/login").await;
    h.auth.close().await;
}

#[tokio::test]
async fn cookie_attributes() {
    let h = Harness::start(|_| {}).await;
    let b = h.browser();
    let r = b.get("/auth/login").await;
    let set_cookies = r.set_cookies();
    assert_eq!(set_cookies.len(), 1);
    let signin = &set_cookies[0];
    assert!(signin.starts_with("visi_signin="));
    assert!(!signin.contains("Domain="));
    assert!(signin.contains("HttpOnly"));
    assert!(signin.contains("Path=/"));
    assert!(signin.contains("SameSite=Lax"));
    assert!(!signin.contains("Secure"));

    let cb = b.approve(&r.location, "alice").await;
    let cb_resp = b.get(&cb).await;
    let sess_cookie = cb_resp.set_cookie_named("visi_session").unwrap();
    assert!(!sess_cookie.contains("Domain="));
    assert!(sess_cookie.contains("HttpOnly"));
    assert!(sess_cookie.contains("Path=/"));
    assert!(sess_cookie.contains("SameSite=Lax"));
    assert!(!sess_cookie.contains("Secure"));

    let cookies = b.app_cookies();
    assert!(cookies.contains_key("visi_session"));
    assert!(cookies.contains_key("visi_signin"));
    h.auth.close().await;
}

#[tokio::test]
async fn cookie_prefix_and_failed_path() {
    let h = Harness::start(|c| {
        c.cookie_prefix = "visical".into();
        c.failed_path = "/login?failed=1".into();
    })
    .await;
    let b = h.browser();
    b.sign_in("/auth/login", "alice").await;
    let cookies = b.app_cookies();
    assert!(cookies.contains_key("visical_session"));
    assert!(cookies.contains_key("visical_signin"));
    assert!(!cookies.contains_key("visi_session"));
    assert!(b.signed_in().await);

    h.issuer.set_fault(Fault::WrongNonce);
    let other = h.browser();
    let cb = other.approve(&other.begin("/auth/login").await, "alice").await;
    assert_eq!(other.get(&cb).await.location, "/login?failed=1");
    h.auth.close().await;
}

#[tokio::test]
async fn two_apps_share_a_host() {
    let one = Harness::start(|_| {}).await;
    let two = Harness::start(|c| {
        c.cookie_prefix = "two".into();
    })
    .await;
    let jar = Arc::new(Jar::default());
    let b1 = one.browser_with_jar(jar.clone());
    let b2 = two.browser_with_jar(jar);

    b1.sign_in("/auth/login", "alice").await;
    b2.sign_in("/auth/login", "bob").await;

    assert_eq!(b1.get("/me").await.json["subject"], "sub-alice-7f3a");
    assert_eq!(b2.get("/me").await.json["subject"], "sub-bob-2c91");
    one.auth.close().await;
    two.auth.close().await;
}

#[tokio::test]
async fn config_checks() {
    let h = Harness::start(|_| {}).await;
    let base = Config {
        issuer: h.issuer.url.clone(),
        client_id: TEST_CLIENT_ID.into(),
        client_secret: "x".into(),
        public_origin: "http://127.0.0.1:9".into(),
        ..Config::default()
    };

    type ConfigMutator = Box<dyn Fn(&mut Config)>;
    let mutators: Vec<(&str, ConfigMutator)> = vec![
        ("missing client id", Box::new(|c| c.client_id.clear())),
        (
            "origin with a path",
            Box::new(|c| c.public_origin = "http://127.0.0.1:9/app".into()),
        ),
        (
            "non-loopback http origin",
            Box::new(|c| c.public_origin = "http://deck.example".into()),
        ),
        (
            "production with an http issuer",
            Box::new(|c| {
                c.public_origin = "https://deck.example".into();
                c.production = true;
            }),
        ),
        ("production with an http origin", Box::new(|c| c.production = true)),
        (
            "cookie prefix with a space",
            Box::new(|c| c.cookie_prefix = "my app".into()),
        ),
        (
            "cookie prefix with a semicolon",
            Box::new(|c| c.cookie_prefix = "a;b".into()),
        ),
        (
            "absolute failed path",
            Box::new(|c| c.failed_path = "https://evil.example/".into()),
        ),
        (
            "protocol-relative failed path",
            Box::new(|c| c.failed_path = "//evil.example/".into()),
        ),
        (
            "empty app_access_claim",
            Box::new(|c| c.app_access_claim = Some("   ".into())),
        ),
    ];

    for (name, change) in mutators {
        let mut cfg = base.clone();
        change(&mut cfg);
        assert!(Auth::new(cfg, Hooks::default()).await.is_err(), "{name} was accepted");
    }

    let ok_auth = Auth::new(base.clone(), Hooks::default())
        .await
        .expect("loopback dev config should succeed");
    ok_auth.close().await;

    let mut bad_iss = base;
    bad_iss.issuer = format!("{}/other", h.issuer.url);
    assert!(
        Auth::new(bad_iss, Hooks::default()).await.is_err(),
        "discovery naming another issuer was accepted"
    );
    h.auth.close().await;
}

#[test]
fn safe_return_cases() {
    let long = format!("/{}", "a".repeat(1024));
    let cases = [
        ("", "/"),
        ("/", "/"),
        ("/d/abc?x=1#top", "/d/abc?x=1#top"),
        ("d/abc", "/"),
        ("//evil.example", "/"),
        ("/\\evil.example", "/"),
        ("/a\\b", "/"),
        ("https://evil.example", "/"),
        ("javascript:alert(1)", "/"),
        ("/a\nb", "/"),
        (long.as_str(), "/"),
    ];
    for (input, want) in cases {
        assert_eq!(safe_return(input), want, "safe_return({input:?})");
    }
}

#[tokio::test]
async fn same_origin_and_callback() {
    let h = Harness::start(|_| {}).await;
    let mut headers = HeaderMap::new();
    assert!(!h.auth.same_origin(&headers), "no Origin accepted");

    headers.insert(ORIGIN, HeaderValue::from_str(&h.app_url).unwrap());
    assert!(h.auth.same_origin(&headers), "app's own origin refused");

    headers.insert(
        HeaderName::from_static("sec-fetch-site"),
        HeaderValue::from_static("cross-site"),
    );
    assert!(!h.auth.same_origin(&headers), "cross-site fetch accepted");

    assert_eq!(h.auth.callback(), format!("{}{CALLBACK_PATH}", h.app_url));
    h.auth.close().await;
}

// --- store_test.go ports ---

#[tokio::test]
async fn memory_store_operations() {
    let store = MemoryStore::new();
    let now = Utc::now();
    let live = Session {
        id: "id-live".into(),
        identity: Identity {
            issuer: "https://grid.example".into(),
            subject: "sub-1".into(),
            email: "a@example.test".into(),
            name: "Alice".into(),
            apps: Some(vec!["mail".into(), "books".into()]),
        },
        sid: String::new(),
        created: now,
        expires: now + chrono::Duration::hours(1),
    };
    let expired = Session {
        id: "id-expired".into(),
        identity: Identity {
            issuer: "https://grid.example".into(),
            subject: "sub-2".into(),
            email: "b@example.test".into(),
            name: "Bob".into(),
            apps: None,
        },
        sid: String::new(),
        created: now - chrono::Duration::hours(2),
        expires: now - chrono::Duration::minutes(1),
    };

    store.put(&live).await.unwrap();
    store.put(&expired).await.unwrap();

    let mut got = store.get(&live.id).await.unwrap().unwrap();
    assert_eq!(got.identity, live.identity);
    // Mutating returned copy does not affect stored session.
    got.identity.email = "mutated@example.test".into();
    let got2 = store.get(&live.id).await.unwrap().unwrap();
    assert_eq!(got2.identity.email, live.identity.email);

    assert!(store.get(&expired.id).await.unwrap().is_none());

    store.put(&expired).await.unwrap();
    store.delete_expired(now).await.unwrap();
    assert!(store.delete(&expired.id).await.unwrap().is_none());

    let removed = store.delete(&live.id).await.unwrap().unwrap();
    assert_eq!(removed.id, live.id);
    assert!(store.delete(&live.id).await.unwrap().is_none());
}

struct FailingStore {
    inner: MemoryStore,
    state: Mutex<FailingState>,
}

#[derive(Default)]
struct FailingState {
    get_err: Option<String>,
    put_err: Option<String>,
    del_err: Option<String>,
    gets: usize,
    deletes: usize,
}

impl FailingStore {
    fn new() -> Self {
        Self {
            inner: MemoryStore::new(),
            state: Mutex::new(FailingState::default()),
        }
    }
}

impl SessionStore for FailingStore {
    fn get<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<Option<Session>, StoreError>> {
        Box::pin(async move {
            let err = {
                let mut st = self.state.lock().unwrap();
                st.gets += 1;
                st.get_err.clone()
            };
            if let Some(e) = err {
                return Err(StoreError::Other(e));
            }
            self.inner.get(id).await
        })
    }

    fn put<'a>(&'a self, session: &'a Session) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let err = self.state.lock().unwrap().put_err.clone();
            if let Some(e) = err {
                return Err(StoreError::Other(e));
            }
            self.inner.put(session).await
        })
    }

    fn delete<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<Option<Session>, StoreError>> {
        Box::pin(async move {
            let err = {
                let mut st = self.state.lock().unwrap();
                st.deletes += 1;
                st.del_err.clone()
            };
            if let Some(e) = err {
                return Err(StoreError::Other(e));
            }
            self.inner.delete(id).await
        })
    }

    fn delete_expired<'a>(&'a self, now: DateTime<Utc>) -> BoxFuture<'a, Result<(), StoreError>> {
        self.inner.delete_expired(now)
    }
}

#[tokio::test]
async fn store_errors_log_and_treat_as_signed_out() {
    let fs = Arc::new(FailingStore::new());
    let fs_cfg = fs.clone();
    let h = Harness::start(move |c| {
        c.sessions = Some(fs_cfg);
        c.valid_cache = ValidCache::Disabled;
    })
    .await;

    let b = h.browser();
    b.sign_in("/auth/login", "alice").await;
    let me = b.get("/me").await;
    assert_eq!(me.status, 200);
    let id = me.json["id"].as_str().unwrap().to_owned();

    // Inject Get failure
    fs.state.lock().unwrap().get_err = Some("db down".into());
    assert!(!b.signed_in().await);
    assert!(!h.auth.valid(&id).await);
    let logs = h.recorded_failures();
    assert!(logs.len() >= 2);
    for line in &logs {
        assert!(line.contains("db down"), "unexpected log: {line}");
    }

    // Inject Delete failure: SessionEnded must NOT run.
    {
        let mut st = fs.state.lock().unwrap();
        st.get_err = None;
        st.del_err = Some("delete boom".into());
    }
    assert_eq!(b.post(LOGOUT_PATH).await.status, 204);
    assert!(h.recorded_ended().is_empty());

    // Inject Put failure: sign-in fails cleanly without setting a session.
    {
        let mut st = fs.state.lock().unwrap();
        st.del_err = None;
        st.put_err = Some("put boom".into());
    }
    let b2 = h.browser();
    assert_eq!(b2.sign_in("/auth/login", "bob").await, FAILED_PATH);
    assert!(!b2.signed_in().await);
    h.auth.close().await;
}

#[tokio::test]
async fn valid_cache_logout_external_delete_and_disabled() {
    let fs = Arc::new(FailingStore::new());
    let fs_cfg = fs.clone();
    let h = Harness::start(move |c| {
        c.sessions = Some(fs_cfg);
        c.valid_cache = ValidCache::For(Duration::from_secs(5));
    })
    .await;

    // 1. Logout on the same Auth clears cache immediately.
    let b1 = h.browser();
    b1.sign_in("/auth/login", "alice").await;
    let id1 = b1.get("/me").await.json["id"].as_str().unwrap().to_owned();
    assert!(h.auth.valid(&id1).await);
    let gets1 = fs.state.lock().unwrap().gets;
    assert!(h.auth.valid(&id1).await);
    let gets2 = fs.state.lock().unwrap().gets;
    assert_eq!(gets1, gets2, "valid should hit cache");

    assert_eq!(b1.post(LOGOUT_PATH).await.status, 204);
    assert!(!h.auth.valid(&id1).await);

    // 2. External delete takes effect once cache TTL elapses.
    let b2 = h.browser();
    b2.sign_in("/auth/login", "bob").await;
    let id2 = b2.get("/me").await.json["id"].as_str().unwrap().to_owned();
    assert!(h.auth.valid(&id2).await);
    assert!(fs.delete(&id2).await.unwrap().is_some());

    h.clock.advance(chrono::Duration::seconds(4));
    assert!(h.auth.valid(&id2).await, "cached before TTL expires");
    h.clock.advance(chrono::Duration::seconds(2));
    assert!(!h.auth.valid(&id2).await, "invalid after cache TTL elapses");
    h.auth.close().await;

    // 3. Disabled cache observes external delete immediately.
    let store = Arc::new(MemoryStore::new());
    let store_cfg = store.clone();
    let h2 = Harness::start(move |c| {
        c.sessions = Some(store_cfg);
        c.valid_cache = ValidCache::Disabled;
    })
    .await;
    let b3 = h2.browser();
    b3.sign_in("/auth/login", "alice").await;
    let id3 = b3.get("/me").await.json["id"].as_str().unwrap().to_owned();
    assert!(h2.auth.valid(&id3).await);
    store.delete(&id3).await.unwrap();
    assert!(!h2.auth.valid(&id3).await);
    h2.auth.close().await;
}

#[tokio::test]
async fn close_is_idempotent() {
    let h = Harness::start(|_| {}).await;
    h.auth.close().await;
    h.auth.close().await;
}

#[tokio::test]
async fn app_access_claim_reads_id_token_and_falls_back_to_userinfo() {
    // 1. Custom generic claim name present in ID token -> read directly, userinfo not called.
    let h = Harness::start(|c| {
        c.app_access_claim = Some("suite_apps".into());
    })
    .await;
    h.issuer
        .set_claim_placement(ClaimPlacement::IdToken("suite_apps".into(), json!(["mail", "books"])));
    let b = h.browser();
    assert_eq!(b.sign_in("/auth/login", "alice").await, "/");
    let me = b.get("/me").await;
    assert_eq!(me.status, 200);
    assert_eq!(me.json["apps"], json!(["mail", "books"]));
    assert_eq!(
        h.issuer.userinfo_calls(),
        0,
        "userinfo should not be called when claim is in ID token"
    );

    // 2. Empty array in ID token is a present claim (not absent) -> userinfo not called.
    h.issuer
        .set_claim_placement(ClaimPlacement::IdToken("suite_apps".into(), json!([])));
    let b2 = h.browser();
    assert_eq!(b2.sign_in("/auth/login", "bob").await, "/");
    let me2 = b2.get("/me").await;
    assert_eq!(me2.json["apps"], json!([]));
    assert_eq!(h.issuer.userinfo_calls(), 0);

    // 3. Absent from ID token, present in userinfo -> falls back to userinfo with Bearer token.
    h.issuer.set_claim_placement(ClaimPlacement::UserinfoOnly(
        "suite_apps".into(),
        json!(["drive", "books"]),
    ));
    let b3 = h.browser();
    assert_eq!(b3.sign_in("/auth/login", "alice").await, "/");
    let me3 = b3.get("/me").await;
    assert_eq!(me3.json["apps"], json!(["drive", "books"]));
    assert_eq!(h.issuer.userinfo_calls(), 1);

    // 4. Absent from both ID token and userinfo -> apps is None (null).
    h.issuer.set_claim_placement(ClaimPlacement::Absent);
    let b4 = h.browser();
    assert_eq!(b4.sign_in("/auth/login", "alice").await, "/");
    let me4 = b4.get("/me").await;
    assert_eq!(me4.json["apps"], serde_json::Value::Null);
    assert_eq!(h.issuer.userinfo_calls(), 2);

    // 5. Malformed claim in ID token fails sign-in.
    h.issuer
        .set_claim_placement(ClaimPlacement::IdToken("suite_apps".into(), json!("books")));
    let b5 = h.browser();
    let cb = b5.approve(&b5.begin("/auth/login").await, "alice").await;
    let r = b5.get(&cb).await;
    assert_eq!(r.status, 303);
    assert_eq!(r.location, FAILED_PATH);
    assert!(!b5.signed_in().await);

    // 6. Malformed claim in userinfo fails sign-in.
    h.issuer
        .set_claim_placement(ClaimPlacement::UserinfoOnly("suite_apps".into(), json!([123])));
    let b6 = h.browser();
    let cb = b6.approve(&b6.begin("/auth/login").await, "alice").await;
    let r = b6.get(&cb).await;
    assert_eq!(r.status, 303);
    assert_eq!(r.location, FAILED_PATH);
    assert!(!b6.signed_in().await);

    // 7. Userinfo 500 or subject mismatch fails sign-in cleanly.
    h.issuer.set_claim_placement(ClaimPlacement::Absent);
    for uf in [
        UserinfoFault::ServerError,
        UserinfoFault::WrongSubject,
        UserinfoFault::InvalidJson,
    ] {
        h.issuer.set_userinfo_fault(uf);
        let bf = h.browser();
        let cb = bf.approve(&bf.begin("/auth/login").await, "alice").await;
        let r = bf.get(&cb).await;
        assert_eq!(r.status, 303);
        assert_eq!(r.location, FAILED_PATH);
        assert!(!bf.signed_in().await);
    }
    h.issuer.set_userinfo_fault(UserinfoFault::None);

    h.auth.close().await;

    // 8. Without app_access_claim configured, userinfo is never called and apps is None.
    let h_plain = Harness::start(|_| {}).await;
    h_plain
        .issuer
        .set_claim_placement(ClaimPlacement::IdToken("visi_apps".into(), json!(["books"])));
    let bp = h_plain.browser();
    assert_eq!(bp.sign_in("/auth/login", "alice").await, "/");
    assert_eq!(bp.get("/me").await.json["apps"], serde_json::Value::Null);
    assert_eq!(h_plain.issuer.userinfo_calls(), 0);
    h_plain.auth.close().await;
}

#[tokio::test]
async fn before_sign_in_hook_can_refuse_without_creating_session() {
    let h = Harness::start_with_hooks(
        |c| {
            c.app_access_claim = Some("visi_apps".into());
        },
        |hooks| {
            hooks.before_sign_in(|identity, _intent, _return_path| {
                if identity.has_app("books") {
                    Ok(())
                } else {
                    Err((StatusCode::FORBIDDEN, "app not enabled").into_response())
                }
            })
        },
    )
    .await;

    // Missing app -> 403 refusal page, no session cookie, no session stored, on_sign_in not called.
    h.issuer
        .set_claim_placement(ClaimPlacement::IdToken("visi_apps".into(), json!(["mail", "drive"])));
    let b1 = h.browser();
    let cb1 = b1.approve(&b1.begin("/auth/login").await, "alice").await;
    let r1 = b1.get(&cb1).await;
    assert_eq!(r1.status, 403);
    assert_eq!(r1.body, "app not enabled");
    assert!(r1.set_cookie_named("visi_session").is_none());
    assert_eq!(
        r1.headers.get("cache-control").and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    assert!(!b1.signed_in().await);
    assert!(h.recorded_sign_ins().is_empty());

    // Allowed app -> creates session and redirects normally.
    h.issuer.set_claim_placement(ClaimPlacement::UserinfoOnly(
        "visi_apps".into(),
        json!(["mail", "books"]),
    ));
    let b2 = h.browser();
    assert_eq!(b2.sign_in("/auth/login?return=/ok", "alice").await, "/ok");
    assert!(b2.signed_in().await);
    assert_eq!(h.recorded_sign_ins(), vec!["sub-alice-7f3a  /ok"]);

    h.auth.close().await;
}

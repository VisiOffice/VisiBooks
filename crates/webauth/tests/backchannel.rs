mod common;

use std::sync::{Arc, Mutex};

use chrono::{DateTime, Duration, Utc};
use serde_json::json;
use url::Url;
use webauth::{BACKCHANNEL_LOGOUT_PATH, BoxFuture, LOGOUT_PATH, MemoryStore, Session, SessionStore, StoreError};

use common::{Harness, LogoutTokenEdit, SUITE_COOKIE, TEST_CLIENT_ID};

#[tokio::test]
async fn backchannel_logout_ends_only_that_sign_in() {
    let h = Harness::start(|_| {}).await;
    let (alice1, sid1) = h.signed_in_with_sid("alice").await;
    let (alice2, sid2) = h.signed_in_with_sid("alice").await;
    let (bob, _) = h.signed_in_with_sid("bob").await;
    assert_ne!(sid1, sid2);
    let before = h.recorded_ended().len();

    let token = h.issuer.logout_token("sub-alice-7f3a", &sid1, None);
    let r = h.post_logout(&token).await;
    assert_eq!(r.status, 200);
    assert_eq!(
        r.headers.get("cache-control").and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    assert!(!alice1.signed_in().await);
    assert!(alice2.signed_in().await);
    assert!(bob.signed_in().await);
    assert_eq!(h.recorded_ended().len() - before, 1);

    // Replayed JTI is refused with 400.
    assert_eq!(h.post_logout(&token).await.status, 400);
    h.auth.close().await;
}

#[tokio::test]
async fn backchannel_logout_without_sid_ends_every_session_of_subject() {
    let h = Harness::start(|_| {}).await;
    let (alice1, _) = h.signed_in_with_sid("alice").await;
    let (alice2, _) = h.signed_in_with_sid("alice").await;
    let (bob, _) = h.signed_in_with_sid("bob").await;

    let r = h.post_logout(&h.issuer.logout_token("sub-alice-7f3a", "", None)).await;
    assert_eq!(r.status, 200);
    assert!(!alice1.signed_in().await);
    assert!(!alice2.signed_in().await);
    assert!(bob.signed_in().await);
    h.auth.close().await;
}

#[tokio::test]
async fn backchannel_logout_sid_and_sub_must_both_match() {
    let h = Harness::start(|_| {}).await;
    let (alice, sid) = h.signed_in_with_sid("alice").await;

    let r = h.post_logout(&h.issuer.logout_token("sub-bob-2c91", &sid, None)).await;
    assert_eq!(r.status, 200);
    assert!(alice.signed_in().await);

    // sid alone is enough.
    let r = h.post_logout(&h.issuer.logout_token("", &sid, None)).await;
    assert_eq!(r.status, 200);
    assert!(!alice.signed_in().await);
    h.auth.close().await;
}

#[tokio::test]
async fn backchannel_logout_refusals() {
    let h = Harness::start(|_| {}).await;
    let (alice, sid) = h.signed_in_with_sid("alice").await;
    let now = Utc::now();
    let other_iss = format!("{}/other", h.issuer.url);

    let cases: Vec<(&str, LogoutTokenEdit)> = vec![
        (
            "wrong aud",
            Box::new(|p| {
                p.claims.insert("aud".into(), json!("another-client"));
            }),
        ),
        (
            "wrong iss",
            Box::new(move |p| {
                p.claims.insert("iss".into(), json!(other_iss));
            }),
        ),
        (
            "typ JWT",
            Box::new(|p| {
                p.typ = Some("JWT".into());
            }),
        ),
        (
            "no typ",
            Box::new(|p| {
                p.typ = None;
            }),
        ),
        (
            "expired",
            Box::new(move |p| {
                p.claims
                    .insert("exp".into(), json!((now - Duration::minutes(2)).timestamp()));
            }),
        ),
        (
            "no exp",
            Box::new(|p| {
                p.claims.remove("exp");
            }),
        ),
        (
            "iat in the future",
            Box::new(move |p| {
                p.claims
                    .insert("iat".into(), json!((now + Duration::minutes(5)).timestamp()));
            }),
        ),
        (
            "iat too old",
            Box::new(move |p| {
                p.claims
                    .insert("iat".into(), json!((now - Duration::hours(1)).timestamp()));
            }),
        ),
        (
            "bad signature",
            Box::new(|p| {
                p.use_other_key = true;
            }),
        ),
        (
            "nonce",
            Box::new(|p| {
                p.claims.insert("nonce".into(), json!("n"));
            }),
        ),
        (
            "no events",
            Box::new(|p| {
                p.claims.remove("events");
            }),
        ),
        (
            "other event",
            Box::new(|p| {
                p.claims
                    .insert("events".into(), json!({"http://example.test/other": {}}));
            }),
        ),
        (
            "event not an object",
            Box::new(|p| {
                p.claims.insert(
                    "events".into(),
                    json!({"http://schemas.openid.net/event/backchannel-logout": "yes"}),
                );
            }),
        ),
        (
            "no sub or sid",
            Box::new(|p| {
                p.claims.remove("sub");
                p.claims.remove("sid");
            }),
        ),
        (
            "no jti",
            Box::new(|p| {
                p.claims.remove("jti");
            }),
        ),
    ];

    for (name, edit) in cases {
        let tok = h.issuer.logout_token("sub-alice-7f3a", &sid, Some(edit));
        let r = h.post_logout(&tok).await;
        assert_eq!(r.status, 400, "{name}: got {}, want 400", r.status);
    }

    for (name, raw) in [("not a JWT", "nope"), ("empty", "")] {
        let r = h.post_logout(raw).await;
        assert_eq!(r.status, 400, "{name}: got {}, want 400", r.status);
    }

    assert!(alice.signed_in().await, "refused token must not end session");

    // GET is not allowed.
    let get_resp = alice.get(BACKCHANNEL_LOGOUT_PATH).await;
    assert_eq!(get_resp.status, 405);
    assert_eq!(
        get_resp.headers.get("allow").and_then(|v| v.to_str().ok()),
        Some("POST")
    );

    // Media-type spelling of typ is accepted, case-insensitively.
    let ok = h.issuer.logout_token(
        "sub-alice-7f3a",
        &sid,
        Some(Box::new(|p| {
            p.typ = Some("Application/Logout+JWT".into());
        })),
    );
    assert_eq!(h.post_logout(&ok).await.status, 200);
    assert!(!alice.signed_in().await);
    h.auth.close().await;
}

#[tokio::test]
async fn backchannel_logout_from_issuer_sign_out() {
    let h = Harness::start(|_| {}).await;
    h.issuer
        .set_backchannel_logout_uri(format!("{}{BACKCHANNEL_LOGOUT_PATH}", h.app_url));
    let b = h.browser();
    let suite = h.issuer.sign_in_suite("alice");
    b.set_issuer_cookie(SUITE_COOKIE, &suite);
    b.sign_in("/auth/login", "alice").await;
    assert!(b.signed_in().await);
    assert_eq!(h.issuer.last_sid(), h.issuer.suite_sid(&suite));

    let (other, _) = h.signed_in_with_sid("alice").await;

    // Browser signs out at the issuer; issuer posts back-channel logout to app.
    b.get(&format!("{}/oidc/signout", h.issuer.url)).await;
    assert!(!b.signed_in().await);
    assert!(other.signed_in().await);
    h.auth.close().await;
}

#[tokio::test]
async fn suite_sign_out_sends_browser_to_issuer() {
    let h = Harness::start(|c| {
        c.suite_sign_out = true;
    })
    .await;
    let b = h.browser();
    b.sign_in("/auth/login", "alice").await;

    let want = h.auth.suite_sign_out_url();
    let u = Url::parse(&want).unwrap();
    assert_eq!(u.path(), "/oidc/signout");
    let q: std::collections::HashMap<String, String> = u.query_pairs().into_owned().collect();
    assert_eq!(q.get("client_id").map(String::as_str), Some(TEST_CLIENT_ID));
    assert_eq!(
        q.get("return_to").map(String::as_str),
        Some(format!("{}/", h.app_url).as_str())
    );

    // Fetch POST gets 200 {"signOut": url}.
    let r = b.post(LOGOUT_PATH).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json["signOut"], want);
    assert!(!b.signed_in().await);

    // Plain form POST gets 303 redirect to url.
    b.sign_in("/auth/login", "alice").await;
    let resp = b
        .client
        .post(format!("{}{LOGOUT_PATH}", h.app_url))
        .header("origin", &h.app_url)
        .header("content-type", "application/x-www-form-urlencoded")
        .body("")
        .send()
        .await
        .unwrap();
    let form_resp = common::TestResponse::from_reqwest(resp).await;
    assert_eq!(form_resp.status, 303);
    assert_eq!(form_resp.location, want);
    assert!(!b.signed_in().await);
    h.auth.close().await;

    // Without suite_sign_out, logout stays 204.
    let plain = Harness::start(|_| {}).await;
    let pb = plain.browser();
    pb.sign_in("/auth/login", "alice").await;
    assert_eq!(pb.post(LOGOUT_PATH).await.status, 204);
    plain.auth.close().await;
}

struct FlakyStore {
    inner: MemoryStore,
    fail: Mutex<bool>,
}

impl SessionStore for FlakyStore {
    fn get<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<Option<Session>, StoreError>> {
        self.inner.get(id)
    }

    fn put<'a>(&'a self, session: &'a Session) -> BoxFuture<'a, Result<(), StoreError>> {
        self.inner.put(session)
    }

    fn delete<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<Option<Session>, StoreError>> {
        self.inner.delete(id)
    }

    fn delete_expired<'a>(&'a self, now: DateTime<Utc>) -> BoxFuture<'a, Result<(), StoreError>> {
        self.inner.delete_expired(now)
    }

    fn supports_end_sessions(&self) -> bool {
        true
    }

    fn end_sessions<'a>(
        &'a self,
        issuer: &'a str,
        subject: &'a str,
        sid: &'a str,
    ) -> BoxFuture<'a, Result<Vec<Session>, StoreError>> {
        Box::pin(async move {
            let should_fail = {
                let mut f = self.fail.lock().unwrap();
                let cur = *f;
                *f = false;
                cur
            };
            if should_fail {
                return Err(StoreError::Other("database down".into()));
            }
            self.inner.end_sessions(issuer, subject, sid).await
        })
    }
}

#[tokio::test]
async fn backchannel_logout_store_failure_is_retried() {
    let store = Arc::new(FlakyStore {
        inner: MemoryStore::new(),
        fail: Mutex::new(true),
    });
    let h = Harness::start(move |c| {
        c.sessions = Some(store);
    })
    .await;

    let (alice, sid) = h.signed_in_with_sid("alice").await;
    let token = h.issuer.logout_token("sub-alice-7f3a", &sid, None);
    assert_eq!(h.post_logout(&token).await.status, 500);
    // Retry with same token succeeds because JTI was released on store failure.
    assert_eq!(h.post_logout(&token).await.status, 200);
    assert!(!alice.signed_in().await);
    h.auth.close().await;
}

struct PlainStore(MemoryStore);

impl SessionStore for PlainStore {
    fn get<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<Option<Session>, StoreError>> {
        self.0.get(id)
    }

    fn put<'a>(&'a self, session: &'a Session) -> BoxFuture<'a, Result<(), StoreError>> {
        self.0.put(session)
    }

    fn delete<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<Option<Session>, StoreError>> {
        self.0.delete(id)
    }

    fn delete_expired<'a>(&'a self, now: DateTime<Utc>) -> BoxFuture<'a, Result<(), StoreError>> {
        self.0.delete_expired(now)
    }
}

#[tokio::test]
async fn backchannel_logout_needs_session_ender() {
    let h = Harness::start(|c| {
        c.sessions = Some(Arc::new(PlainStore(MemoryStore::new())));
    })
    .await;
    let (_, sid) = h.signed_in_with_sid("alice").await;
    let r = h
        .post_logout(&h.issuer.logout_token("sub-alice-7f3a", &sid, None))
        .await;
    assert_eq!(r.status, 501);
    assert!(matches!(
        h.auth.end_sessions_for("sub-alice-7f3a", &sid).await,
        Err(webauth::Error::NoSessionEnder)
    ));
    h.auth.close().await;
}

#[tokio::test]
async fn end_sessions_for_ends_matching_sessions() {
    let h = Harness::start(|_| {}).await;
    let (alice1, sid1) = h.signed_in_with_sid("alice").await;
    let (alice2, _) = h.signed_in_with_sid("alice").await;
    assert!(h.auth.end_sessions_for("", "").await.is_err());

    let n = h.auth.end_sessions_for("sub-alice-7f3a", &sid1).await.unwrap();
    assert_eq!(n, 1);
    assert!(!alice1.signed_in().await);
    assert!(alice2.signed_in().await);

    let n = h.auth.end_sessions_for("sub-alice-7f3a", "").await.unwrap();
    assert_eq!(n, 1);
    assert!(!alice2.signed_in().await);
    h.auth.close().await;
}

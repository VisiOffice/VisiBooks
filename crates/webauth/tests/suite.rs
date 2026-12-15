mod common;

use url::Url;
use webauth::{CALLBACK_PATH, FAILED_PATH, LOGOUT_PATH, SIGNUP_PATH};

use common::{Fault, Harness, SUITE_COOKIE};

fn visited(seen: &[String], path: &str) -> bool {
    seen.iter()
        .any(|s| Url::parse(s).ok().is_some_and(|u| u.path() == path))
}

#[tokio::test]
async fn redirect_quick_check_signed_in() {
    let h = Harness::start(|c| {
        c.quick_check = true;
    })
    .await;
    let b = h.browser();
    b.set_issuer_cookie(SUITE_COOKIE, &h.issuer.sign_in_suite("alice"));

    let first = b.get("/d/plans?v=2").await;
    assert_eq!(first.status, 303);
    let auth_url = Url::parse(&first.location).unwrap();
    assert_eq!(auth_url.path(), "/oidc/authorize");
    let prompt = auth_url
        .query_pairs()
        .find(|(k, _)| k == "prompt")
        .map(|(_, v)| v.into_owned());
    assert_eq!(prompt.as_deref(), Some("none"));

    let checked = first.set_cookie_named("visi_checked").unwrap();
    assert!(checked.contains("Max-Age=600"));
    assert!(checked.contains("HttpOnly"));
    assert!(checked.contains("Path=/"));
    assert!(checked.contains("SameSite=Lax"));

    let (last, seen) = b.follow(&first.location).await;
    assert_eq!(last.status, 200);
    assert_eq!(last.body, "doc:plans:sub-alice-7f3a");
    assert!(seen.last().unwrap().ends_with("/d/plans?v=2"));
    assert_eq!(h.issuer.exchanges(), 1);
    assert!(b.signed_in().await);
    h.auth.close().await;
}

#[tokio::test]
async fn redirect_quick_check_login_required_and_checked_cookie() {
    let h = Harness::start(|c| {
        c.quick_check = true;
    })
    .await;
    let b = h.browser();

    let first = b.get("/d/plans?v=2").await;
    assert_eq!(first.status, 303);
    let checked = first.set_cookie_named("visi_checked").unwrap();
    assert!(checked.contains("Max-Age=600"));

    let (last, seen) = b.follow(&first.location).await;
    assert_eq!(last.status, 401);
    assert_eq!(last.body, "prompt:/d/plans?v=2");
    assert!(visited(&seen, "/oidc/authorize"));
    assert!(seen.last().unwrap().ends_with("/d/plans?v=2"));
    assert!(!b.signed_in().await);
    assert!(
        h.recorded_failures().is_empty(),
        "login_required must not be logged: {:?}",
        h.recorded_failures()
    );

    // Reload within 600 s: _checked stops a second check even if browser now has suite session.
    b.set_issuer_cookie(SUITE_COOKIE, &h.issuer.sign_in_suite("alice"));
    let reload = b.get("/d/plans?v=2").await;
    assert_eq!(reload.status, 401);
    assert_eq!(reload.body, "prompt:/d/plans?v=2");
    assert_eq!(h.issuer.exchanges(), 0);
    h.auth.close().await;
}

#[tokio::test]
async fn redirect_quick_check_other_failures_return_to_page() {
    for f in [
        Fault::ErrorCallback,
        Fault::WrongCallbackIss,
        Fault::Expired,
        Fault::Unverified,
    ] {
        let h = Harness::start(|c| {
            c.quick_check = true;
        })
        .await;
        h.issuer.set_fault(f);
        let b = h.browser();
        b.set_issuer_cookie(SUITE_COOKIE, &h.issuer.sign_in_suite("alice"));

        let (last, seen) = b.follow("/d/plans?tab=1").await;
        assert_eq!(last.status, 401, "fault {}: via {seen:?}", f.as_str());
        assert_eq!(last.body, "prompt:/d/plans?tab=1");
        assert!(!b.signed_in().await);
        let logs = h.recorded_failures();
        assert!(
            !logs.is_empty() && logs[0].starts_with("webauth: quick check failed: "),
            "fault {}: expected quick check failure log, got {logs:?}",
            f.as_str()
        );
        h.auth.close().await;
    }
}

#[tokio::test]
async fn redirect_quick_check_logout_prevents_immediate_re_sign_in() {
    let h = Harness::start(|c| {
        c.quick_check = true;
    })
    .await;
    let b = h.browser();
    b.set_issuer_cookie(SUITE_COOKIE, &h.issuer.sign_in_suite("alice"));

    let (last, _) = b.follow("/d/plans").await;
    assert_eq!(last.status, 200);
    assert!(b.signed_in().await);

    // Clear _checked from initial check to prove logout itself sets it.
    b.set_app_cookie("visi_checked=; Path=/; Max-Age=0");

    let out = b.post(LOGOUT_PATH).await;
    assert_eq!(out.status, 204);
    let checked = out.set_cookie_named("visi_checked").unwrap();
    assert!(checked.contains("Max-Age=600"));
    assert!(checked.contains("HttpOnly"));
    assert!(checked.contains("Path=/"));
    assert!(!b.signed_in().await);

    let reload = b.get("/d/plans").await;
    assert_eq!(reload.status, 401);
    assert_eq!(reload.body, "prompt:/d/plans");
    h.auth.close().await;
}

#[tokio::test]
async fn redirect_quick_check_off() {
    let h = Harness::start(|c| {
        c.quick_check = false;
    })
    .await;
    let b = h.browser();
    b.set_issuer_cookie(SUITE_COOKIE, &h.issuer.sign_in_suite("alice"));

    let r = b.get("/d/plans").await;
    assert_eq!(r.status, 401);
    assert_eq!(r.body, "prompt:/d/plans");
    assert!(r.set_cookie_named("visi_checked").is_none());

    assert_eq!(b.sign_in("/auth/login?return=/d/plans", "alice").await, "/d/plans");
    let out = b.post(LOGOUT_PATH).await;
    assert_eq!(out.status, 204);
    assert!(out.set_cookie_named("visi_checked").is_none());
    h.auth.close().await;
}

#[tokio::test]
async fn redirect_quick_check_callback_refusals() {
    let h = Harness::start(|c| {
        c.quick_check = true;
    })
    .await;

    // 1. Unknown state.
    let b = h.browser();
    let mut u = Url::parse(&format!("{}{CALLBACK_PATH}", h.app_url)).unwrap();
    u.query_pairs_mut()
        .append_pair("state", "never-started")
        .append_pair("code", "x")
        .append_pair("iss", &h.issuer.url);
    let r = b.get(u.as_str()).await;
    assert_eq!(r.status, 303);
    assert_eq!(r.location, FAILED_PATH);
    assert!(!b.signed_in().await);

    // 2. Wrong iss on ordinary sign-in.
    h.issuer.set_fault(Fault::WrongCallbackIss);
    let b = h.browser();
    let cb = b.approve(&b.begin("/auth/login?return=/d/secret").await, "alice").await;
    let r = b.get(&cb).await;
    assert_eq!(r.status, 303);
    assert_eq!(r.location, FAILED_PATH);
    assert!(!b.signed_in().await);
    h.issuer.set_fault(Fault::None);

    // 3. Callback from another browser does not consume or leak owner's quick check.
    let owner = h.browser();
    owner.set_issuer_cookie(SUITE_COOKIE, &h.issuer.sign_in_suite("alice"));
    let start = owner.get("/d/private").await;
    assert_eq!(start.status, 303);
    let iss_resp = owner.get(&start.location).await;
    assert_eq!(iss_resp.status, 303);
    assert!(iss_resp.location.starts_with(&format!("{}{CALLBACK_PATH}?", h.app_url)));

    // Stranger with no cookie.
    let stranger = h.browser();
    let res = stranger.get(&iss_resp.location).await;
    assert_eq!(res.status, 303);
    assert_eq!(res.location, FAILED_PATH);
    assert!(!stranger.signed_in().await);

    // Other browser with its own binding cookie.
    let other = h.browser();
    other.begin("/auth/login").await;
    let res = other.get(&iss_resp.location).await;
    assert_eq!(res.status, 303);
    assert_eq!(res.location, FAILED_PATH);
    assert!(!other.signed_in().await);

    // Rightful owner can still finish once.
    let res = owner.get(&iss_resp.location).await;
    assert_eq!(res.status, 303);
    assert_eq!(res.location, "/d/private");
    assert!(owner.signed_in().await);

    // Replay by owner is refused.
    owner.post(LOGOUT_PATH).await;
    let res = owner.get(&iss_resp.location).await;
    assert_eq!(res.status, 303);
    assert_eq!(res.location, FAILED_PATH);
    assert!(!owner.signed_in().await);
    h.auth.close().await;
}

#[tokio::test]
async fn redirect_return_to_signup_and_guards() {
    let h = Harness::start(|c| {
        c.quick_check = true;
    })
    .await;

    // return_to on /auth/login
    let b = h.browser();
    assert_eq!(
        b.sign_in("/auth/login?return_to=%2Fd%2Fdoc1%3Fa%3D1", "alice").await,
        "/d/doc1?a=1"
    );

    // return_to + screen_hint=signup on /auth/signup and handle_signup
    for path in [SIGNUP_PATH, "/signup-handler"] {
        let b = h.browser();
        let auth_url = b.begin(&format!("{path}?return_to=%2Fd%2Fdoc2")).await;
        let u = Url::parse(&auth_url).unwrap();
        let hint = u
            .query_pairs()
            .find(|(k, _)| k == "screen_hint")
            .map(|(_, v)| v.into_owned());
        assert_eq!(hint.as_deref(), Some("signup"));
        let cb = b.approve(&auth_url, "bob").await;
        assert_eq!(b.get(&cb).await.location, "/d/doc2");
    }

    // Unsafe return_to stays same-origin.
    for bad in [
        "//evil.example/x",
        "https://evil.example/x",
        "/\\evil.example",
        "javascript:alert(1)",
    ] {
        let mut u1 = Url::parse(&format!("{}/auth/login", h.app_url)).unwrap();
        u1.query_pairs_mut().append_pair("return_to", bad);
        let b = h.browser();
        assert_eq!(
            b.sign_in(&format!("{}?{}", u1.path(), u1.query().unwrap()), "alice")
                .await,
            "/"
        );

        let mut u2 = Url::parse(&format!("{}{SIGNUP_PATH}", h.app_url)).unwrap();
        u2.query_pairs_mut().append_pair("return_to", bad);
        let b2 = h.browser();
        assert_eq!(
            b2.sign_in(&format!("{}?{}", u2.path(), u2.query().unwrap()), "alice")
                .await,
            "/"
        );

        let mut u3 = Url::parse(&format!("{}/unsafe-check", h.app_url)).unwrap();
        u3.query_pairs_mut().append_pair("target", bad);
        let b3 = h.browser();
        let (last, seen) = b3.follow(&format!("{}?{}", u3.path(), u3.query().unwrap())).await;
        assert_eq!(last.status, 200);
        assert_eq!(seen.last().unwrap(), &format!("{}/", h.app_url));
    }

    // Non-GET never triggers quick_check.
    let b_post = h.browser();
    b_post.set_issuer_cookie(SUITE_COOKIE, &h.issuer.sign_in_suite("alice"));
    let r = b_post.post("/d/plans").await;
    assert_eq!(r.status, 401);
    assert_eq!(r.body, "prompt:/d/plans");

    // Capacity exceeded returns cleanly without 429 or _checked cookie.
    let b_cap = h.browser();
    for _ in 0..16 {
        b_cap.begin("/auth/login").await;
    }
    let res = b_cap.get("/d/plans").await;
    assert_eq!(res.status, 401);
    assert_eq!(res.body, "prompt:/d/plans");
    assert!(res.set_cookie_named("visi_checked").is_none());
    h.auth.close().await;
}

/// Port of the redirect-mode suite sign-out round trip from `suite_test.go`:
/// signing out ends the app session, sends the browser to the issuer's
/// `/oidc/signout`, clears the suite cookie at the issuer, and returns to `/`.
#[tokio::test]
async fn suite_sign_out_round_trip() {
    let h = Harness::start(|c| {
        c.quick_check = true;
        c.suite_sign_out = true;
    })
    .await;
    let b = h.browser();
    let suite_cookie = h.issuer.sign_in_suite("alice");
    b.set_issuer_cookie(SUITE_COOKIE, &suite_cookie);

    let (last, _) = b.follow("/d/plans").await;
    assert_eq!(last.status, 200);
    assert!(b.signed_in().await);

    let out = b.post(LOGOUT_PATH).await;
    assert_eq!(out.status, 200);
    let sign_out = out.json["signOut"].as_str().unwrap().to_owned();
    assert!(sign_out.starts_with(&format!("{}/oidc/signout?", h.issuer.url)));
    assert!(!b.signed_in().await);

    let (final_resp, seen) = b.follow(&sign_out).await;
    assert_eq!(final_resp.status, 200);
    assert_eq!(seen.last().unwrap(), &format!("{}/", h.app_url));
    assert!(h.issuer.suite_user(&suite_cookie).is_empty());
    assert!(b.issuer_cookie(SUITE_COOKIE).is_empty());
    h.auth.close().await;
}

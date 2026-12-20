#![cfg(feature = "postgres")]

mod common;

use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use axum::Router;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::get;
use chrono::{SubsecRound, Utc};
use reqwest::cookie::{CookieStore, Jar};
use serde_json::json;
use sqlx::{PgPool, Row};
use tokio::net::TcpListener;
use url::Url;
use webauth::{Auth, CALLBACK_PATH, Config, Hooks, Identity, LOGIN_PATH, PgStore, Session, SessionStore, write_json};

use common::{FixtureIssuer, TestClock, TestUser};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static CREATED: Mutex<bool> = Mutex::new(false);

#[allow(clippy::await_holding_lock)]
async fn test_pool() -> Option<PgPool> {
    let base = std::env::var("TEST_DATABASE_URL")
        .or_else(|_| std::env::var("WEBAUTH_TEST_DATABASE_URL"))
        .ok();
    let Some(base) = base else {
        println!("skipping: TEST_DATABASE_URL is not set");
        return None;
    };
    let url = DB_URL
        .get_or_init(|| {
            let name = format!("webauth_t_{}_{}", std::process::id(), Utc::now().timestamp_millis());
            let (prefix, _) = base.rsplit_once('/').expect("TEST_DATABASE_URL ends in /<db>");
            Some(format!("{prefix}/{name}"))
        })
        .clone()?;
    {
        let mut created = CREATED.lock().unwrap_or_else(|e| e.into_inner());
        if !*created {
            let name = url.rsplit_once('/').unwrap().1;
            let admin = PgPool::connect(&base).await.expect("connect TEST_DATABASE_URL");
            sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
                .execute(&admin)
                .await
                .expect("create webauth test database");
            admin.close().await;
            *created = true;
        }
    }
    Some(PgPool::connect(&url).await.expect("connect webauth test database"))
}

#[tokio::test]
async fn pgstore_crud_expiry_sweep_and_migrate_twice() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let store = PgStore::new(pool.clone());

    // Migrate twice must be idempotent.
    store.migrate().await.expect("first migrate");
    store.migrate().await.expect("second migrate");

    // Verify webauth_sessions has no company_id and no RLS.
    let cols: Vec<String> =
        sqlx::query("SELECT column_name FROM information_schema.columns WHERE table_name = 'webauth_sessions'")
            .fetch_all(&pool)
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.get("column_name"))
            .collect();
    assert!(!cols.contains(&"company_id".to_owned()));
    let rls: (bool, bool) =
        sqlx::query("SELECT relrowsecurity, relforcerowsecurity FROM pg_class WHERE relname = 'webauth_sessions'")
            .fetch_one(&pool)
            .await
            .map(|r| (r.get("relrowsecurity"), r.get("relforcerowsecurity")))
            .unwrap();
    assert_eq!(rls, (false, false));

    let now = Utc::now().trunc_subsecs(6);
    let live = Session {
        id: "hash-live-1".into(),
        identity: Identity {
            issuer: "https://issuer.example".into(),
            subject: "sub-alice-1".into(),
            email: "alice@example.test".into(),
            name: "Alice Example".into(),
            apps: Some(vec!["mail".into(), "books".into()]),
        },
        sid: "sid-live-1".into(),
        created: now,
        expires: now + chrono::Duration::hours(1),
    };
    let expired = Session {
        id: "hash-expired-1".into(),
        identity: Identity {
            issuer: "https://issuer.example".into(),
            subject: "sub-bob-1".into(),
            email: "bob@example.test".into(),
            name: "Bob Example".into(),
            apps: None,
        },
        sid: String::new(),
        created: now - chrono::Duration::hours(2),
        expires: now - chrono::Duration::minutes(1),
    };

    store.put(&live).await.unwrap();
    store.put(&expired).await.unwrap();

    // Empty session ID is refused.
    let mut empty = live.clone();
    empty.id.clear();
    assert!(store.put(&empty).await.is_err());

    let got = store.get(&live.id).await.unwrap().unwrap();
    assert_eq!(got, live);
    assert!(store.get("does-not-exist").await.unwrap().is_none());
    assert!(store.get(&expired.id).await.unwrap().is_none());

    // Expired row is still present until delete_expired sweeps it.
    let before: i64 = sqlx::query("SELECT COUNT(*) AS n FROM webauth_sessions WHERE id = $1")
        .bind(&expired.id)
        .fetch_one(&pool)
        .await
        .unwrap()
        .get("n");
    assert_eq!(before, 1);

    store.delete_expired(Utc::now()).await.unwrap();

    let after: i64 = sqlx::query("SELECT COUNT(*) AS n FROM webauth_sessions WHERE id = $1")
        .bind(&expired.id)
        .fetch_one(&pool)
        .await
        .unwrap()
        .get("n");
    assert_eq!(after, 0);

    // Live session survived sweep; delete returns it once.
    let removed = store.delete(&live.id).await.unwrap().unwrap();
    assert_eq!(removed, live);
    assert!(store.delete(&live.id).await.unwrap().is_none());
}

#[tokio::test]
async fn pgstore_session_survives_auth_restart() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let store1 = Arc::new(PgStore::new(pool.clone()));
    store1.migrate().await.unwrap();

    let clock = TestClock::new();
    let users = std::collections::HashMap::from([(
        "alice".into(),
        TestUser {
            subject: "sub-alice-pg".into(),
            email: "alice@example.test".into(),
            name: "Alice PG".into(),
            email_verified: true,
        },
    )]);
    let issuer = FixtureIssuer::start_with_client("vgc_pgstore_test", "pgstore-test-secret", users, clock).await;

    let app_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app_url = format!("http://{}", app_listener.local_addr().unwrap());
    issuer.set_redirect_uri(format!("{app_url}{CALLBACK_PATH}"));

    let auth1 = Auth::new(
        Config {
            issuer: issuer.url.clone(),
            client_id: "vgc_pgstore_test".into(),
            client_secret: "pgstore-test-secret".into(),
            public_origin: app_url.clone(),
            session_ttl: Duration::from_secs(3600),
            sessions: Some(store1),
            ..Config::default()
        },
        Hooks::default(),
    )
    .await
    .unwrap();

    let active_auth: Arc<tokio::sync::RwLock<Auth>> = Arc::new(tokio::sync::RwLock::new(auth1.clone()));
    let active_for_me = active_auth.clone();
    let active_for_login = active_auth.clone();
    let active_for_cb = active_auth.clone();

    let app = Router::new()
        .route(
            LOGIN_PATH,
            get(
                move |method: axum::http::Method, uri: axum::http::Uri, headers: HeaderMap| {
                    let lock = active_for_login.clone();
                    async move {
                        let a = lock.read().await.clone();
                        a.handle_login(&method, &uri, &headers).await
                    }
                },
            ),
        )
        .route(
            CALLBACK_PATH,
            get(
                move |method: axum::http::Method, uri: axum::http::Uri, headers: HeaderMap| {
                    let lock = active_for_cb.clone();
                    async move {
                        let a = lock.read().await.clone();
                        a.handle_callback(&method, &uri, &headers).await
                    }
                },
            ),
        )
        .route(
            "/me",
            get(move |headers: HeaderMap| {
                let lock = active_for_me.clone();
                async move {
                    let a = lock.read().await.clone();
                    let Some(s) = a.current(&headers).await else {
                        return StatusCode::UNAUTHORIZED.into_response();
                    };
                    write_json(
                        StatusCode::OK,
                        &json!({
                            "id": s.id,
                            "issuer": s.identity.issuer,
                            "subject": s.identity.subject,
                            "email": s.identity.email,
                        }),
                    )
                }
            }),
        );
    use axum::response::IntoResponse;
    tokio::spawn(async move {
        let _ = axum::serve(app_listener, app).await;
    });

    let jar = Arc::new(Jar::default());
    let client = reqwest::Client::builder()
        .cookie_provider(jar.clone())
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    let r1 = client.get(format!("{app_url}{LOGIN_PATH}")).send().await.unwrap();
    let loc1 = r1.headers().get("location").unwrap().to_str().unwrap().to_owned();
    let r2 = client.get(format!("{loc1}&login_hint=alice")).send().await.unwrap();
    let loc2 = r2.headers().get("location").unwrap().to_str().unwrap().to_owned();
    let r3 = client.get(&loc2).send().await.unwrap();
    assert_eq!(r3.status().as_u16(), 303);
    assert_eq!(r3.headers().get("location").unwrap().to_str().unwrap(), "/");

    // Verify raw cookie value is NOT stored directly in Postgres.
    let u = Url::parse(&app_url).unwrap();
    let cookie_hdr = jar.cookies(&u).unwrap().to_str().unwrap().to_owned();
    let raw_cookie = cookie_hdr
        .split(';')
        .find_map(|p| p.trim().strip_prefix("visi_session="))
        .expect("missing visi_session cookie");
    let raw_count: i64 = sqlx::query("SELECT COUNT(*) AS n FROM webauth_sessions WHERE id = $1")
        .bind(raw_cookie)
        .fetch_one(&pool)
        .await
        .unwrap()
        .get("n");
    assert_eq!(raw_count, 0, "raw cookie value must not be stored in DB");

    // Restart: close first Auth, create fresh PgStore + Auth.
    auth1.close().await;
    let store2 = Arc::new(PgStore::new(pool.clone()));
    let auth2 = Auth::new(
        Config {
            issuer: issuer.url.clone(),
            client_id: "vgc_pgstore_test".into(),
            client_secret: "pgstore-test-secret".into(),
            public_origin: app_url.clone(),
            session_ttl: Duration::from_secs(3600),
            sessions: Some(store2),
            ..Config::default()
        },
        Hooks::default(),
    )
    .await
    .unwrap();
    *active_auth.write().await = auth2.clone();

    let me_resp = client.get(format!("{app_url}/me")).send().await.unwrap();
    assert_eq!(me_resp.status().as_u16(), 200);
    let me: serde_json::Value = me_resp.json().await.unwrap();
    assert_eq!(me["subject"], "sub-alice-pg");
    assert_eq!(me["email"], "alice@example.test");
    assert_eq!(me["issuer"], issuer.url);
    assert!(auth2.valid(me["id"].as_str().unwrap()).await);
    auth2.close().await;
}

#[tokio::test]
async fn pgstore_end_sessions() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let store = PgStore::new(pool.clone());
    store.migrate().await.unwrap();

    let now = Utc::now().trunc_subsecs(6);
    let put = |id: &str, issuer: &str, subject: &str, sid: &str| {
        let store = store.clone();
        let sess = Session {
            id: id.into(),
            identity: Identity {
                issuer: issuer.into(),
                subject: subject.into(),
                email: format!("{subject}@example.test"),
                name: String::new(),
                apps: Some(vec![]),
            },
            sid: sid.into(),
            created: now,
            expires: now + chrono::Duration::hours(1),
        };
        async move { store.put(&sess).await.unwrap() }
    };

    put("end-old", "iss-end", "alice", "").await;
    put("end-a1", "iss-end", "alice", "s1").await;
    put("end-a2", "iss-end", "alice", "s2").await;
    put("end-a3", "iss-end", "alice", "s1").await;
    put("end-b1", "iss-end", "bob", "s3").await;
    put("end-x1", "other-iss-end", "alice", "s1").await;

    assert_eq!(store.get("end-a1").await.unwrap().unwrap().sid, "s1");

    let ids = |mut ss: Vec<Session>| -> Vec<String> {
        ss.sort_by(|a, b| a.id.cmp(&b.id));
        ss.into_iter().map(|s| s.id).collect()
    };

    // sid s1 with wrong subject ends nothing.
    let ended = store.end_sessions("iss-end", "bob", "s1").await.unwrap();
    assert!(ended.is_empty());

    // sid s1 with alice ends a1 and a3.
    let ended = store.end_sessions("iss-end", "alice", "s1").await.unwrap();
    assert_eq!(ids(ended), vec!["end-a1", "end-a3"]);

    // no-sid for alice ends remaining alice sessions (a2 and old).
    let ended = store.end_sessions("iss-end", "alice", "").await.unwrap();
    assert_eq!(ids(ended), vec!["end-a2", "end-old"]);

    // bob and other-iss sessions survived.
    assert!(store.get("end-b1").await.unwrap().is_some());
    assert!(store.get("end-x1").await.unwrap().is_some());

    // Empty subject and sid ends nothing.
    assert!(store.end_sessions("iss-end", "", "").await.unwrap().is_empty());
}

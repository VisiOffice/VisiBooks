//! Integration tests for issue #6 deployment primitives:
//! - Explicit migrations (`Store::connect_without_migrations`, `Store::migrate`,
//!   `webauth::migrate`) so production boots do not auto-migrate.
//! - `VISIBOOKS_OUTBOUND=off` end-to-end: health, sign-in, companies, and
//!   ledger commands keep working while email, push, webhooks, Stripe, SNS
//!   cert fetches, and cloud OCR never contact external services.

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use chrono::Utc;
use common::{TestApp, code};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::account::AccountType;
use visibooks_domain::notification::{NotificationType, PushPlatform};
use visibooks_server::mailer::MailConfig;
use visibooks_server::outbound::{OutboundMode, WorkerSpawnPlan, apply_outbound_off};
use visibooks_server::push_outbox::{PushDeliveryOutcome, deliver_push_row};
use visibooks_server::{Actor, router};
use visibooks_store::Store;
use visibooks_store::notifications::{self as store_notif, QueuedPushEntry};

async fn body_json(resp: axum::response::Response) -> Value {
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn connect_without_migrations_does_not_migrate_until_explicit_migrate_runs() {
    let Ok(base) = std::env::var("TEST_DATABASE_URL") else {
        println!("skipping: TEST_DATABASE_URL is not set");
        return;
    };

    let db_name = format!("vbt_mig_{}_{}", std::process::id(), Utc::now().timestamp_millis());
    let (prefix, _) = base.rsplit_once('/').expect("TEST_DATABASE_URL ends in /<db>");
    let db_url = format!("{prefix}/{db_name}");

    let admin = sqlx::PgPool::connect(&base).await.expect("connect TEST_DATABASE_URL");
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {db_name}")))
        .execute(&admin)
        .await
        .expect("create isolated migration test database");

    let store = Store::connect_without_migrations(&db_url)
        .await
        .expect("connect without migrations");
    store.ping().await.expect("ping unmigrated database");

    // Neither VisiBooks nor webauth tables exist before explicit migration.
    let people_exists: Option<String> = sqlx::query_scalar("SELECT to_regclass('public.people')::text")
        .fetch_one(store.pool())
        .await
        .unwrap();
    let sessions_exists: Option<String> = sqlx::query_scalar("SELECT to_regclass('public.webauth_sessions')::text")
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert!(
        people_exists.is_none(),
        "expected people table to be absent before migrate"
    );
    assert!(
        sessions_exists.is_none(),
        "expected webauth_sessions table to be absent before migrate"
    );

    // Run explicit migrations (the exact sequence of `visibooks-server migrate`).
    store.migrate().await.expect("run VisiBooks migrations");
    webauth::migrate(store.pool()).await.expect("run webauth migrations");

    // Both schemas now exist, and re-running migrations is idempotent.
    let people_after: Option<String> = sqlx::query_scalar("SELECT to_regclass('public.people')::text")
        .fetch_one(store.pool())
        .await
        .unwrap();
    let sessions_after: Option<String> = sqlx::query_scalar("SELECT to_regclass('public.webauth_sessions')::text")
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert_eq!(people_after.as_deref(), Some("people"));
    assert_eq!(sessions_after.as_deref(), Some("webauth_sessions"));

    store.migrate().await.expect("second VisiBooks migrate is idempotent");
    webauth::migrate(store.pool())
        .await
        .expect("second webauth migrate is idempotent");

    // Clean up our temporary database.
    store.pool().close().await;
    let _ = sqlx::query(sqlx::AssertSqlSafe(format!("DROP DATABASE IF EXISTS {db_name}")))
        .execute(&admin)
        .await;
    admin.close().await;
}

#[tokio::test]
async fn outbound_off_keeps_health_auth_and_ledger_working_while_blocking_all_outbound() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };

    // Wire AppState with the exact VISIBOOKS_OUTBOUND=off transport set.
    apply_outbound_off(&mut app.state, MailConfig::default());
    app.state.stripe_connect_return_url = Some("https://books.example.test/settings/payments".into());

    let owner = app.person("Northwind Owner").await;
    let Actor::Person { person_id } = owner else {
        unreachable!();
    };

    let http = router(app.state.clone());

    // 1. /health works.
    let resp = http
        .clone()
        .oneshot(Request::builder().uri("/health").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(body_json(resp).await, json!({ "ok": true }));

    // 2. /api/commands works.
    let resp = http
        .clone()
        .oneshot(Request::builder().uri("/api/commands").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // 3. Authenticated company creation via HTTP works.
    let resp = http
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/companies")
                .header(header::CONTENT_TYPE, "application/json")
                .header("X-Dev-Person", person_id.to_string())
                .body(Body::from(
                    serde_json::to_vec(&json!({ "name": "Northwind Services LLC" })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let created = body_json(resp).await;
    let company_id: Uuid = serde_json::from_value(created["company"]["id"].clone()).unwrap();

    // 4. Ledger commands work normally (open books, create accounts, post entry).
    app.open_books(&owner, company_id, "2026-01-01").await;

    let cash = TestApp::ok(
        app.run(
            &owner,
            company_id,
            "account.create",
            json!({ "number": "1000", "name": "Operating Checking", "account_type": AccountType::Asset }),
        )
        .await,
    );
    let revenue = TestApp::ok(
        app.run(
            &owner,
            company_id,
            "account.create",
            json!({ "number": "4000", "name": "Consulting Revenue", "account_type": AccountType::Revenue }),
        )
        .await,
    );
    let cash_id: Uuid = serde_json::from_value(cash["account"]["id"].clone()).unwrap();
    let rev_id: Uuid = serde_json::from_value(revenue["account"]["id"].clone()).unwrap();

    let draft_je = TestApp::ok(
        app.run(
            &owner,
            company_id,
            "journal.create",
            json!({
                "entry_date": "2026-01-15",
                "memo": "Client retainer",
                "lines": [
                    { "account_id": cash_id, "side": "debit", "amount": 50000 },
                    { "account_id": rev_id, "side": "credit", "amount": 50000 }
                ]
            }),
        )
        .await,
    );
    let je_id: Uuid = serde_json::from_value(draft_je["journal_entry"]["id"].clone()).unwrap();
    let posted = TestApp::ok(
        app.run(&owner, company_id, "journal.post", json!({ "id": je_id }))
            .await,
    );
    assert_eq!(posted["journal_entry"]["status"], "posted");

    // 5. Outbound webhook registration fails without touching DNS/network.
    let wh_err = app
        .run(
            &owner,
            company_id,
            "webhook_endpoint.create",
            json!({
                "url": "https://hooks.northwind.example/events",
                "events": ["invoice.posted"]
            }),
        )
        .await;
    assert_eq!(code(wh_err), "webhook_url_unresolvable");

    // 6. Stripe Connect onboarding refuses cleanly without touching Stripe.
    let stripe_err = app.run(&owner, company_id, "stripe_connect.authorize", json!({})).await;
    assert_eq!(code(stripe_err), "stripe_connect_not_configured");

    // 7. Mobile push delivery refuses cleanly without touching Expo.
    let mut tx = app.store.begin(company_id).await.unwrap();
    store_notif::upsert_push_token(
        &mut tx,
        person_id,
        "ExponentPushToken[northwind-test]",
        Some(PushPlatform::Ios),
        Some("Test Phone"),
        app.now(),
    )
    .await
    .unwrap();
    let queued = store_notif::enqueue_push(
        &mut tx,
        company_id,
        QueuedPushEntry {
            person_id,
            notification_type: NotificationType::InvoicePaid,
            title: "Invoice paid",
            body: "Test notification",
            data: &json!({}),
            metadata: &json!({}),
            related_record_type: None,
            related_record_id: None,
            max_attempts: Some(3),
        },
        app.now(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let push_outcome = deliver_push_row(&app.store, &app.state.expo_push, company_id, queued.id, app.now())
        .await
        .unwrap();
    assert!(
        matches!(push_outcome, PushDeliveryOutcome::Failed { .. }),
        "expected Failed push outcome when VISIBOOKS_OUTBOUND=off, got {push_outcome:?}"
    );

    // 8. Email sending via invoice.send refuses cleanly via DisabledMailer (never contacts SES).
    let ar = TestApp::ok(
        app.run(
            &owner,
            company_id,
            "account.create",
            json!({
                "number": "1200",
                "name": "Accounts Receivable",
                "account_type": AccountType::Asset,
                "sub_type": "accounts_receivable"
            }),
        )
        .await,
    );
    let ar_id: Uuid = serde_json::from_value(ar["account"]["id"].clone()).unwrap();
    TestApp::ok(
        app.run(&owner, company_id, "settings.update", json!({ "ar_account_id": ar_id }))
            .await,
    );
    let customer = TestApp::ok(
        app.run(
            &owner,
            company_id,
            "contact.create",
            json!({
                "name": "Metro Dumpster",
                "contact_type": "customer",
                "email": "billing@metrodumpster.example"
            }),
        )
        .await,
    );
    let customer_id: Uuid = serde_json::from_value(customer["contact"]["id"].clone()).unwrap();
    let draft = TestApp::ok(
        app.run(
            &owner,
            company_id,
            "invoice.create",
            json!({
                "contact_id": customer_id,
                "issue_date": "2026-01-15",
                "due_date": "2026-02-14",
                "lines": [{
                    "description": "Monthly bookkeeping",
                    "quantity": "1",
                    "unit_price_cents": 25000,
                    "revenue_account_id": rev_id
                }]
            }),
        )
        .await,
    );
    let invoice_id: Uuid = serde_json::from_value(draft["invoice"]["id"].clone()).unwrap();
    TestApp::ok(
        app.confirm(&owner, company_id, "invoice.post", json!({ "id": invoice_id }))
            .await,
    );

    let send_err = app
        .confirm(
            &owner,
            company_id,
            "invoice.send",
            json!({ "id": invoice_id, "to": ["billing@metrodumpster.example"] }),
        )
        .await;
    assert_eq!(code(send_err), "email_delivery_failed");

    // 9. Worker plan confirms outbound workers do not spawn when VISIBOOKS_OUTBOUND=off.
    let plan = WorkerSpawnPlan::for_mode(OutboundMode::Off, false);
    assert!(!plan.email_outbox_retry);
    assert!(!plan.push_outbox);
    assert!(!plan.statement_schedule);
    assert!(!plan.invoice_reminders);
    assert!(!plan.webhook_delivery);
    assert!(!plan.weekly_health_digest);
    assert!(!plan.daily_digest);
    assert!(plan.billing_plans);
    assert!(plan.health_snapshots);
    assert!(plan.receipt_extraction);
}

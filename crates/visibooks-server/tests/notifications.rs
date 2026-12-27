//! Integration tests for notification preferences, email senders, delivery log,
//! per-user device push tokens, and crash-safe mobile push notifications (issue #111).
//!
//! Includes ported cases from `spec/services/books/mobile_push_notifications/dispatch_spec.rb`
//! using strictly invented test fixtures.

mod common;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{Duration, TimeZone, Utc};
use common::{TestApp, code, empty};
use hmac::{Hmac, Mac};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sha2::Sha256;
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::mail::{EmailKind, SuppressionReason};
use visibooks_domain::notification::{ExpoPushTicket, ExpoPushTicketDetails};
use visibooks_domain::permissions::{Permission, Role};
use visibooks_server::Actor;
use visibooks_server::expo_push::{ExpoPushError, RecordingExpoPush};
use visibooks_server::mailer::{DisabledMailer, MailConfig, RecordingMailer};
use visibooks_server::push_outbox::{self, PushDeliveryOutcome};
use visibooks_server::router;
use visibooks_server::stripe_connect::{
    FakeStripeConnect, STRIPE_CONNECT_WEBHOOK_PATH, StripeConnectWebhookConfig, StripePaymentIntent,
};
use visibooks_store::{access, mail as mail_store, notifications as store_notif};

type HmacSha256 = Hmac<Sha256>;

fn person_id_of(actor: &Actor) -> Uuid {
    match *actor {
        Actor::Person { person_id } => person_id,
        _ => panic!("expected Actor::Person"),
    }
}

fn pref_map(resp: &Value) -> std::collections::HashMap<(String, String), (bool, bool, bool)> {
    resp["preferences"]
        .as_array()
        .expect("preferences array")
        .iter()
        .map(|entry| {
            (
                (
                    entry["notification_type"].as_str().unwrap().to_owned(),
                    entry["channel"].as_str().unwrap().to_owned(),
                ),
                (
                    entry["enabled"].as_bool().unwrap(),
                    entry["default_enabled"].as_bool().unwrap(),
                    entry["overridden"].as_bool().unwrap(),
                ),
            )
        })
        .collect()
}

async fn setup_invoicing_company(app: &mut TestApp, owner: &Actor) -> (Uuid, Uuid, Uuid, Uuid, Uuid) {
    let company = app.company(owner).await;
    app.open_books(owner, company, "2026-01-01").await;

    let cash_id = Uuid::parse_str(
        TestApp::ok(
            app.run(
                owner,
                company,
                "account.create",
                json!({
                    "number": "1010",
                    "name": "Operating Checking",
                    "account_type": "asset",
                    "sub_type": "bank"
                }),
            )
            .await,
        )["account"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();

    let ar_id = Uuid::parse_str(
        TestApp::ok(
            app.run(
                owner,
                company,
                "account.create",
                json!({
                    "number": "1200",
                    "name": "Accounts Receivable",
                    "account_type": "asset",
                    "sub_type": "accounts_receivable"
                }),
            )
            .await,
        )["account"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();

    let rev_id = Uuid::parse_str(
        TestApp::ok(
            app.run(
                owner,
                company,
                "account.create",
                json!({
                    "number": "4000",
                    "name": "Service Revenue",
                    "account_type": "revenue",
                    "sub_type": "income"
                }),
            )
            .await,
        )["account"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();

    TestApp::ok(
        app.run(
            owner,
            company,
            "settings.update",
            json!({
                "ar_account_id": ar_id,
                "default_revenue_account_id": rev_id,
                "payment_clearing_account_id": cash_id,
            }),
        )
        .await,
    );

    let contact_id = Uuid::parse_str(
        TestApp::ok(
            app.run(
                owner,
                company,
                "contact.create",
                json!({
                    "name": "Northwind Builders",
                    "contact_type": "customer",
                    "email": "billing@northwind-builders.example"
                }),
            )
            .await,
        )["contact"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();

    (company, cash_id, ar_id, rev_id, contact_id)
}

async fn create_and_post_invoice(
    app: &TestApp,
    owner: &Actor,
    company: Uuid,
    contact_id: Uuid,
    amount_cents: i64,
    issue_date: &str,
    due_date: &str,
) -> (Uuid, String) {
    let created = TestApp::ok(
        app.run(
            owner,
            company,
            "invoice.create",
            json!({
                "contact_id": contact_id,
                "issue_date": issue_date,
                "due_date": due_date,
                "currency": "USD",
                "lines": [{
                    "description": "Bookkeeping retainer",
                    "quantity": "1",
                    "unit_price_cents": amount_cents,
                }]
            }),
        )
        .await,
    );
    let inv_id = Uuid::parse_str(created["invoice"]["id"].as_str().unwrap()).unwrap();
    let posted = TestApp::ok(
        app.confirm(owner, company, "invoice.post", json!({ "id": inv_id }))
            .await,
    );
    let inv_num = posted["invoice"]["invoice_number"].as_str().unwrap().to_owned();
    (inv_id, inv_num)
}

#[tokio::test]
async fn preferences_defaults_update_isolation_and_auth() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Casey Owner").await;
    let viewer = app.person("Morgan Viewer").await;
    let company_a = app.company(&owner).await;
    let company_b = app.company(&owner).await;
    app.grant(company_a, &viewer, Role::Viewer).await;
    let (agent, _) = app
        .agent(
            company_a,
            &owner,
            &[Permission::Read, Permission::Prepare, Permission::Post],
        )
        .await;

    // 1. Agent keys are refused on both get and update.
    assert_eq!(
        code(app.run(&agent, company_a, "notification_preference.get", empty()).await),
        "person_only"
    );
    assert_eq!(
        code(
            app.run(
                &agent,
                company_a,
                "notification_preference.update",
                json!({ "email_enabled": false })
            )
            .await
        ),
        "person_only"
    );

    // 2. Defaults match Rails spec exactly.
    let initial = TestApp::ok(app.run(&owner, company_a, "notification_preference.get", empty()).await);
    assert_eq!(initial["email_enabled"], true);
    assert_eq!(initial["digest_frequency"], "off");
    let map = pref_map(&initial);
    assert_eq!(map.len(), 8);
    assert_eq!(map[&("recon_invalidated".into(), "email".into())], (true, true, false));
    assert_eq!(map[&("period_closed".into(), "email".into())], (false, false, false));
    assert_eq!(map[&("period_reopened".into(), "email".into())], (true, true, false));
    assert_eq!(map[&("weekly_health".into(), "email".into())], (true, true, false));
    assert_eq!(map[&("payment_initiated".into(), "email".into())], (true, true, false));
    assert_eq!(map[&("payment_failed".into(), "email".into())], (true, true, false));
    assert_eq!(map[&("invoice_paid".into(), "push".into())], (true, true, false));
    assert_eq!(map[&("invoice_overdue".into(), "push".into())], (true, true, false));

    // 3. Cannot pass another user's person_id / user_id (`deny_unknown_fields`).
    assert_eq!(
        code(
            app.run(
                &owner,
                company_a,
                "notification_preference.update",
                json!({ "person_id": person_id_of(&viewer), "email_enabled": false })
            )
            .await
        ),
        "invalid_input"
    );

    // 4. Unsupported (type, channel) pair is refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                company_a,
                "notification_preference.update",
                json!({
                    "preferences": [{
                        "notification_type": "period_closed",
                        "channel": "push",
                        "enabled": true
                    }]
                })
            )
            .await
        ),
        "unsupported_notification_channel"
    );

    // 5. Update applies only to signed-in person in company_a.
    let updated = TestApp::ok(
        app.run(
            &owner,
            company_a,
            "notification_preference.update",
            json!({
                "email_enabled": false,
                "digest_frequency": "weekly",
                "preferences": [
                    { "notification_type": "period_closed", "channel": "email", "enabled": true },
                    { "notification_type": "invoice_paid", "channel": "push", "enabled": false }
                ]
            }),
        )
        .await,
    );
    assert_eq!(updated["email_enabled"], false);
    assert_eq!(updated["digest_frequency"], "weekly");
    let updated_map = pref_map(&updated);
    assert_eq!(
        updated_map[&("period_closed".into(), "email".into())],
        (true, false, true)
    );
    assert_eq!(
        updated_map[&("invoice_paid".into(), "push".into())],
        (false, true, true)
    );

    // 6. Repeating the same values returns no_change.
    assert_eq!(
        code(
            app.run(
                &owner,
                company_a,
                "notification_preference.update",
                json!({ "digest_frequency": "weekly" })
            )
            .await
        ),
        "no_change"
    );

    // 7. Company B and Viewer in Company A are untouched (RLS + per-user isolation).
    let in_b = TestApp::ok(app.run(&owner, company_b, "notification_preference.get", empty()).await);
    assert_eq!(in_b["email_enabled"], true);
    assert_eq!(in_b["digest_frequency"], "off");
    assert_eq!(
        pref_map(&in_b)[&("period_closed".into(), "email".into())],
        (false, false, false)
    );

    let viewer_prefs = TestApp::ok(
        app.run(&viewer, company_a, "notification_preference.get", empty())
            .await,
    );
    assert_eq!(viewer_prefs["email_enabled"], true);
    assert_eq!(viewer_prefs["digest_frequency"], "off");
    TestApp::ok(
        app.run(
            &viewer,
            company_a,
            "notification_preference.update",
            json!({ "digest_frequency": "daily" }),
        )
        .await,
    );
    let viewer_after = TestApp::ok(
        app.run(&viewer, company_a, "notification_preference.get", empty())
            .await,
    );
    assert_eq!(viewer_after["digest_frequency"], "daily");
}

#[tokio::test]
async fn period_and_reconciliation_emails_honor_preferences_suppression_preview_and_log_deliveries() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let mailer = Arc::new(RecordingMailer::default());
    app.state.mailer = mailer.clone();

    let owner = app.person("Casey Owner").await;
    let admin = app.person("Taylor Admin").await;
    let suppressed_admin = app.person("Jordan Suppressed").await;
    let viewer = app.person("Morgan Viewer").await;

    let company = app.company(&owner).await;
    app.grant(company, &admin, Role::Admin).await;
    app.grant(company, &suppressed_admin, Role::Admin).await;
    app.grant(company, &viewer, Role::Viewer).await;
    app.open_books(&owner, company, "2026-01-01").await;

    // Suppress suppressed_admin's email in the installation-wide email_suppressions table.
    let suppressed_email = {
        let mut tx = app.store.begin_unscoped().await.unwrap();
        let p = access::get_person(&mut tx, person_id_of(&suppressed_admin))
            .await
            .unwrap()
            .unwrap();
        mail_store::upsert_suppression(
            &mut tx,
            &p.email,
            SuppressionReason::HardBounce,
            Some("Permanent"),
            Some("General"),
            None,
            Some("ses-bounce-1"),
            app.now(),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        p.email
    };

    // Create a cash account, revenue account, and a posted entry in Jan 2026 so we can test reconciliation.
    let cash_id = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                company,
                "account.create",
                json!({
                    "number": "1010",
                    "name": "Operating Checking",
                    "account_type": "asset",
                    "sub_type": "bank"
                }),
            )
            .await,
        )["account"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let rev_id = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                company,
                "account.create",
                json!({
                    "number": "4000",
                    "name": "Consulting Revenue",
                    "account_type": "revenue",
                    "sub_type": "income"
                }),
            )
            .await,
        )["account"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();

    let draft_je = TestApp::ok(
        app.run(
            &owner,
            company,
            "journal.create",
            json!({
                "entry_date": "2026-01-10",
                "memo": "Client deposit",
                "lines": [
                    { "account_id": cash_id, "side": "debit", "amount": 50_000 },
                    { "account_id": rev_id, "side": "credit", "amount": 50_000 }
                ]
            }),
        )
        .await,
    );
    let je_id = Uuid::parse_str(draft_je["journal_entry"]["id"].as_str().unwrap()).unwrap();
    let posted_je = TestApp::ok(app.run(&owner, company, "journal.post", json!({ "id": je_id })).await);
    let cash_line_id = posted_je["journal_entry"]["lines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["account_id"] == cash_id.to_string())
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let periods = TestApp::ok(app.run(&owner, company, "period.list", empty()).await);
    let period_id = Uuid::parse_str(periods["periods"][0]["id"].as_str().unwrap()).unwrap();

    // Complete a reconciliation for Jan 2026.
    let recon_id = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                company,
                "reconciliation.create",
                json!({
                    "account_id": cash_id,
                    "period_id": period_id,
                    "end_date": "2026-01-31",
                    "ending_balance_cents": 50_000
                }),
            )
            .await,
        )["reconciliation"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    TestApp::ok(
        app.run(
            &owner,
            company,
            "reconciliation.toggle_line",
            json!({ "id": recon_id, "journal_line_id": cash_line_id }),
        )
        .await,
    );
    TestApp::ok(
        app.run(&owner, company, "reconciliation.complete", json!({ "id": recon_id }))
            .await,
    );

    // Owner opts INTO period_closed (default is OFF).
    // Admin stays on default (period_closed OFF).
    // Suppressed admin opts INTO period_closed, but their email is suppressed!
    TestApp::ok(
        app.run(
            &owner,
            company,
            "notification_preference.update",
            json!({
                "preferences": [{ "notification_type": "period_closed", "channel": "email", "enabled": true }]
            }),
        )
        .await,
    );
    TestApp::ok(
        app.run(
            &suppressed_admin,
            company,
            "notification_preference.update",
            json!({
                "preferences": [{ "notification_type": "period_closed", "channel": "email", "enabled": true }]
            }),
        )
        .await,
    );

    // 1. Preview period.close MUST NOT send emails or persist delivery log rows!
    TestApp::ok(
        app.preview(&owner, company, "period.close", json!({ "id": period_id }))
            .await,
    );
    assert_eq!(mailer.count(), 0, "preview must never send notification emails");
    let deliveries_after_preview = TestApp::ok(app.run(&owner, company, "notification_delivery.list", empty()).await);
    assert_eq!(deliveries_after_preview["deliveries"].as_array().unwrap().len(), 0);

    // 2. Commit period.close -> only owner receives email; admin skipped (preference_off),
    //    suppressed_admin skipped (recipient_suppressed), viewer not eligible.
    TestApp::ok(
        app.run(&owner, company, "period.close", json!({ "id": period_id }))
            .await,
    );
    assert_eq!(mailer.count(), 1);
    let closed_email = &mailer.sent()[0];
    assert_eq!(closed_email.kind, EmailKind::PeriodClosed);
    assert!(closed_email.subject.starts_with("Period closed:"));
    assert!(closed_email.text_body.contains("Hi Casey Owner,"));
    assert!(!closed_email.text_body.contains("{{"));
    assert!(!closed_email.to.contains(&suppressed_email));

    let closed_deliveries = TestApp::ok(
        app.run(
            &owner,
            company,
            "notification_delivery.list",
            json!({ "notification_type": "period_closed" }),
        )
        .await,
    );
    let rows = closed_deliveries["deliveries"].as_array().unwrap();
    assert_eq!(rows.len(), 3, "owner sent + admin skipped + suppressed_admin skipped");
    assert!(
        rows.iter()
            .any(|r| r["person_id"] == person_id_of(&owner).to_string() && r["outcome"] == "sent")
    );
    assert!(rows.iter().any(|r| {
        r["person_id"] == person_id_of(&admin).to_string()
            && r["outcome"] == "skipped"
            && r["reason"] == "preference_off"
    }));
    assert!(rows.iter().any(|r| {
        r["person_id"] == person_id_of(&suppressed_admin).to_string()
            && r["outcome"] == "skipped"
            && r["reason"] == "recipient_suppressed"
    }));
    mailer.clear();

    // 3. Admin turns master email switch OFF -> should skip both recon_invalidated and period_reopened.
    TestApp::ok(
        app.run(
            &admin,
            company,
            "notification_preference.update",
            json!({ "email_enabled": false }),
        )
        .await,
    );

    // Reopen the closed period -> invalidates completed reconciliation AND reopens period.
    TestApp::ok(
        app.confirm(&owner, company, "period.reopen", json!({ "id": period_id }))
            .await,
    );
    let sent = mailer.sent();
    assert_eq!(sent.len(), 2, "owner gets recon_invalidated + period_reopened");
    assert!(sent.iter().any(|e| e.kind == EmailKind::ReconciliationInvalidated));
    assert!(sent.iter().any(|e| e.kind == EmailKind::PeriodReopened));
    let recon_mail = sent
        .iter()
        .find(|e| e.kind == EmailKind::ReconciliationInvalidated)
        .unwrap();
    assert_eq!(recon_mail.subject, "Reconciliation invalidated: Operating Checking");
    assert!(recon_mail.text_body.contains("Period reopened"));

    // Admin has skipped rows with email_notifications_off.
    let reopened_deliveries = TestApp::ok(
        app.run(
            &owner,
            company,
            "notification_delivery.list",
            json!({ "notification_type": "period_reopened", "person_id": person_id_of(&admin) }),
        )
        .await,
    );
    let admin_reopen = reopened_deliveries["deliveries"].as_array().unwrap();
    assert_eq!(admin_reopen.len(), 1);
    assert_eq!(admin_reopen[0]["outcome"], "skipped");
    assert_eq!(admin_reopen[0]["reason"], "email_notifications_off");
    mailer.clear();

    // 4. Re-complete reconciliation and reverse the journal entry -> triggers recon_invalidated ("Entry reversed").
    TestApp::ok(
        app.run(&owner, company, "reconciliation.restart", json!({ "id": recon_id }))
            .await,
    );
    TestApp::ok(
        app.run(&owner, company, "reconciliation.complete", json!({ "id": recon_id }))
            .await,
    );
    TestApp::ok(
        app.confirm(&owner, company, "journal.reverse", json!({ "id": je_id }))
            .await,
    );
    assert_eq!(mailer.count(), 1);
    assert_eq!(mailer.sent()[0].kind, EmailKind::ReconciliationInvalidated);
    assert!(mailer.sent()[0].text_body.contains("Entry reversed"));
    mailer.clear();

    // 5. Delivery log permissions & recent-window filtering using app.set_now.
    assert_eq!(
        code(app.run(&viewer, company, "notification_delivery.list", empty()).await),
        "forbidden"
    );
    let all_now = TestApp::ok(
        app.run(&owner, company, "notification_delivery.list", json!({ "days": 30 }))
            .await,
    );
    let total_count = all_now["deliveries"].as_array().unwrap().len();
    assert!(total_count >= 9);

    // Move clock forward 10 days: days=7 excludes earlier deliveries, days=30 still includes them.
    app.set_now(app.now() + Duration::days(10));
    let recent_7 = TestApp::ok(
        app.run(&owner, company, "notification_delivery.list", json!({ "days": 7 }))
            .await,
    );
    assert_eq!(recent_7["deliveries"].as_array().unwrap().len(), 0);
    let recent_30 = TestApp::ok(
        app.run(&owner, company, "notification_delivery.list", json!({ "days": 30 }))
            .await,
    );
    assert_eq!(recent_30["deliveries"].as_array().unwrap().len(), total_count);

    // 6. Mailer failure (DisabledMailer) must NOT fail period.close; it records outcome=failed.
    app.state.mailer = Arc::new(DisabledMailer::new(MailConfig::default()));
    // Reopen period was already open; create a fresh empty open period to close cleanly.
    let feb_id = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                company,
                "period.create",
                json!({ "name": "Feb 2026", "start_date": "2026-02-01", "end_date": "2026-02-28" }),
            )
            .await,
        )["period"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    TestApp::ok(app.run(&owner, company, "period.close", json!({ "id": feb_id })).await);
    let failed_deliveries = TestApp::ok(
        app.run(
            &owner,
            company,
            "notification_delivery.list",
            json!({ "notification_type": "period_closed", "outcome": "failed", "days": 1 }),
        )
        .await,
    );
    let failed = failed_deliveries["deliveries"].as_array().unwrap();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["person_id"], person_id_of(&owner).to_string());
}

#[tokio::test]
async fn owner_online_payment_notifications_honor_preferences_and_suppression() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let mailer = Arc::new(RecordingMailer::default());
    let fake_connect = Arc::new(FakeStripeConnect::new());
    let webhook_secret = b"whsec_test_notifications_111";
    app.state.mailer = mailer.clone();
    app.state.stripe_connect = fake_connect.clone();
    app.state.stripe_connect_return_url = Some("https://books.example.test/settings/payments".into());
    app.state.stripe_connect_webhook = Some(Arc::new(StripeConnectWebhookConfig::new(webhook_secret).unwrap()));

    let owner = app.person("Casey Owner").await;
    let admin = app.person("Taylor Admin").await;
    let (company, _cash_id, _ar_id, _rev_id, contact_id) = setup_invoicing_company(&mut app, &owner).await;
    app.grant(company, &admin, Role::Admin).await;

    // Onboard Stripe Connect account for the company.
    let auth = TestApp::ok(app.run(&owner, company, "stripe_connect.authorize", empty()).await);
    let created_acct_id = auth["stripe_connect_account_id"].as_str().unwrap().to_owned();
    fake_connect.set_charges_enabled(&created_acct_id, true);
    let status = TestApp::ok(app.run(&owner, company, "stripe_connect.status", empty()).await);
    assert_eq!(status["connected"], true);
    TestApp::ok(
        app.run(
            &owner,
            company,
            "stripe_connect.set_payment_methods",
            json!({
                "accepted_payment_methods": ["card", "ach"]
            }),
        )
        .await,
    );

    let (inv_id, _inv_num) =
        create_and_post_invoice(&app, &owner, company, contact_id, 180_000, "2026-01-10", "2026-01-25").await;

    // Admin opts OUT of payment_initiated, keeps payment_failed ON.
    TestApp::ok(
        app.run(
            &admin,
            company,
            "notification_preference.update",
            json!({
                "preferences": [{
                    "notification_type": "payment_initiated",
                    "channel": "email",
                    "enabled": false
                }]
            }),
        )
        .await,
    );

    let sign_and_post = |app: &TestApp, payload: &Value| {
        let body = serde_json::to_vec(payload).unwrap();
        let ts = app.now().timestamp();
        let mut mac = HmacSha256::new_from_slice(webhook_secret).unwrap();
        mac.update(format!("{ts}.").as_bytes());
        mac.update(&body);
        let sig = format!("t={ts},v1={}", hex::encode(mac.finalize().into_bytes()));
        let req = Request::builder()
            .method("POST")
            .uri(STRIPE_CONNECT_WEBHOOK_PATH)
            .header("content-type", "application/json")
            .header("stripe-signature", sig)
            .body(Body::from(body))
            .unwrap();
        let r = router(app.state.clone());
        async move {
            let resp = r.oneshot(req).await.unwrap();
            let st = resp.status();
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            (st, serde_json::from_slice::<Value>(&bytes).unwrap())
        }
    };

    fake_connect.set_payment_intent(
        &created_acct_id,
        StripePaymentIntent {
            id: "pi_notif_ach_1".into(),
            amount_cents: Cents(180_000),
            payment_method_types: vec!["us_bank_account".into()],
            charge_payment_method_type: Some("us_bank_account".into()),
            balance_transaction: None,
            balance_transaction_id: None,
        },
    );

    // 1. ACH initiated -> customer gets PaymentInitiated; ONLY owner gets OwnerPaymentNotification.
    let init_event = json!({
        "id": "evt_notif_ach_init",
        "type": "checkout.session.completed",
        "account": created_acct_id,
        "data": {
            "object": {
                "id": "cs_notif_ach_1",
                "payment_intent": "pi_notif_ach_1",
                "amount_total": 180_000,
                "payment_status": "unpaid",
                "currency": "usd",
                "metadata": {
                    "invoice_id": inv_id.to_string(),
                    "company_id": company.to_string(),
                }
            }
        }
    });
    let (st, _) = sign_and_post(&app, &init_event).await;
    assert_eq!(st, StatusCode::OK);

    let init_emails = mailer.sent();
    assert_eq!(init_emails.len(), 2);
    assert_eq!(init_emails[0].kind, EmailKind::PaymentInitiated);
    assert_eq!(init_emails[1].kind, EmailKind::OwnerPaymentNotification);
    assert_eq!(init_emails[1].to.len(), 1, "only owner (admin opted out)");

    let init_deliveries = TestApp::ok(
        app.run(
            &owner,
            company,
            "notification_delivery.list",
            json!({ "notification_type": "payment_initiated" }),
        )
        .await,
    );
    let init_rows = init_deliveries["deliveries"].as_array().unwrap();
    assert_eq!(init_rows.len(), 2);
    assert!(
        init_rows
            .iter()
            .any(|r| r["person_id"] == person_id_of(&owner).to_string() && r["outcome"] == "sent")
    );
    assert!(init_rows.iter().any(|r| {
        r["person_id"] == person_id_of(&admin).to_string()
            && r["outcome"] == "skipped"
            && r["reason"] == "preference_off"
    }));
    mailer.clear();

    // 2. Suppress owner's email before ACH fails -> ONLY admin gets OwnerPaymentNotification for payment_failed!
    {
        let mut tx = app.store.begin_unscoped().await.unwrap();
        let p = access::get_person(&mut tx, person_id_of(&owner))
            .await
            .unwrap()
            .unwrap();
        mail_store::upsert_suppression(
            &mut tx,
            &p.email,
            SuppressionReason::Complaint,
            None,
            None,
            Some("abuse"),
            Some("ses-complaint-1"),
            app.now(),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    let fail_event = json!({
        "id": "evt_notif_ach_fail",
        "type": "checkout.session.async_payment_failed",
        "account": created_acct_id,
        "data": {
            "object": {
                "id": "cs_notif_ach_1",
                "payment_intent": "pi_notif_ach_1",
                "amount_total": 180_000,
                "payment_status": "unpaid",
                "currency": "usd",
                "metadata": {
                    "invoice_id": inv_id.to_string(),
                    "company_id": company.to_string(),
                }
            }
        }
    });
    let (st, _) = sign_and_post(&app, &fail_event).await;
    assert_eq!(st, StatusCode::OK);

    let fail_emails = mailer.sent();
    assert_eq!(fail_emails.len(), 2);
    assert_eq!(fail_emails[0].kind, EmailKind::PaymentFailed);
    assert_eq!(fail_emails[1].kind, EmailKind::OwnerPaymentNotification);
    assert_eq!(fail_emails[1].to.len(), 1, "only admin (owner suppressed)");

    let fail_deliveries = TestApp::ok(
        app.run(
            &owner,
            company,
            "notification_delivery.list",
            json!({ "notification_type": "payment_failed" }),
        )
        .await,
    );
    let fail_rows = fail_deliveries["deliveries"].as_array().unwrap();
    assert_eq!(fail_rows.len(), 2);
    assert!(fail_rows.iter().any(|r| {
        r["person_id"] == person_id_of(&owner).to_string()
            && r["outcome"] == "skipped"
            && r["reason"] == "recipient_suppressed"
    }));
    assert!(
        fail_rows
            .iter()
            .any(|r| r["person_id"] == person_id_of(&admin).to_string() && r["outcome"] == "sent")
    );
}

#[tokio::test]
async fn push_tokens_register_validate_transfer_and_remove() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let alice = app.person("Alice Owner").await;
    let bob = app.person("Bob Accountant").await;
    let company = app.company(&alice).await;
    app.grant(company, &bob, Role::Accountant).await;
    let (agent, _) = app.agent(company, &alice, &[Permission::Read, Permission::Post]).await;

    // Agent keys are refused on all push_token commands.
    assert_eq!(
        code(app.run(&agent, company, "push_token.list", empty()).await),
        "person_only"
    );
    assert_eq!(
        code(
            app.run(
                &agent,
                company,
                "push_token.register",
                json!({ "token": "ExponentPushToken[agent_denied]" })
            )
            .await
        ),
        "person_only"
    );
    assert_eq!(
        code(
            app.run(
                &agent,
                company,
                "push_token.remove",
                json!({ "token": "ExponentPushToken[agent_denied]" })
            )
            .await
        ),
        "person_only"
    );

    // Invalid Expo push token formats are rejected.
    for bad in [
        "",
        "   ",
        "fcm-raw-token",
        "ExponentPushToken[]",
        "ExpoPushToken[bad space]",
    ] {
        assert_eq!(
            code(
                app.run(&alice, company, "push_token.register", json!({ "token": bad }))
                    .await
            ),
            "invalid_input",
            "expected invalid_input for {bad:?}"
        );
    }

    // Alice registers a device token.
    let reg = TestApp::ok(
        app.run(
            &alice,
            company,
            "push_token.register",
            json!({
                "token": "ExponentPushToken[alice_phone_1]",
                "platform": "ios",
                "device_name": "Work iPhone"
            }),
        )
        .await,
    );
    let token_id = Uuid::parse_str(reg["push_token"]["id"].as_str().unwrap()).unwrap();
    assert_eq!(reg["push_token"]["platform"], "ios");
    assert_eq!(reg["push_token"]["device_name"], "Work iPhone");

    // Bob cannot see or delete Alice's token.
    let bob_list = TestApp::ok(app.run(&bob, company, "push_token.list", empty()).await);
    assert_eq!(bob_list["push_tokens"].as_array().unwrap().len(), 0);
    assert_eq!(
        code(
            app.run(&bob, company, "push_token.remove", json!({ "id": token_id }))
                .await
        ),
        "not_found"
    );

    // If Bob signs in on the same physical device and registers the same Expo token,
    // ownership transfers from Alice to Bob (matching Rails DevicesController).
    TestApp::ok(
        app.run(
            &bob,
            company,
            "push_token.register",
            json!({ "token": "ExponentPushToken[alice_phone_1]", "platform": "ios" }),
        )
        .await,
    );
    let alice_after = TestApp::ok(app.run(&alice, company, "push_token.list", empty()).await);
    assert_eq!(alice_after["push_tokens"].as_array().unwrap().len(), 0);
    let bob_after = TestApp::ok(app.run(&bob, company, "push_token.list", empty()).await);
    assert_eq!(bob_after["push_tokens"].as_array().unwrap().len(), 1);

    // Bob removes his token.
    let removed = TestApp::ok(
        app.run(
            &bob,
            company,
            "push_token.remove",
            json!({ "token": "ExponentPushToken[alice_phone_1]" }),
        )
        .await,
    );
    assert_eq!(removed["removed"], true);
    let bob_empty = TestApp::ok(app.run(&bob, company, "push_token.list", empty()).await);
    assert_eq!(bob_empty["push_tokens"].as_array().unwrap().len(), 0);
}

/// Ports `spec/services/books/mobile_push_notifications/dispatch_spec.rb`
/// (invoice_paid, invoice_overdue, DeviceNotRegistered stale-token cleanup) plus
/// role permission checks, preference opt-out, and crash-safe queue retries.
#[tokio::test]
async fn mobile_push_invoice_paid_overdue_unregistered_cleanup_and_crash_safe_retries() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let fake_push = Arc::new(RecordingExpoPush::new());
    let mailer = Arc::new(RecordingMailer::default());
    app.state.expo_push = fake_push.clone();
    app.state.mailer = mailer.clone();

    let owner = app.person("Casey Owner").await;
    let accountant = app.person("Alex Accountant").await;
    let viewer = app.person("Morgan Viewer").await;
    let (company, _cash_id, _ar_id, _rev_id, contact_id) = setup_invoicing_company(&mut app, &owner).await;
    app.grant(company, &accountant, Role::Accountant).await;
    app.grant(company, &viewer, Role::Viewer).await;

    // Owner and Viewer register Expo tokens; Accountant has NO registered device yet.
    TestApp::ok(
        app.run(
            &owner,
            company,
            "push_token.register",
            json!({ "token": "ExponentPushToken[owner_dev_1]", "platform": "ios" }),
        )
        .await,
    );
    TestApp::ok(
        app.run(
            &viewer,
            company,
            "push_token.register",
            json!({ "token": "ExponentPushToken[viewer_dev_1]", "platform": "android" }),
        )
        .await,
    );

    // 1. Invoice paid push: partial payment sends nothing; final payment sends "Invoice paid"
    //    to Control-permission members with tokens (Owner), skips Accountant (no_registered_device),
    //    and never notifies Viewer.
    let (inv1_id, _) =
        create_and_post_invoice(&app, &owner, company, contact_id, 125_000, "2026-01-05", "2026-01-20").await;

    // Partial payment ($500 of $1,250) -> balance not zero -> no push!
    TestApp::ok(
        app.run(
            &owner,
            company,
            "payment.apply",
            json!({
                "applications": [{ "invoice_id": inv1_id, "amount_cents": 50_000 }],
                "method": "check"
            }),
        )
        .await,
    );
    assert_eq!(fake_push.count(), 0);

    // Preview of paying the remaining $750 -> MUST NOT send push!
    TestApp::ok(
        app.preview(
            &owner,
            company,
            "payment.apply",
            json!({
                "applications": [{ "invoice_id": inv1_id, "amount_cents": 75_000 }],
                "method": "check"
            }),
        )
        .await,
    );
    assert_eq!(fake_push.count(), 0, "preview must never send push");

    // Commit final $750 payment -> invoice balance hits 0 -> push sent!
    TestApp::ok(
        app.run(
            &owner,
            company,
            "payment.apply",
            json!({
                "applications": [{ "invoice_id": inv1_id, "amount_cents": 75_000 }],
                "method": "check"
            }),
        )
        .await,
    );

    let sent_pushes = fake_push.sent();
    assert_eq!(sent_pushes.len(), 1);
    assert_eq!(sent_pushes[0].to, "ExponentPushToken[owner_dev_1]");
    assert_eq!(sent_pushes[0].title, "Invoice paid");
    assert_eq!(sent_pushes[0].body, "$1,250.00 paid by Northwind Builders.");
    assert_eq!(sent_pushes[0].sound, "default");
    assert_eq!(sent_pushes[0].channel_id, "payments");
    assert_eq!(sent_pushes[0].data["path"], format!("/invoices/{inv1_id}"));
    assert_eq!(sent_pushes[0].data["invoice_id"], inv1_id.to_string());
    assert_eq!(sent_pushes[0].data["notification_type"], "invoice_paid");

    let paid_deliveries = TestApp::ok(
        app.run(
            &owner,
            company,
            "notification_delivery.list",
            json!({ "notification_type": "invoice_paid", "channel": "push" }),
        )
        .await,
    );
    let paid_rows = paid_deliveries["deliveries"].as_array().unwrap();
    assert_eq!(paid_rows.len(), 2, "owner sent + accountant skipped (viewer excluded)");
    assert!(paid_rows.iter().any(|r| {
        r["person_id"] == person_id_of(&owner).to_string()
            && r["outcome"] == "sent"
            && r["metadata"]["device_count"] == 1
    }));
    assert!(paid_rows.iter().any(|r| {
        r["person_id"] == person_id_of(&accountant).to_string()
            && r["outcome"] == "skipped"
            && r["reason"] == "no_registered_device"
    }));
    fake_push.clear();

    // 2. Invoice overdue push + DeviceNotRegistered stale token cleanup (ported from dispatch_spec.rb).
    //    Accountant registers a token, then turns off invoice_overdue push; Owner keeps it on.
    TestApp::ok(
        app.run(
            &accountant,
            company,
            "push_token.register",
            json!({ "token": "ExponentPushToken[acct_dev_1]", "platform": "ios" }),
        )
        .await,
    );
    TestApp::ok(
        app.run(
            &accountant,
            company,
            "notification_preference.update",
            json!({
                "preferences": [{
                    "notification_type": "invoice_overdue",
                    "channel": "push",
                    "enabled": false
                }]
            }),
        )
        .await,
    );

    // Create default reminder policy with one pre-due step (offset -3) and one overdue step (offset +5).
    TestApp::ok(
        app.run(
            &owner,
            company,
            "reminder_policy.create",
            json!({
                "name": "Standard reminders",
                "is_default": true,
                "active": true,
                "steps": [
                    {
                        "position": 1,
                        "offset_days": -3,
                        "severity": "friendly",
                        "subject_template": "Upcoming invoice {{ invoice_number }}"
                    },
                    {
                        "position": 2,
                        "offset_days": 5,
                        "severity": "urgent",
                        "subject_template": "Overdue invoice {{ invoice_number }}"
                    }
                ]
            }),
        )
        .await,
    );

    let (inv2_id, _) =
        create_and_post_invoice(&app, &owner, company, contact_id, 85_000, "2026-01-01", "2026-01-10").await;

    // On 2026-01-08 (due - 2): only the offset_days = -3 step is due -> email sent, NO overdue push!
    app.set_now(Utc.with_ymd_and_hms(2026, 1, 8, 12, 0, 0).unwrap());
    TestApp::ok(app.run(&owner, company, "reminder.process_due", empty()).await);
    assert_eq!(
        fake_push.count(),
        0,
        "non-positive offset_days reminder must not trigger invoice_overdue push"
    );

    // On 2026-01-16 (due + 6): offset_days = 5 step is due!
    // Script Expo to return DeviceNotRegistered for owner's token!
    app.set_now(Utc.with_ymd_and_hms(2026, 1, 16, 12, 0, 0).unwrap());
    fake_push.respond_next_tickets(vec![ExpoPushTicket {
        status: "error".into(),
        id: None,
        message: Some("not registered".into()),
        details: Some(ExpoPushTicketDetails {
            error: Some("DeviceNotRegistered".into()),
        }),
    }]);
    TestApp::ok(app.run(&owner, company, "reminder.process_due", empty()).await);

    let overdue_pushes = fake_push.sent();
    assert_eq!(overdue_pushes.len(), 1);
    assert_eq!(overdue_pushes[0].title, "Invoice overdue");
    assert_eq!(overdue_pushes[0].body, "Northwind Builders is overdue for $850.00.");
    assert_eq!(overdue_pushes[0].data["path"], format!("/invoices/{inv2_id}"));

    // Owner's stale Expo token was automatically cleared!
    let owner_tokens = TestApp::ok(app.run(&owner, company, "push_token.list", empty()).await);
    assert_eq!(
        owner_tokens["push_tokens"].as_array().unwrap().len(),
        0,
        "DeviceNotRegistered token must be cleared"
    );

    // Delivery log shows failed (DeviceNotRegistered) for owner and skipped (preference_off) for accountant.
    let overdue_deliveries = TestApp::ok(
        app.run(
            &owner,
            company,
            "notification_delivery.list",
            json!({ "notification_type": "invoice_overdue", "channel": "push" }),
        )
        .await,
    );
    let overdue_rows = overdue_deliveries["deliveries"].as_array().unwrap();
    assert!(overdue_rows.iter().any(|r| {
        r["person_id"] == person_id_of(&owner).to_string()
            && r["outcome"] == "failed"
            && r["reason"] == "DeviceNotRegistered"
    }));
    assert!(overdue_rows.iter().any(|r| {
        r["person_id"] == person_id_of(&accountant).to_string()
            && r["outcome"] == "skipped"
            && r["reason"] == "preference_off"
    }));
    fake_push.clear();

    // 3. Crash-safe push queue retries (429 Retryable -> backoff -> retry succeeds; crashed 'sending' never double-sent).
    TestApp::ok(
        app.run(
            &owner,
            company,
            "push_token.register",
            json!({ "token": "ExponentPushToken[owner_dev_2]", "platform": "ios" }),
        )
        .await,
    );
    // Turn off accountant's invoice_paid push so only owner is queued for this test.
    TestApp::ok(
        app.run(
            &accountant,
            company,
            "notification_preference.update",
            json!({
                "preferences": [{
                    "notification_type": "invoice_paid",
                    "channel": "push",
                    "enabled": false
                }]
            }),
        )
        .await,
    );

    let (inv3_id, _) =
        create_and_post_invoice(&app, &owner, company, contact_id, 42_000, "2026-01-16", "2026-01-30").await;

    // First delivery hits HTTP 429 with Retry-After: 60 -> stays pending with backoff!
    fake_push.fail_next_error(ExpoPushError::Retryable {
        status: Some(429),
        message: "rate limited".into(),
        retry_after_secs: Some(60),
    });
    TestApp::ok(
        app.run(
            &owner,
            company,
            "payment.apply",
            json!({
                "applications": [{ "invoice_id": inv3_id, "amount_cents": 42_000 }],
                "method": "wire"
            }),
        )
        .await,
    );
    assert_eq!(fake_push.count(), 0);

    // Before backoff expires (t + 30s): process_push_queue examines 0 rows.
    app.set_now(app.now() + Duration::seconds(30));
    let early = TestApp::ok(
        app.run(&owner, company, "notification_delivery.process_push_queue", empty())
            .await,
    );
    assert_eq!(early["examined"], 0);
    assert_eq!(fake_push.count(), 0);

    // After backoff expires (t + 65s): retry succeeds and records sent!
    app.set_now(app.now() + Duration::seconds(35));
    let retried = TestApp::ok(
        app.run(&owner, company, "notification_delivery.process_push_queue", empty())
            .await,
    );
    assert_eq!(retried["examined"], 1);
    assert_eq!(retried["sent"], 1);
    assert_eq!(fake_push.count(), 1);
    assert_eq!(fake_push.sent()[0].body, "$420.00 paid by Northwind Builders.");
    fake_push.clear();

    // Crash safety: a row left in 'sending' after a crash is not resent while
    // its lease runs, is claimed again once the lease expires, and is failed
    // (never sent) when a reclaim would go past max_attempts.
    let enqueue_crashed = |max_attempts: Option<i32>| {
        let store = app.store.clone();
        let now = app.now();
        let person = person_id_of(&owner);
        async move {
            let mut tx = store.begin(company).await.unwrap();
            let row = store_notif::enqueue_push(
                &mut tx,
                company,
                store_notif::QueuedPushEntry {
                    person_id: person,
                    notification_type: visibooks_domain::notification::NotificationType::InvoicePaid,
                    title: "Invoice paid",
                    body: "$100.00 paid by Northwind Builders.",
                    data: &json!({ "path": format!("/invoices/{inv3_id}") }),
                    metadata: &json!({ "invoice_id": inv3_id }),
                    related_record_type: Some("invoice"),
                    related_record_id: Some(inv3_id),
                    max_attempts,
                },
                now,
            )
            .await
            .unwrap();
            // Claiming moves it to 'sending' and commits — simulating a crash before final commit.
            let claimed = store_notif::claim_push_for_sending(&mut tx, row.id, now)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(claimed.attempts, 1);
            tx.commit().await.unwrap();
            row.id
        }
    };
    let crashed_push_id = enqueue_crashed(None).await;

    let worker_report = push_outbox::process_due_push_outbox(&app.state, app.now(), 50)
        .await
        .unwrap();
    assert_eq!(worker_report.examined, 0);
    assert_eq!(
        fake_push.count(),
        0,
        "in-flight row must not be resent while its lease runs"
    );

    let direct_outcome =
        push_outbox::deliver_push_row(&app.store, &app.state.expo_push, company, crashed_push_id, app.now())
            .await
            .unwrap();
    assert_eq!(direct_outcome, PushDeliveryOutcome::AlreadyHandled);

    let crash_time = app.now();
    app.set_now(crash_time + chrono::Duration::seconds(store_notif::PUSH_SENDING_LEASE_SECS + 1));
    let reclaimed = push_outbox::process_due_push_outbox(&app.state, app.now(), 50)
        .await
        .unwrap();
    assert_eq!(reclaimed.examined, 1);
    assert_eq!(reclaimed.sent, 1);
    assert_eq!(
        fake_push.count(),
        1,
        "a row stuck in 'sending' past its lease is delivered once"
    );
    fake_push.clear();

    let exhausted_push_id = enqueue_crashed(Some(1)).await;
    app.set_now(app.now() + chrono::Duration::seconds(store_notif::PUSH_SENDING_LEASE_SECS + 1));
    let exhausted =
        push_outbox::deliver_push_row(&app.store, &app.state.expo_push, company, exhausted_push_id, app.now())
            .await
            .unwrap();
    assert!(matches!(exhausted, PushDeliveryOutcome::Failed { .. }), "{exhausted:?}");
    assert_eq!(fake_push.count(), 0, "a reclaim past max_attempts is failed, not sent");
}

#[tokio::test]
async fn disabled_expo_push_default_records_failure_without_failing_payment() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    // Keep default DisabledExpoPush on app.state.expo_push (no network!).
    let owner = app.person("Casey Owner").await;
    let (company, _cash_id, _ar_id, _rev_id, contact_id) = setup_invoicing_company(&mut app, &owner).await;

    TestApp::ok(
        app.run(
            &owner,
            company,
            "push_token.register",
            json!({ "token": "ExpoPushToken[disabled_test_1]", "platform": "android" }),
        )
        .await,
    );

    let (inv_id, _) =
        create_and_post_invoice(&app, &owner, company, contact_id, 25_000, "2026-01-12", "2026-01-25").await;

    // Payment still succeeds cleanly even though push transport is disabled by default.
    TestApp::ok(
        app.run(
            &owner,
            company,
            "payment.apply",
            json!({
                "applications": [{ "invoice_id": inv_id, "amount_cents": 25_000 }],
                "method": "ach"
            }),
        )
        .await,
    );

    let deliveries = TestApp::ok(
        app.run(
            &owner,
            company,
            "notification_delivery.list",
            json!({ "notification_type": "invoice_paid", "channel": "push", "outcome": "failed" }),
        )
        .await,
    );
    let rows = deliveries["deliveries"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0]["reason"].as_str().unwrap().contains("not configured"));
}

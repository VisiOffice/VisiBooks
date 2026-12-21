//! Integration tests for Stripe Connect onboarding, settings, webhook
//! deauthorization, per-company payout settlement (resolving SEAM(#77)), and
//! ported `spec/services/books/payment_processors/stripe_connect_spec.rb`
//! cases (issue #77).
//!
//! All test company, customer, and account names are invented. Uses
//! `FakeStripeConnect` and `FakeStripePayouts` in memory (zero network calls).

mod common;

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{Duration, NaiveDate, TimeZone, Utc};
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::permissions::{Permission, Role};
use visibooks_domain::stripe_connect::sign_stripe_webhook;
use visibooks_domain::stripe_payout::{STRIPE_CONNECT_SOURCE, StripeBalanceTransaction, StripePayout};
use visibooks_server::router;
use visibooks_server::stripe_connect::{
    FakeStripeConnect, STRIPE_CONNECT_WEBHOOK_PATH, StripeConnectWebhookConfig,
};
use visibooks_server::stripe_payouts::FakeStripePayouts;
use visibooks_store::accounts::{self, NewAccount};
use visibooks_store::bank_transactions::{self, NewImportedTransaction};
use visibooks_store::clearing as store_clearing;

const TEST_RETURN_URL: &str = "https://books.example.test/settings/payments";

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).unwrap()
}

fn configure_connect(app: &mut TestApp) -> Arc<FakeStripeConnect> {
    let fake = Arc::new(FakeStripeConnect::new());
    app.state.stripe_connect = fake.clone();
    app.state.stripe_connect_return_url = Some(TEST_RETURN_URL.to_owned());
    fake
}

async fn post_webhook(app: &TestApp, sig: Option<&str>, body: &[u8]) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method("POST")
        .uri(STRIPE_CONNECT_WEBHOOK_PATH)
        .header("content-type", "application/json");
    if let Some(s) = sig {
        builder = builder.header("stripe-signature", s);
    }
    let req = builder.body(Body::from(body.to_vec())).unwrap();
    let resp = router(app.state.clone()).oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let val: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, val)
}

#[tokio::test]
async fn onboarding_lifecycle_creates_both_accounts_in_one_step_and_reuses_unfinished_account() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    app.set_now(Utc.with_ymd_and_hms(2026, 8, 10, 14, 30, 0).unwrap());
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    // 1. Disconnected initial status works even before Stripe Connect is configured.
    let initial = TestApp::ok(app.run(&owner, c, "stripe_connect.status", empty()).await);
    assert_eq!(initial["connected"], false);
    assert_eq!(initial["onboarding_pending"], false);
    assert_eq!(initial["available"], false);
    assert_eq!(initial["online_payments_enabled"], false);
    assert_eq!(initial["accepted_payment_methods"], json!(["card"]));
    assert_eq!(initial["stripe_connect_account_id"], Value::Null);
    assert_eq!(initial["onboarded_at"], Value::Null);

    // 2. Authorize refuses when return URL is missing or Stripe Connect is unconfigured.
    assert_eq!(
        code(app.run(&owner, c, "stripe_connect.authorize", empty()).await),
        "stripe_connect_return_url_missing"
    );
    app.state.stripe_connect_return_url = Some(TEST_RETURN_URL.to_owned());
    assert_eq!(
        code(app.run(&owner, c, "stripe_connect.authorize", empty()).await),
        "stripe_connect_not_configured"
    );

    // 3. Configure FakeStripeConnect. Preview does NOT hit Stripe.
    let fake = configure_connect(&mut app);
    let preview = TestApp::ok(app.preview(&owner, c, "stripe_connect.authorize", empty()).await);
    assert_eq!(preview["preview"], true);
    assert_eq!(preview["created_account"], true);
    assert_eq!(preview["return_url"], TEST_RETURN_URL);
    assert!(fake.created_account_ids().is_empty());
    assert!(fake.account_link_calls().is_empty());

    // 4. First authorize creates one Standard account and returns configured Account Link.
    let auth1 = TestApp::ok(app.run(&owner, c, "stripe_connect.authorize", empty()).await);
    let acct_id = auth1["stripe_connect_account_id"].as_str().unwrap().to_owned();
    assert!(acct_id.starts_with("acct_fake_"));
    assert_eq!(auth1["created_account"], true);
    assert_eq!(auth1["return_url"], TEST_RETURN_URL);
    assert!(auth1["url"].as_str().unwrap().contains(&acct_id));
    assert_eq!(fake.created_account_ids(), vec![acct_id.clone()]);
    assert_eq!(fake.account_link_calls().len(), 1);
    assert_eq!(fake.account_link_calls()[0].return_url, TEST_RETURN_URL);
    assert_eq!(fake.account_link_calls()[0].refresh_url, TEST_RETURN_URL);

    // 5. Second authorize while onboarding is unfinished REUSES the existing account ID.
    let auth2 = TestApp::ok(app.run(&owner, c, "stripe_connect.authorize", empty()).await);
    assert_eq!(auth2["stripe_connect_account_id"], acct_id);
    assert_eq!(auth2["created_account"], false);
    assert_eq!(fake.created_account_ids(), vec![acct_id.clone()]);
    assert_eq!(fake.account_link_calls().len(), 2);

    // 6. Status while charges_enabled == false reports onboarding_pending, creates no accounts.
    let pending = TestApp::ok(app.run(&owner, c, "stripe_connect.status", empty()).await);
    assert_eq!(pending["connected"], false);
    assert_eq!(pending["onboarding_pending"], true);
    assert_eq!(pending["available"], false);
    assert_eq!(pending["online_payments_enabled"], false);
    assert_eq!(pending["newly_onboarded"], false);
    assert_eq!(pending["payment_clearing_account_id"], Value::Null);
    assert_eq!(pending["processing_fee_account_id"], Value::Null);
    assert_eq!(fake.retrieve_calls(), vec![acct_id.clone()]);

    // 7. Stripe enables charges -> status marks onboarded, enables online payments,
    //    and creates BOTH Payment Clearing (asset/clearing) and Payment Processing Fees
    //    (expense/other_expense) in one checked step.
    fake.set_charges_enabled(&acct_id, true);
    let onboarded = TestApp::ok(app.run(&owner, c, "stripe_connect.status", empty()).await);
    assert_eq!(onboarded["connected"], true);
    assert_eq!(onboarded["onboarding_pending"], false);
    assert_eq!(onboarded["available"], true);
    assert_eq!(onboarded["online_payments_enabled"], true);
    assert_eq!(onboarded["newly_onboarded"], true);
    assert_eq!(onboarded["stripe_connect_account_id"], acct_id);
    assert_eq!(onboarded["onboarded_at"], "2026-08-10T14:30:00Z");

    let clearing_id = Uuid::parse_str(onboarded["payment_clearing_account_id"].as_str().unwrap()).unwrap();
    let fee_id = Uuid::parse_str(onboarded["processing_fee_account_id"].as_str().unwrap()).unwrap();
    assert_eq!(
        onboarded["created_clearing_account_id"].as_str().unwrap(),
        clearing_id.to_string()
    );
    assert_eq!(
        onboarded["created_fee_account_id"].as_str().unwrap(),
        fee_id.to_string()
    );

    // Verify both accounts exist with expected types, sub_types, and names.
    let clearing_acct = TestApp::ok(app.run(&owner, c, "account.get", json!({ "id": clearing_id })).await);
    assert_eq!(clearing_acct["account"]["name"], "Payment Clearing");
    assert_eq!(clearing_acct["account"]["account_type"], "asset");
    assert_eq!(clearing_acct["account"]["sub_type"], "clearing");
    assert_eq!(clearing_acct["account"]["normal_balance"], "debit");

    let fee_acct = TestApp::ok(app.run(&owner, c, "account.get", json!({ "id": fee_id })).await);
    assert_eq!(fee_acct["account"]["name"], "Payment Processing Fees");
    assert_eq!(fee_acct["account"]["account_type"], "expense");
    assert_eq!(fee_acct["account"]["sub_type"], "other_expense");
    assert_eq!(fee_acct["account"]["normal_balance"], "debit");

    // Verify settings.get reflects all Stripe Connect fields and both accounts.
    let s = TestApp::ok(app.run(&owner, c, "settings.get", empty()).await);
    assert_eq!(s["settings"]["stripe_connect_account_id"], acct_id);
    assert_eq!(s["settings"]["stripe_connect_onboarded_at"], "2026-08-10T14:30:00Z");
    assert_eq!(s["settings"]["online_payments_enabled"], true);
    assert_eq!(s["settings"]["accepted_payment_methods"], json!(["card"]));
    assert_eq!(s["settings"]["payment_clearing_account_id"], clearing_id.to_string());
    assert_eq!(s["settings"]["processing_fee_account_id"], fee_id.to_string());

    // 8. Subsequent status call does NOT hit Stripe again and creates no duplicate accounts.
    let again = TestApp::ok(app.run(&owner, c, "stripe_connect.status", empty()).await);
    assert_eq!(again["connected"], true);
    assert_eq!(again["newly_onboarded"], false);
    assert_eq!(again["created_clearing_account_id"], Value::Null);
    assert_eq!(again["created_fee_account_id"], Value::Null);
    assert_eq!(fake.retrieve_calls().len(), 2);

    let accts = TestApp::ok(app.run(&owner, c, "account.list", empty()).await);
    assert_eq!(accts["accounts"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn onboarding_preserves_preconfigured_accounts_and_rolls_back_atomically_on_failure() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let fake = configure_connect(&mut app);
    let owner = app.person("Owner").await;

    // Company A already configured both accounts -> onboarding reuses them without creating duplicates.
    let ca = app.company(&owner).await;
    let existing_clearing = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                ca,
                "account.create",
                json!({ "number": "1090", "name": "Existing Clearing", "account_type": "asset", "sub_type": "clearing" }),
            )
            .await,
        )["account"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let existing_fee = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                ca,
                "account.create",
                json!({ "number": "6050", "name": "Merchant Fees", "account_type": "expense", "sub_type": "other_expense" }),
            )
            .await,
        )["account"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    TestApp::ok(
        app.run(
            &owner,
            ca,
            "settings.update",
            json!({
                "payment_clearing_account_id": existing_clearing,
                "processing_fee_account_id": existing_fee,
            }),
        )
        .await,
    );

    let auth_a = TestApp::ok(app.run(&owner, ca, "stripe_connect.authorize", empty()).await);
    let acct_a = auth_a["stripe_connect_account_id"].as_str().unwrap();
    fake.set_charges_enabled(acct_a, true);

    let status_a = TestApp::ok(app.run(&owner, ca, "stripe_connect.status", empty()).await);
    assert_eq!(status_a["newly_onboarded"], true);
    assert_eq!(status_a["payment_clearing_account_id"], existing_clearing.to_string());
    assert_eq!(status_a["processing_fee_account_id"], existing_fee.to_string());
    assert_eq!(status_a["created_clearing_account_id"], Value::Null);
    assert_eq!(status_a["created_fee_account_id"], Value::Null);
    let list_a = TestApp::ok(app.run(&owner, ca, "account.list", empty()).await);
    assert_eq!(list_a["accounts"].as_array().unwrap().len(), 2);

    // Company B: fill every expense number (5001..=5999) so fee account creation fails.
    // Neither Payment Clearing nor stripe_connect_onboarded_at may be persisted!
    let cb = app.company(&owner).await;
    {
        let mut tx = app.store.begin(cb).await.unwrap();
        for n in 5000..=5999 {
            let num = n.to_string();
            let name = format!("Filled Expense {n}");
            accounts::create(
                &mut tx,
                cb,
                NewAccount {
                    number: &num,
                    name: &name,
                    account_type: visibooks_domain::account::AccountType::Expense,
                    sub_type: Some(visibooks_domain::account::AccountSubType::OtherExpense),
                    normal_balance: visibooks_domain::account::NormalBalance::Debit,
                    cash_flow_category: None,
                    is_1099_reportable: false,
                    parent_id: None,
                    counterparty_company_id: None,
                    faces_owner: false,
                },
                app.now(),
            )
            .await
            .unwrap();
        }
        tx.commit().await.unwrap();
    }

    let auth_b = TestApp::ok(app.run(&owner, cb, "stripe_connect.authorize", empty()).await);
    let acct_b = auth_b["stripe_connect_account_id"].as_str().unwrap();
    fake.set_charges_enabled(acct_b, true);

    assert_eq!(
        code(app.run(&owner, cb, "stripe_connect.status", empty()).await),
        "payment_account_creation_failed"
    );

    // Entire onboarding transaction rolled back: no Payment Clearing account was created
    // and onboarded_at / online_payments_enabled were NOT persisted.
    let s_b = TestApp::ok(app.run(&owner, cb, "settings.get", empty()).await);
    assert_eq!(s_b["settings"]["stripe_connect_onboarded_at"], Value::Null);
    assert_eq!(s_b["settings"]["online_payments_enabled"], false);
    assert_eq!(s_b["settings"]["payment_clearing_account_id"], Value::Null);
    assert_eq!(s_b["settings"]["processing_fee_account_id"], Value::Null);
    let asset_list = TestApp::ok(
        app.run(&owner, cb, "account.list", json!({ "account_type": "asset" }))
            .await,
    );
    assert!(asset_list["accounts"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn toggle_payment_methods_disconnect_and_permissions() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let fake = configure_connect(&mut app);
    let owner = app.person("Owner").await;
    let admin = app.person("Admin").await;
    let accountant = app.person("Accountant").await;
    let viewer = app.person("Viewer").await;
    let c = app.company(&owner).await;
    app.grant(c, &admin, Role::Admin).await;
    app.grant(c, &accountant, Role::Accountant).await;
    app.grant(c, &viewer, Role::Viewer).await;
    let (agent, _key) = app
        .agent(c, &owner, &[Permission::Read, Permission::Prepare, Permission::Post])
        .await;

    // Agents cannot run any stripe_connect command (all person_only).
    for cmd in [
        "stripe_connect.authorize",
        "stripe_connect.status",
        "stripe_connect.toggle",
        "stripe_connect.disconnect",
    ] {
        assert_eq!(code(app.run(&agent, c, cmd, empty()).await), "person_only", "{cmd}");
    }
    assert_eq!(
        code(
            app.run(
                &agent,
                c,
                "stripe_connect.set_payment_methods",
                json!({ "accepted_payment_methods": ["card"] })
            )
            .await
        ),
        "person_only"
    );

    // Non-admins can check status, but cannot authorize, toggle, set methods, or disconnect.
    TestApp::ok(app.run(&viewer, c, "stripe_connect.status", empty()).await);
    TestApp::ok(app.run(&accountant, c, "stripe_connect.status", empty()).await);
    assert_eq!(
        code(app.run(&accountant, c, "stripe_connect.authorize", empty()).await),
        "forbidden"
    );
    assert_eq!(
        code(app.run(&accountant, c, "stripe_connect.toggle", empty()).await),
        "forbidden"
    );
    assert_eq!(
        code(
            app.run(
                &accountant,
                c,
                "stripe_connect.set_payment_methods",
                json!({ "accepted_payment_methods": ["card", "ach"] })
            )
            .await
        ),
        "forbidden"
    );
    assert_eq!(
        code(app.preview(&accountant, c, "stripe_connect.disconnect", empty()).await),
        "forbidden"
    );

    // Toggle, payment_methods, and disconnect refuse when not connected.
    assert_eq!(
        code(app.run(&admin, c, "stripe_connect.toggle", empty()).await),
        "stripe_connect_not_connected"
    );
    assert_eq!(
        code(
            app.run(
                &admin,
                c,
                "stripe_connect.set_payment_methods",
                json!({ "accepted_payment_methods": ["ach"] })
            )
            .await
        ),
        "stripe_connect_not_connected"
    );
    assert_eq!(
        code(app.preview(&admin, c, "stripe_connect.disconnect", empty()).await),
        "stripe_connect_not_connected"
    );

    // Admin onboards the company.
    let auth = TestApp::ok(app.run(&admin, c, "stripe_connect.authorize", empty()).await);
    let acct_id = auth["stripe_connect_account_id"].as_str().unwrap().to_owned();
    fake.set_charges_enabled(&acct_id, true);
    let status = TestApp::ok(app.run(&accountant, c, "stripe_connect.status", empty()).await);
    let clearing_id = status["payment_clearing_account_id"].as_str().unwrap().to_owned();
    let fee_id = status["processing_fee_account_id"].as_str().unwrap().to_owned();

    // Toggle flips true -> false -> true, supports explicit target, refuses no-op.
    let t1 = TestApp::ok(app.run(&admin, c, "stripe_connect.toggle", empty()).await);
    assert_eq!(t1["online_payments_enabled"], false);
    assert_eq!(t1["available"], false);
    assert_eq!(
        code(app.run(&admin, c, "stripe_connect.toggle", json!({ "enabled": false })).await),
        "no_change"
    );
    let t2 = TestApp::ok(
        app.run(&admin, c, "stripe_connect.toggle", json!({ "enabled": true }))
            .await,
    );
    assert_eq!(t2["online_payments_enabled"], true);
    assert_eq!(t2["available"], true);

    // set_payment_methods validates non-empty subset of card/ach and canonicalizes order.
    assert_eq!(
        code(
            app.run(
                &admin,
                c,
                "stripe_connect.set_payment_methods",
                json!({ "accepted_payment_methods": [] })
            )
            .await
        ),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(
                &admin,
                c,
                "stripe_connect.set_payment_methods",
                json!({ "accepted_payment_methods": ["wire"] })
            )
            .await
        ),
        "invalid_input"
    );
    let pm1 = TestApp::ok(
        app.run(
            &admin,
            c,
            "stripe_connect.set_payment_methods",
            json!({ "accepted_payment_methods": ["ach", "card", "ach"] }),
        )
        .await,
    );
    assert_eq!(pm1["accepted_payment_methods"], json!(["card", "ach"]));
    assert_eq!(
        code(
            app.run(
                &admin,
                c,
                "stripe_connect.set_payment_methods",
                json!({ "accepted_payment_methods": ["card", "ach"] })
            )
            .await
        ),
        "no_change"
    );
    let pm2 = TestApp::ok(
        app.run(
            &admin,
            c,
            "stripe_connect.set_payment_methods",
            json!({ "accepted_payment_methods": ["ach"] }),
        )
        .await,
    );
    assert_eq!(pm2["accepted_payment_methods"], json!(["ach"]));

    // Disconnect requires confirmation; preview does NOT call deauthorize.
    assert_eq!(
        code(app.run(&admin, c, "stripe_connect.disconnect", empty()).await),
        "needs_confirmation"
    );
    let disc_preview = TestApp::ok(app.preview(&admin, c, "stripe_connect.disconnect", empty()).await);
    assert_eq!(disc_preview["connected"], false);
    assert!(fake.deauthorize_calls().is_empty());

    // Confirm disconnect: deauthorizes remotely, clears local Connect settings,
    // preserves clearing & fee accounts, and does NOT delete the customer's Stripe account!
    let disc = TestApp::ok(app.confirm(&admin, c, "stripe_connect.disconnect", empty()).await);
    assert_eq!(disc["connected"], false);
    assert_eq!(disc["online_payments_enabled"], false);
    assert_eq!(disc["previous_account_id"], acct_id);
    assert_eq!(disc["deauthorized_remotely"], true);
    assert_eq!(fake.deauthorize_calls(), vec![acct_id.clone()]);
    assert!(
        fake.account_still_exists(&acct_id),
        "disconnect must never delete the customer's Stripe account"
    );

    let after = TestApp::ok(app.run(&owner, c, "settings.get", empty()).await);
    assert_eq!(after["settings"]["stripe_connect_account_id"], Value::Null);
    assert_eq!(after["settings"]["stripe_connect_onboarded_at"], Value::Null);
    assert_eq!(after["settings"]["online_payments_enabled"], false);
    assert_eq!(after["settings"]["payment_clearing_account_id"], clearing_id);
    assert_eq!(after["settings"]["processing_fee_account_id"], fee_id);

    // Reconnecting after disconnect + remote deauthorize failure still clears cleanly.
    let auth2 = TestApp::ok(app.run(&admin, c, "stripe_connect.authorize", empty()).await);
    let acct2 = auth2["stripe_connect_account_id"].as_str().unwrap().to_owned();
    fake.set_charges_enabled(&acct2, true);
    let status2 = TestApp::ok(app.run(&admin, c, "stripe_connect.status", empty()).await);
    assert_eq!(status2["payment_clearing_account_id"], clearing_id);
    assert_eq!(status2["processing_fee_account_id"], fee_id);
    assert_eq!(status2["created_clearing_account_id"], Value::Null);
    assert_eq!(status2["created_fee_account_id"], Value::Null);

    fake.fail_deauthorize(Some("simulated Stripe outage".into()));
    app.set_now(app.now() + Duration::seconds(1));
    let disc2 = TestApp::ok(app.confirm(&admin, c, "stripe_connect.disconnect", empty()).await);
    assert_eq!(disc2["connected"], false);
    assert_eq!(disc2["deauthorized_remotely"], false);
    let after2 = TestApp::ok(app.run(&owner, c, "settings.get", empty()).await);
    assert_eq!(after2["settings"]["stripe_connect_account_id"], Value::Null);
}

#[tokio::test]
async fn webhook_deauthorized_verifies_hmac_clears_only_matching_company_and_is_idempotent() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    app.set_now(Utc.with_ymd_and_hms(2026, 9, 1, 12, 0, 0).unwrap());
    let fake = configure_connect(&mut app);
    let owner = app.person("Owner").await;
    let c1 = app.company(&owner).await;
    let c2 = app.company(&owner).await;

    // Onboard both companies to distinct Stripe Connect accounts.
    let a1 = TestApp::ok(app.run(&owner, c1, "stripe_connect.authorize", empty()).await)["stripe_connect_account_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let a2 = TestApp::ok(app.run(&owner, c2, "stripe_connect.authorize", empty()).await)["stripe_connect_account_id"]
        .as_str()
        .unwrap()
        .to_owned();
    fake.set_charges_enabled(&a1, true);
    fake.set_charges_enabled(&a2, true);
    let st1 = TestApp::ok(app.run(&owner, c1, "stripe_connect.status", empty()).await);
    TestApp::ok(app.run(&owner, c2, "stripe_connect.status", empty()).await);
    let clearing_1 = st1["payment_clearing_account_id"].as_str().unwrap().to_owned();
    let fee_1 = st1["processing_fee_account_id"].as_str().unwrap().to_owned();

    let payload = json!({
        "id": "evt_fake_deauth_001",
        "type": "account.application.deauthorized",
        "account": a1,
        "data": { "object": { "id": "ca_fake_app" } }
    })
    .to_string();

    // 1. Unconfigured webhook secret -> 503.
    let (status, body) = post_webhook(&app, None, payload.as_bytes()).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"]["code"], "stripe_connect_webhook_not_configured");

    // 2. Configure webhook signing secret + previous rotated secret.
    let primary = b"whsec_fake_primary_key";
    let previous = b"whsec_fake_previous_key";
    app.state.stripe_connect_webhook = Some(Arc::new(
        StripeConnectWebhookConfig::new(primary)
            .unwrap()
            .with_previous(previous)
            .unwrap(),
    ));

    // 3. Reject missing, bad, and stale signatures (400).
    let (status, body) = post_webhook(&app, None, payload.as_bytes()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "missing_stripe_signature");

    let bad_sig = sign_stripe_webhook(b"whsec_wrong_fake", app.now().timestamp(), payload.as_bytes());
    let (status, body) = post_webhook(&app, Some(&bad_sig), payload.as_bytes()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "invalid_stripe_signature");

    let stale_sig = sign_stripe_webhook(
        primary,
        (app.now() - Duration::seconds(400)).timestamp(),
        payload.as_bytes(),
    );
    let (status, body) = post_webhook(&app, Some(&stale_sig), payload.as_bytes()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "stale_stripe_webhook_timestamp");

    // 4. Valid signature with rotated previous secret succeeds and clears ONLY company 1.
    let valid_sig = sign_stripe_webhook(previous, app.now().timestamp(), payload.as_bytes());
    let (status, body) = post_webhook(&app, Some(&valid_sig), payload.as_bytes()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ok"], true);
    assert_eq!(body["duplicate"], false);
    assert_eq!(body["deauthorized_company_id"], c1.to_string());

    let s1 = TestApp::ok(app.run(&owner, c1, "settings.get", empty()).await);
    assert_eq!(s1["settings"]["stripe_connect_account_id"], Value::Null);
    assert_eq!(s1["settings"]["stripe_connect_onboarded_at"], Value::Null);
    assert_eq!(s1["settings"]["online_payments_enabled"], false);
    assert_eq!(s1["settings"]["payment_clearing_account_id"], clearing_1);
    assert_eq!(s1["settings"]["processing_fee_account_id"], fee_1);

    // Company 2 is completely unaffected!
    let s2 = TestApp::ok(app.run(&owner, c2, "settings.get", empty()).await);
    assert_eq!(s2["settings"]["stripe_connect_account_id"], a2);
    assert_eq!(s2["settings"]["online_payments_enabled"], true);

    // Audit event recorded on company 1.
    let evs1 = TestApp::ok(app.run(&owner, c1, "event.list", empty()).await);
    let deauth_events: Vec<&Value> = evs1["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "stripe_connect.deauthorized")
        .collect();
    assert_eq!(deauth_events.len(), 1);
    assert_eq!(deauth_events[0]["payload"]["event_id"], "evt_fake_deauth_001");
    assert_eq!(deauth_events[0]["payload"]["previous_account_id"], a1);

    // 5. Idempotency: replaying the exact same event returns 200 duplicate=true and emits no second event.
    let (status, body) = post_webhook(&app, Some(&valid_sig), payload.as_bytes()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["duplicate"], true);
    let evs1_after = TestApp::ok(app.run(&owner, c1, "event.list", empty()).await);
    let deauth_count = evs1_after["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "stripe_connect.deauthorized")
        .count();
    assert_eq!(deauth_count, 1);

    // 6. A new event ID for an already-disconnected account is also an idempotent 200 OK.
    let payload2 = json!({
        "id": "evt_fake_deauth_002",
        "type": "account.application.deauthorized",
        "account": a1,
    })
    .to_string();
    let sig2 = sign_stripe_webhook(primary, app.now().timestamp(), payload2.as_bytes());
    let (status, body) = post_webhook(&app, Some(&sig2), payload2.as_bytes()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ok"], true);
    assert_eq!(body["duplicate"], false);
    assert_eq!(body["deauthorized_company_id"], Value::Null);
}

/// Ports `spec/services/books/payment_processors/stripe_connect_spec.rb` AND
/// verifies SEAM(#77) resolution (payout settlement uses the company's own
/// onboarded `stripe_connect_account_id` and its auto-created clearing & fee
/// accounts, overriding any fallback, and stops settling after disconnect).
#[tokio::test]
async fn ported_stripe_connect_spec_and_per_company_payout_settlement() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    app.set_now(Utc.with_ymd_and_hms(2026, 7, 10, 12, 0, 0).unwrap());
    let fake_connect = configure_connect(&mut app);
    let fake_payouts = Arc::new(FakeStripePayouts::new());
    app.state.stripe_payouts = fake_payouts.clone();

    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;

    // Onboard Stripe Connect so Payment Clearing and Payment Processing Fees
    // are created automatically and stored on company_settings.
    let auth = TestApp::ok(app.run(&owner, c, "stripe_connect.authorize", empty()).await);
    let acct_id = auth["stripe_connect_account_id"].as_str().unwrap().to_owned();
    fake_connect.set_charges_enabled(&acct_id, true);
    let status = TestApp::ok(app.run(&owner, c, "stripe_connect.status", empty()).await);
    let clearing_id = Uuid::parse_str(status["payment_clearing_account_id"].as_str().unwrap()).unwrap();
    let fee_id = Uuid::parse_str(status["processing_fee_account_id"].as_str().unwrap()).unwrap();

    // Set a DIFFERENT fallback account on FakeStripePayouts to prove the company's
    // own `company_settings.stripe_connect_account_id` takes precedence!
    fake_payouts.set_company_account(c, "acct_fallback_ignored");

    // Set up checking, AR, revenue, customer, and CSV bank feed.
    let bank_id = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                c,
                "account.create",
                json!({ "number": "1020", "name": "Operating Checking", "account_type": "asset", "sub_type": "bank" }),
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
                &owner,
                c,
                "account.create",
                json!({ "number": "1200", "name": "Accounts Receivable", "account_type": "asset", "sub_type": "accounts_receivable" }),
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
                c,
                "account.create",
                json!({ "number": "4000", "name": "Service Revenue", "account_type": "revenue", "sub_type": "income" }),
            )
            .await,
        )["account"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    TestApp::ok(
        app.run(
            &owner,
            c,
            "settings.update",
            json!({ "ar_account_id": ar_id, "default_revenue_account_id": rev_id }),
        )
        .await,
    );

    let customer_id = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                c,
                "contact.create",
                json!({ "name": "Cedar Harbor Foundry", "contact_type": "customer" }),
            )
            .await,
        )["contact"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();

    // Helper to extract { account_id => (debit_cents, credit_cents) } from a posted JE.
    let je_lines_map = |je: &Value| -> HashMap<Uuid, (i64, i64)> {
        let mut map: HashMap<Uuid, (i64, i64)> = HashMap::new();
        for line in je["journal_entry"]["lines"].as_array().unwrap() {
            let id = Uuid::parse_str(line["account_id"].as_str().unwrap()).unwrap();
            let amount = line["amount"].as_i64().unwrap();
            let entry = map.entry(id).or_insert((0, 0));
            match line["side"].as_str().unwrap() {
                "debit" => entry.0 += amount,
                "credit" => entry.1 += amount,
                other => panic!("unexpected side {other}"),
            }
        }
        map
    };

    // ── Spec 1: #post_payment_entry (fee = 0 regression) ─────────────────────
    // Posts Dr Payment Clearing / Cr Accounts Receivable and links the JE even when fee = 0.
    let inv1 = TestApp::ok(
        app.run(
            &owner,
            c,
            "invoice.create",
            json!({
                "contact_id": customer_id,
                "issue_date": "2026-07-01",
                "due_date": "2026-07-31",
                "lines": [{ "description": "Consulting batch 1", "quantity": "1", "unit_price_cents": 250_000 }]
            }),
        )
        .await,
    );
    let inv1_id = Uuid::parse_str(inv1["invoice"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(app.confirm(&owner, c, "invoice.post", json!({ "id": inv1_id })).await);

    let pay_no_fee_rec = TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.record",
            json!({
                "contact_id": customer_id,
                "amount_cents": 250_000,
                "method": "ach",
                "status": "confirmed",
                "received_at": "2026-07-07",
                "receipt_mode": "clearing",
                "fee_cents": 0,
                "processor": "stripe_connect",
                "processor_id": "cs_fake_feeless",
                "external_source": STRIPE_CONNECT_SOURCE,
                "external_id": "pi_fake_feeless",
            }),
        )
        .await,
    );
    let pay_no_fee_id = Uuid::parse_str(pay_no_fee_rec["payment"]["id"].as_str().unwrap()).unwrap();
    let pay_no_fee = TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.apply",
            json!({
                "payment_id": pay_no_fee_id,
                "applications": [{ "invoice_id": inv1_id, "amount_cents": 250_000 }],
            }),
        )
        .await,
    );
    assert_eq!(pay_no_fee["payment"]["gl_status"], "posted");
    let je_no_fee_id = Uuid::parse_str(pay_no_fee["payment"]["journal_entry_id"].as_str().unwrap()).unwrap();
    let je_no_fee = TestApp::ok(app.run(&owner, c, "journal.get", json!({ "id": je_no_fee_id })).await);
    assert_eq!(
        je_lines_map(&je_no_fee),
        HashMap::from([(clearing_id, (250_000, 0)), (ar_id, (0, 250_000))])
    );

    // ── Spec 2: #post_payment_entry (with fee) ───────────────────────────────
    // Puts only net in Payment Clearing, fee in Payment Processing Fees, gross in Cr AR.
    let inv2 = TestApp::ok(
        app.run(
            &owner,
            c,
            "invoice.create",
            json!({
                "contact_id": customer_id,
                "issue_date": "2026-07-01",
                "due_date": "2026-07-31",
                "lines": [{ "description": "Consulting batch 2", "quantity": "1", "unit_price_cents": 100_000 }]
            }),
        )
        .await,
    );
    let inv2_id = Uuid::parse_str(inv2["invoice"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(app.confirm(&owner, c, "invoice.post", json!({ "id": inv2_id })).await);

    let pay_with_fee_rec = TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.record",
            json!({
                "contact_id": customer_id,
                "amount_cents": 100_000,
                "gross_amount_cents": 100_000,
                "fee_cents": 500,
                "fee_account_id": fee_id,
                "fee_description": "Stripe card processing fee",
                "method": "card",
                "status": "confirmed",
                "received_at": "2026-07-07",
                "receipt_mode": "clearing",
                "processor": "stripe_connect",
                "processor_id": "cs_fake_with_fee",
                "external_source": STRIPE_CONNECT_SOURCE,
                "external_id": "pi_fake_with_fee",
            }),
        )
        .await,
    );
    let pay_with_fee_id = Uuid::parse_str(pay_with_fee_rec["payment"]["id"].as_str().unwrap()).unwrap();
    let pay_with_fee = TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.apply",
            json!({
                "payment_id": pay_with_fee_id,
                "applications": [{ "invoice_id": inv2_id, "amount_cents": 100_000 }],
            }),
        )
        .await,
    );
    assert_eq!(pay_with_fee["payment"]["gl_status"], "posted");
    let je_fee_id = Uuid::parse_str(pay_with_fee["payment"]["journal_entry_id"].as_str().unwrap()).unwrap();
    let je_fee = TestApp::ok(app.run(&owner, c, "journal.get", json!({ "id": je_fee_id })).await);
    assert_eq!(
        je_lines_map(&je_fee),
        HashMap::from([
            (clearing_id, (99_500, 0)),
            (fee_id, (500, 0)),
            (ar_id, (0, 100_000)),
        ])
    );

    // ── Spec 3: #handle_async_payment_succeeded + per-company payout settlement ─
    // ACH payment starts pending (no fee yet); on settlement, fee ($6.50) is recorded,
    // payment is confirmed & applied to the invoice, GL posts net to clearing + fee to
    // expense + gross to AR, and the bank payout settles using the company's onboarded
    // Stripe Connect account to the cent!
    let inv = TestApp::ok(
        app.run(
            &owner,
            c,
            "invoice.create",
            json!({
                "contact_id": customer_id,
                "issue_date": "2026-07-01",
                "due_date": "2026-07-31",
                "lines": [{
                    "description": "Quarterly retainer",
                    "quantity": "1",
                    "unit_price_cents": 320_000,
                }]
            }),
        )
        .await,
    );
    let inv_id = Uuid::parse_str(inv["invoice"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(app.confirm(&owner, c, "invoice.post", json!({ "id": inv_id })).await);

    // Pending ACH payment recorded at checkout before settlement fee is known.
    let pending_ach = TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.record",
            json!({
                "contact_id": customer_id,
                "amount_cents": 320_000,
                "method": "ach",
                "status": "pending",
                "received_at": "2026-07-07",
                "receipt_mode": "clearing",
                "processor": "stripe_connect",
                "processor_id": "cs_fake_ach_1",
                "external_source": STRIPE_CONNECT_SOURCE,
                "external_id": "pi_fake_ach_1",
            }),
        )
        .await,
    );
    let ach_pay_id = Uuid::parse_str(pending_ach["payment"]["id"].as_str().unwrap()).unwrap();
    assert_eq!(pending_ach["payment"]["status"], "pending");

    // Async ACH succeeds with settled fee = 650 cents ($6.50) -> net = 319_350 cents.
    TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.update",
            json!({
                "id": ach_pay_id,
                "status": "confirmed",
                "gross_amount_cents": 320_000,
                "fee_cents": 650,
                "fee_account_id": fee_id,
                "fee_description": "Stripe ACH processing fee",
            }),
        )
        .await,
    );
    let posted_ach = TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.apply",
            json!({
                "payment_id": ach_pay_id,
                "applications": [{ "invoice_id": inv_id, "amount_cents": 320_000 }],
            }),
        )
        .await,
    );
    assert_eq!(posted_ach["payment"]["status"], "confirmed");
    assert_eq!(posted_ach["payment"]["fee_cents"], 650);
    assert_eq!(posted_ach["payment"]["gross_amount_cents"], 320_000);
    assert_eq!(posted_ach["payment"]["gl_status"], "posted");

    let ach_je_id = Uuid::parse_str(posted_ach["payment"]["journal_entry_id"].as_str().unwrap()).unwrap();
    let ach_je = TestApp::ok(app.run(&owner, c, "journal.get", json!({ "id": ach_je_id })).await);
    assert_eq!(
        je_lines_map(&ach_je),
        HashMap::from([
            (clearing_id, (319_350, 0)),
            (fee_id, (650, 0)),
            (ar_id, (0, 320_000)),
        ])
    );

    let inv_after = TestApp::ok(app.run(&owner, c, "invoice.get", json!({ "id": inv_id })).await);
    assert_eq!(inv_after["invoice"]["balance_due_cents"], 0);

    // Now seed the bank deposit ($3,193.50) and register the Stripe payout under
    // `acct_id` (the company's onboarded Connect account, NOT `acct_fallback_ignored`).
    let conn = TestApp::ok(
        app.run(
            &owner,
            c,
            "connection.create",
            json!({ "provider": "csv", "account_ids": [bank_id] }),
        )
        .await,
    );
    let connection_id = Uuid::parse_str(conn["connection"]["id"].as_str().unwrap()).unwrap();
    let feed_id = Uuid::parse_str(conn["connection"]["feed_accounts"][0]["id"].as_str().unwrap()).unwrap();

    let deposit_id = {
        let mut tx = app.store.begin(c).await.unwrap();
        let outcome = bank_transactions::insert_imported(
            &mut tx,
            c,
            &NewImportedTransaction {
                connection_id,
                feed_account_id: feed_id,
                external_id: "dep-ach-settled",
                posted_on: d(2026, 7, 9),
                description: Some("STRIPE TRANSFER"),
                amount: Cents(319_350),
                currency: "USD",
                raw_payload: &json!({}),
                memo: None,
                contact_id: None,
                batch_ref: None,
            },
            app.now(),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        outcome.into_transaction().id
    };

    fake_payouts.add_payout(
        &acct_id,
        StripePayout {
            id: "po_fake_ach_1".into(),
            amount_cents: Cents(319_350),
            arrival_date: d(2026, 7, 9),
            currency: "usd".into(),
        },
        vec![
            StripeBalanceTransaction {
                id: "txn_po_1".into(),
                kind: "payout".into(),
                amount_cents: Cents(-319_350),
                fee_cents: Cents::ZERO,
                net_cents: Cents(-319_350),
                payment_intent_id: None,
            },
            StripeBalanceTransaction {
                id: "txn_ach_1".into(),
                kind: "payment".into(),
                amount_cents: Cents(320_000),
                fee_cents: Cents(650),
                net_cents: Cents(319_350),
                payment_intent_id: Some("pi_fake_ach_1".into()),
            },
        ],
    );

    let run_res = TestApp::ok(app.run(&owner, c, "automation.run", empty()).await);
    assert_eq!(run_res["stripe_payout_matched"], 1);
    assert_eq!(run_res["failures"], json!([]));

    let settlements = {
        let mut tx = app.store.begin(c).await.unwrap();
        let rows = store_clearing::list_for_transaction(&mut tx, deposit_id).await.unwrap();
        tx.rollback().await.unwrap();
        rows
    };
    assert_eq!(settlements.len(), 1);
    assert_eq!(settlements[0].payment_id, Some(ach_pay_id));
    assert_eq!(settlements[0].amount_cents, Cents(319_350));

    // After disconnecting (and removing fallback), automation makes zero Stripe payout calls.
    fake_payouts.clear_company_account(c);
    TestApp::ok(app.confirm(&owner, c, "stripe_connect.disconnect", empty()).await);
    let calls_before = fake_payouts.list_payouts_calls();
    let run_after_disc = TestApp::ok(app.run(&owner, c, "automation.run", empty()).await);
    assert_eq!(run_after_disc["stripe_payout_matched"], 0);
    assert_eq!(fake_payouts.list_payouts_calls(), calls_before);
}

//! Integration tests for issue #85: outbound webhooks for books events.
//!
//! Covers endpoint CRUD/permissions/RLS/encrypted secrets, URL & SSRF blocking
//! (create/update + send-time DNS rebinding), event-log-driven dispatch with
//! rollback safety and stable event_id, HMAC-SHA256 + timestamp signing,
//! retries with growing backoff, receiver deduplication, auto-disable at 10
//! consecutive failures, concurrent claim-before-send, manual redelivery,
//! echo guard, the ported Rails `Books::Payments::Webhooks` spec (with invented
//! test data), full books event catalogue coverage, and background worker runs.

mod common;

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;

use base64::Engine as _;
use chrono::{Duration, TimeZone, Utc};
use common::{TestApp, code, empty};
use serde_json::{Value, json};
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::permissions::{Permission, Role};
use visibooks_domain::webhook::{CONSECUTIVE_FAILURE_THRESHOLD, SUPPORTED_WEBHOOK_EVENTS, verify_outbound_webhook};
use visibooks_server::webhook_client::{RecordingWebhookHttpClient, WebhookHttpError, WebhookHttpResponse};
use visibooks_server::webhook_worker::{self, DeliveryAttemptOutcome};

fn attach_fake_http(app: &mut TestApp) -> Arc<RecordingWebhookHttpClient> {
    let client = Arc::new(RecordingWebhookHttpClient::new());
    app.state.webhook_http = client.clone();
    client
}

async fn setup_receivables_accounts(
    app: &TestApp,
    owner: &visibooks_server::Actor,
    company: Uuid,
) -> (Uuid, Uuid, Uuid) {
    let ar = TestApp::ok(
        app.run(
            owner,
            company,
            "account.create",
            json!({
                "name": "Accounts Receivable",
                "account_type": "asset",
                "sub_type": "accounts_receivable",
            }),
        )
        .await,
    );
    let rev = TestApp::ok(
        app.run(
            owner,
            company,
            "account.create",
            json!({
                "name": "Service Revenue",
                "account_type": "revenue",
            }),
        )
        .await,
    );
    let cash = TestApp::ok(
        app.run(
            owner,
            company,
            "account.create",
            json!({
                "name": "Operating Checking",
                "account_type": "asset",
                "sub_type": "bank",
            }),
        )
        .await,
    );
    let ar_id = Uuid::parse_str(ar["account"]["id"].as_str().unwrap()).unwrap();
    let rev_id = Uuid::parse_str(rev["account"]["id"].as_str().unwrap()).unwrap();
    let cash_id = Uuid::parse_str(cash["account"]["id"].as_str().unwrap()).unwrap();

    TestApp::ok(
        app.run(
            owner,
            company,
            "settings.update",
            json!({
                "ar_account_id": ar_id,
                "default_revenue_account_id": rev_id,
            }),
        )
        .await,
    );
    (ar_id, rev_id, cash_id)
}

async fn setup_payables_accounts(app: &TestApp, owner: &visibooks_server::Actor, company: Uuid) -> (Uuid, Uuid, Uuid) {
    let ap = TestApp::ok(
        app.run(
            owner,
            company,
            "account.create",
            json!({
                "name": "Accounts Payable",
                "account_type": "liability",
                "sub_type": "accounts_payable",
            }),
        )
        .await,
    );
    let exp = TestApp::ok(
        app.run(
            owner,
            company,
            "account.create",
            json!({
                "name": "Contract Supplies",
                "account_type": "expense",
            }),
        )
        .await,
    );
    let clearing = TestApp::ok(
        app.run(
            owner,
            company,
            "account.create",
            json!({
                "name": "Payment Clearing",
                "account_type": "asset",
                "sub_type": "clearing",
            }),
        )
        .await,
    );
    let ap_id = Uuid::parse_str(ap["account"]["id"].as_str().unwrap()).unwrap();
    let exp_id = Uuid::parse_str(exp["account"]["id"].as_str().unwrap()).unwrap();
    let clearing_id = Uuid::parse_str(clearing["account"]["id"].as_str().unwrap()).unwrap();

    TestApp::ok(
        app.run(
            owner,
            company,
            "settings.update",
            json!({
                "ap_account_id": ap_id,
                "payment_clearing_account_id": clearing_id,
            }),
        )
        .await,
    );
    (ap_id, exp_id, clearing_id)
}

// ── 1. Endpoint lifecycle, permissions, RLS, secret encryption ────────────────

#[tokio::test]
async fn endpoint_lifecycle_permissions_rls_and_secret_encryption() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let http = attach_fake_http(&mut app);

    let owner = app.person("Owner").await;
    let admin = app.person("Admin").await;
    let accountant = app.person("Accountant").await;
    let viewer = app.person("Viewer").await;
    let stranger = app.person("Stranger").await;

    let c1 = app.company(&owner).await;
    let c2 = app.company(&owner).await;
    app.grant(c1, &admin, Role::Admin).await;
    app.grant(c1, &accountant, Role::Accountant).await;
    app.grant(c1, &viewer, Role::Viewer).await;
    let (agent, _) = app
        .agent(c1, &owner, &[Permission::Read, Permission::Prepare, Permission::Post])
        .await;

    // Permission checks: admin required; agents, accountants, viewers refused; stranger -> not_found.
    let create_input = json!({
        "url": "https://hooks.example.test/books",
        "events": ["books.contact.created", "books.payment.applied"],
        "description": "Primary receiver",
    });
    assert_eq!(
        code(
            app.run(&stranger, c1, "webhook_endpoint.create", create_input.clone())
                .await
        ),
        "not_found"
    );
    assert_eq!(
        code(
            app.run(&viewer, c1, "webhook_endpoint.create", create_input.clone())
                .await
        ),
        "forbidden"
    );
    assert_eq!(
        code(
            app.run(&accountant, c1, "webhook_endpoint.create", create_input.clone())
                .await
        ),
        "forbidden"
    );
    assert_eq!(
        code(
            app.run(&agent, c1, "webhook_endpoint.create", create_input.clone())
                .await
        ),
        "person_only"
    );
    assert_eq!(
        code(app.run(&viewer, c1, "webhook_endpoint.list", empty()).await),
        "forbidden"
    );
    assert_eq!(
        code(app.run(&accountant, c1, "webhook_endpoint.list", empty()).await),
        "forbidden"
    );
    assert_eq!(
        code(app.run(&agent, c1, "webhook_endpoint.list", empty()).await),
        "forbidden"
    );

    // Admin creates endpoint; secret is returned once (64 lowercase hex chars).
    let created = TestApp::ok(app.run(&admin, c1, "webhook_endpoint.create", create_input).await);
    let ep_id = Uuid::parse_str(created["webhook_endpoint"]["id"].as_str().unwrap()).unwrap();
    let secret = created["secret"]
        .as_str()
        .expect("secret returned on create")
        .to_owned();
    assert_eq!(secret.len(), 64);
    assert!(secret.chars().all(|c| c.is_ascii_hexdigit()));
    assert_eq!(created["webhook_endpoint"]["status"], "active");
    assert_eq!(created["webhook_endpoint"]["consecutive_failures"], 0);

    // Raw secret is NOT stored in plaintext in Postgres.
    let mut tx = app.store.begin(c1).await.unwrap();
    let ciphertext: Vec<u8> = sqlx::query("SELECT secret_ciphertext FROM webhook_endpoints WHERE id = $1")
        .bind(ep_id)
        .fetch_one(&mut *tx)
        .await
        .unwrap()
        .get("secret_ciphertext");
    tx.rollback().await.unwrap();
    assert!(!ciphertext.windows(secret.len()).any(|w| w == secret.as_bytes()));

    // Get and list NEVER return the secret.
    let fetched = TestApp::ok(
        app.run(&admin, c1, "webhook_endpoint.get", json!({ "id": ep_id }))
            .await,
    );
    assert!(fetched.get("secret").is_none());
    assert!(fetched["webhook_endpoint"].get("secret").is_none());

    let listed = TestApp::ok(app.run(&admin, c1, "webhook_endpoint.list", empty()).await);
    assert_eq!(listed["webhook_endpoints"].as_array().unwrap().len(), 1);
    assert!(listed["webhook_endpoints"][0].get("secret").is_none());

    // Event log must NOT contain the raw secret.
    let evs = TestApp::ok(app.run(&admin, c1, "event.list", json!({ "limit": 5 })).await);
    let ev_text = serde_json::to_string(&evs).unwrap();
    assert!(!ev_text.contains(&secret));

    // RLS isolation: c2 cannot see or access c1's endpoint.
    let listed_c2 = TestApp::ok(app.run(&owner, c2, "webhook_endpoint.list", empty()).await);
    assert_eq!(listed_c2["webhook_endpoints"].as_array().unwrap().len(), 0);
    assert_eq!(
        code(
            app.run(&owner, c2, "webhook_endpoint.get", json!({ "id": ep_id }))
                .await
        ),
        "not_found"
    );

    // Update: no-op refused; real change succeeds.
    assert_eq!(
        code(
            app.run(
                &admin,
                c1,
                "webhook_endpoint.update",
                json!({ "id": ep_id, "description": "Primary receiver" })
            )
            .await
        ),
        "no_change"
    );
    let updated = TestApp::ok(
        app.run(
            &admin,
            c1,
            "webhook_endpoint.update",
            json!({
                "id": ep_id,
                "url": "https://hooks.example.test/v2",
                "description": null,
                "owner_source": "partner_ops",
            }),
        )
        .await,
    );
    assert_eq!(updated["webhook_endpoint"]["url"], "https://hooks.example.test/v2");
    assert!(updated["webhook_endpoint"]["description"].is_null());
    assert_eq!(updated["webhook_endpoint"]["owner_source"], "partner_ops");

    // Pause and resume.
    let paused = TestApp::ok(
        app.run(&admin, c1, "webhook_endpoint.pause", json!({ "id": ep_id }))
            .await,
    );
    assert_eq!(paused["webhook_endpoint"]["status"], "paused");
    assert_eq!(
        code(
            app.run(&admin, c1, "webhook_endpoint.pause", json!({ "id": ep_id }))
                .await
        ),
        "no_change"
    );

    let resumed = TestApp::ok(
        app.run(&admin, c1, "webhook_endpoint.resume", json!({ "id": ep_id }))
            .await,
    );
    assert_eq!(resumed["webhook_endpoint"]["status"], "active");
    assert_eq!(
        code(
            app.run(&admin, c1, "webhook_endpoint.resume", json!({ "id": ep_id }))
                .await
        ),
        "no_change"
    );

    // Rotate secret: returns new secret once and signs subsequent deliveries with the new secret.
    let rotated = TestApp::ok(
        app.run(&admin, c1, "webhook_endpoint.rotate_secret", json!({ "id": ep_id }))
            .await,
    );
    let new_secret = rotated["secret"].as_str().expect("new secret returned").to_owned();
    assert_eq!(new_secret.len(), 64);
    assert_ne!(new_secret, secret);

    TestApp::ok(
        app.run(
            &admin,
            c1,
            "contact.create",
            json!({ "name": "Northwind LLC", "contact_type": "customer" }),
        )
        .await,
    );
    TestApp::ok(app.run(&admin, c1, "webhook_delivery.dispatch", empty()).await);

    let sent = http.requests();
    assert_eq!(sent.len(), 1);
    assert!(verify_outbound_webhook(
        new_secret.as_bytes(),
        sent[0].timestamp,
        &sent[0].signature,
        sent[0].body.as_bytes()
    ));
    assert!(!verify_outbound_webhook(
        secret.as_bytes(),
        sent[0].timestamp,
        &sent[0].signature,
        sent[0].body.as_bytes()
    ));

    // Delete requires confirmation.
    assert_eq!(
        code(
            app.run(&admin, c1, "webhook_endpoint.delete", json!({ "id": ep_id }))
                .await
        ),
        "needs_confirmation"
    );
    let deleted = TestApp::ok(
        app.confirm(&admin, c1, "webhook_endpoint.delete", json!({ "id": ep_id }))
            .await,
    );
    assert_eq!(deleted["deleted"], true);
    assert_eq!(
        code(
            app.run(&admin, c1, "webhook_endpoint.get", json!({ "id": ep_id }))
                .await
        ),
        "not_found"
    );
}

// ── 2. URL validation & SSRF protection (create, update, AND send-time DNS) ──

#[tokio::test]
async fn url_validation_and_ssrf_blocked_at_create_update_and_send() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let http = attach_fake_http(&mut app);
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    // HTTP refused by default.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "webhook_endpoint.create",
                json!({ "url": "http://hooks.example.test/books", "events": ["books.contact.created"] })
            )
            .await
        ),
        "webhook_url_https_required"
    );

    // Private, loopback, link-local, CGNAT, and localhost URLs refused at create.
    for bad_url in [
        "https://localhost/hook",
        "https://sub.localhost/hook",
        "https://127.0.0.1/hook",
        "https://10.0.0.5/hook",
        "https://172.16.0.1/hook",
        "https://192.168.1.20/hook",
        "https://169.254.169.254/latest/meta-data/",
        "https://100.64.0.1/hook",
        "https://[::1]/hook",
        "https://[::ffff:127.0.0.1]/hook",
        "https://[::ffff:169.254.169.254]/hook",
    ] {
        assert_eq!(
            code(
                app.run(
                    &owner,
                    c,
                    "webhook_endpoint.create",
                    json!({ "url": bad_url, "events": ["books.contact.created"] })
                )
                .await
            ),
            "webhook_url_forbidden",
            "expected {bad_url} to be refused"
        );
    }

    // Empty and unsupported event lists refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "webhook_endpoint.create",
                json!({ "url": "https://hooks.example.test/books", "events": [] })
            )
            .await
        ),
        "empty_webhook_events"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "webhook_endpoint.create",
                json!({ "url": "https://hooks.example.test/books", "events": ["books.not_real"] })
            )
            .await
        ),
        "unsupported_webhook_events"
    );

    // Create-time DNS SSRF: hostname resolving to link-local / private IP is refused.
    http.set_dns(
        "private.example.test",
        Ok(vec![IpAddr::V4(Ipv4Addr::new(10, 20, 30, 40))]),
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "webhook_endpoint.create",
                json!({ "url": "https://private.example.test/hook", "events": ["books.contact.created"] })
            )
            .await
        ),
        "webhook_url_forbidden"
    );

    // Send-time DNS rebinding SSRF: resolves publicly at create, then rebinds to
    // cloud metadata 169.254.169.254 before delivery -> blocked with 0 sends!
    http.set_dns(
        "rebind.example.test",
        Ok(vec![IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))]),
    );
    let ep = TestApp::ok(
        app.run(
            &owner,
            c,
            "webhook_endpoint.create",
            json!({ "url": "https://rebind.example.test/hook", "events": ["books.contact.created"] }),
        )
        .await,
    );
    let ep_id = Uuid::parse_str(ep["webhook_endpoint"]["id"].as_str().unwrap()).unwrap();

    // Update also refuses SSRF targets.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "webhook_endpoint.update",
                json!({ "id": ep_id, "url": "https://127.0.0.1/evil" })
            )
            .await
        ),
        "webhook_url_forbidden"
    );

    // Trigger an event, then flip DNS to link-local metadata IP before send!
    TestApp::ok(
        app.run(
            &owner,
            c,
            "contact.create",
            json!({ "name": "Cedar Ridge Co", "contact_type": "customer" }),
        )
        .await,
    );
    http.set_dns(
        "rebind.example.test",
        Ok(vec![IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254))]),
    );

    let report = TestApp::ok(app.run(&owner, c, "webhook_delivery.dispatch", empty()).await);
    assert_eq!(report["deliveries_enqueued"], 1);
    assert_eq!(report["retried"], 1);
    assert_eq!(http.requests().len(), 0, "SSRF-blocked send must not dispatch HTTP");

    let list = TestApp::ok(
        app.run(
            &owner,
            c,
            "webhook_delivery.list",
            json!({ "webhook_endpoint_id": ep_id }),
        )
        .await,
    );
    let err_msg = list["deliveries"][0]["error_message"].as_str().unwrap();
    assert!(err_msg.contains("SSRF blocked"), "unexpected error: {err_msg}");
}

// ── 3. Event-log-driven dispatch, rollback safety, stable event_id, signing ──

#[tokio::test]
async fn event_log_dispatch_rollback_safety_and_shared_stable_event_id() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let http = attach_fake_http(&mut app);
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    // Historical contact created BEFORE any webhook endpoint exists.
    TestApp::ok(
        app.run(
            &owner,
            c,
            "contact.create",
            json!({ "name": "Historical Co", "contact_type": "customer" }),
        )
        .await,
    );

    let ep1 = TestApp::ok(
        app.run(
            &owner,
            c,
            "webhook_endpoint.create",
            json!({ "url": "https://one.example.test/hook", "events": ["books.contact.created"] }),
        )
        .await,
    );
    let secret1 = ep1["secret"].as_str().unwrap().to_owned();

    let ep2 = TestApp::ok(
        app.run(
            &owner,
            c,
            "webhook_endpoint.create",
            json!({ "url": "https://two.example.test/hook", "events": ["books.contact.created"] }),
        )
        .await,
    );
    let secret2 = ep2["secret"].as_str().unwrap().to_owned();

    // Preview (rolled-back write) must NEVER emit an event or trigger a webhook.
    TestApp::ok(
        app.preview(
            &owner,
            c,
            "contact.create",
            json!({ "name": "Rolled Back Co", "contact_type": "customer" }),
        )
        .await,
    );
    let r0 = TestApp::ok(app.run(&owner, c, "webhook_delivery.dispatch", empty()).await);
    assert_eq!(r0["deliveries_enqueued"], 0);
    assert!(http.requests().is_empty());

    // Committed write triggers one event -> two deliveries with the SAME event_id and body.
    let created = TestApp::ok(
        app.run(
            &owner,
            c,
            "contact.create",
            json!({
                "name": "Pinehurst Supply",
                "contact_type": "customer",
                "external_id": "ext_cust_501",
            }),
        )
        .await,
    );
    let expected_event_id = created["event_ids"][0].as_i64().unwrap().to_string();

    // Dispatch in preview mode must neither send nor advance cursor.
    let prev = TestApp::ok(app.preview(&owner, c, "webhook_delivery.dispatch", empty()).await);
    assert_eq!(prev["deliveries_enqueued"], 2);
    assert_eq!(prev["deliveries_attempted"], 0);
    assert!(http.requests().is_empty());

    // Real commit dispatches both.
    let disp = TestApp::ok(app.run(&owner, c, "webhook_delivery.dispatch", empty()).await);
    assert_eq!(disp["deliveries_enqueued"], 2);
    assert_eq!(disp["succeeded"], 2);

    let reqs = http.requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].body, reqs[1].body);

    let env: Value = serde_json::from_str(&reqs[0].body).unwrap();
    assert_eq!(env["event"], "books.contact.created");
    assert_eq!(env["event_id"], expected_event_id);
    assert!(env["occurred_at"].as_str().is_some());
    assert_eq!(env["data"]["contact_id"], created["contact"]["id"]);
    assert_eq!(env["data"]["external_id"], "ext_cust_501");

    // Each endpoint's signature verifies ONLY with its own secret.
    for req in &reqs {
        let expected_secret = if req.url.contains("one.example.test") {
            &secret1
        } else {
            &secret2
        };
        assert_eq!(req.event_type, "books.contact.created");
        assert!(verify_outbound_webhook(
            expected_secret.as_bytes(),
            req.timestamp,
            &req.signature,
            req.body.as_bytes(),
        ));
    }
}

// ── 4. Retries with growing backoff, deduplication, truncation, auto-disable ─

#[tokio::test]
async fn retries_growing_backoff_deduplication_truncation_and_auto_disable() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let http = attach_fake_http(&mut app);
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    let t0 = Utc.with_ymd_and_hms(2026, 3, 1, 10, 0, 0).unwrap();
    app.set_now(t0);

    let ep = TestApp::ok(
        app.run(
            &owner,
            c,
            "webhook_endpoint.create",
            json!({ "url": "https://receiver.example.test/hook", "events": ["books.contact.created"] }),
        )
        .await,
    );
    let ep_id = Uuid::parse_str(ep["webhook_endpoint"]["id"].as_str().unwrap()).unwrap();

    // Script 4 failures (1 initial + 3 retries), including a >2000-char body.
    let huge_body = "E".repeat(3_000);
    http.push_response(Ok(WebhookHttpResponse {
        status: 500,
        body: huge_body,
    }));
    http.push_response(Ok(WebhookHttpResponse {
        status: 502,
        body: "bad gateway".into(),
    }));
    http.push_response(Err(WebhookHttpError::RequestFailed("connection timed out".into())));
    http.push_response(Ok(WebhookHttpResponse {
        status: 503,
        body: "still down".into(),
    }));

    TestApp::ok(
        app.run(
            &owner,
            c,
            "contact.create",
            json!({ "name": "Retry Test Co", "contact_type": "customer" }),
        )
        .await,
    );

    // Attempt 1 at t0 -> fails -> scheduled for t0 + 15s.
    let r1 = TestApp::ok(app.run(&owner, c, "webhook_delivery.dispatch", empty()).await);
    assert_eq!(r1["retried"], 1);

    let list1 = TestApp::ok(
        app.run(
            &owner,
            c,
            "webhook_delivery.list",
            json!({ "webhook_endpoint_id": ep_id }),
        )
        .await,
    );
    let del_id = Uuid::parse_str(list1["deliveries"][0]["id"].as_str().unwrap()).unwrap();
    assert_eq!(list1["deliveries"][0]["status"], "pending");
    assert_eq!(list1["deliveries"][0]["attempt"], 1);
    assert_eq!(list1["deliveries"][0]["http_status"], 500);
    assert_eq!(list1["deliveries"][0]["response_body"].as_str().unwrap().len(), 2000);

    // Too early (+10s): must not attempt yet.
    app.set_now(t0 + Duration::seconds(10));
    let early = TestApp::ok(app.run(&owner, c, "webhook_delivery.dispatch", empty()).await);
    assert_eq!(early["deliveries_attempted"], 0);

    // Attempt 2 at t0 + 15s -> fails -> scheduled for +60s (t0 + 75s).
    app.set_now(t0 + Duration::seconds(15));
    let r2 = TestApp::ok(app.run(&owner, c, "webhook_delivery.dispatch", empty()).await);
    assert_eq!(r2["retried"], 1);

    // Too early (+70s): still waiting for +60s backoff.
    app.set_now(t0 + Duration::seconds(70));
    let early2 = TestApp::ok(app.run(&owner, c, "webhook_delivery.dispatch", empty()).await);
    assert_eq!(early2["deliveries_attempted"], 0);

    // Attempt 3 at t0 + 75s -> network error -> scheduled for +300s (t0 + 375s).
    app.set_now(t0 + Duration::seconds(75));
    let r3 = TestApp::ok(app.run(&owner, c, "webhook_delivery.dispatch", empty()).await);
    assert_eq!(r3["retried"], 1);

    // Attempt 4 at t0 + 375s -> permanently failed (3 retries exhausted).
    app.set_now(t0 + Duration::seconds(375));
    let r4 = TestApp::ok(app.run(&owner, c, "webhook_delivery.dispatch", empty()).await);
    assert_eq!(r4["failed"], 1);

    let detail = TestApp::ok(
        app.run(&owner, c, "webhook_delivery.get", json!({ "id": del_id }))
            .await,
    );
    assert_eq!(detail["delivery"]["status"], "failed");
    assert_eq!(detail["delivery"]["attempt"], 4);
    assert!(detail["delivery"]["next_attempt_at"].is_null());

    // All 4 attempts carried the exact same event_id and body.
    let reqs = http.requests();
    assert_eq!(reqs.len(), 4);
    for req in &reqs[1..] {
        assert_eq!(req.body, reqs[0].body);
    }

    // Endpoint has 4 consecutive failures so far.
    let ep_after4 = TestApp::ok(app.run(&owner, c, "webhook_endpoint.get", json!({ "id": ep_id })).await);
    assert_eq!(ep_after4["webhook_endpoint"]["consecutive_failures"], 4);
    assert_eq!(ep_after4["webhook_endpoint"]["status"], "active");

    // Receiver deduplication: 200 with {"duplicate": true} -> `deduplicated` (not success)
    // and resets consecutive_failures to 0.
    http.push_response(Ok(WebhookHttpResponse {
        status: 200,
        body: r#"{"status":"ok","duplicate":true,"event_id":null}"#.into(),
    }));
    TestApp::ok(
        app.run(
            &owner,
            c,
            "contact.create",
            json!({ "name": "Dedupe Co", "contact_type": "customer" }),
        )
        .await,
    );
    let r_dup = TestApp::ok(app.run(&owner, c, "webhook_delivery.dispatch", empty()).await);
    assert_eq!(r_dup["deduplicated"], 1);
    assert_eq!(r_dup["succeeded"], 0);

    let list_dup = TestApp::ok(
        app.run(
            &owner,
            c,
            "webhook_delivery.list",
            json!({ "webhook_endpoint_id": ep_id, "status": "deduplicated" }),
        )
        .await,
    );
    assert_eq!(list_dup["total"], 1);
    assert_eq!(list_dup["deliveries"][0]["status"], "deduplicated");
    assert_eq!(list_dup["deliveries"][0]["http_status"], 200);

    let ep_reset = TestApp::ok(app.run(&owner, c, "webhook_endpoint.get", json!({ "id": ep_id })).await);
    assert_eq!(ep_reset["webhook_endpoint"]["consecutive_failures"], 0);

    // Non-JSON "OK" and empty body are recorded as `success`, not `deduplicated`.
    http.push_response(Ok(WebhookHttpResponse {
        status: 200,
        body: "OK".into(),
    }));
    http.push_response(Ok(WebhookHttpResponse {
        status: 204,
        body: String::new(),
    }));
    for name in ["Plain Ok Co", "Empty Body Co"] {
        TestApp::ok(
            app.run(
                &owner,
                c,
                "contact.create",
                json!({ "name": name, "contact_type": "customer" }),
            )
            .await,
        );
    }
    let r_ok = TestApp::ok(app.run(&owner, c, "webhook_delivery.dispatch", empty()).await);
    assert_eq!(r_ok["succeeded"], 2);
    assert_eq!(r_ok["deduplicated"], 0);

    // Auto-disable at 10 consecutive failures.
    http.set_default_response(Ok(WebhookHttpResponse {
        status: 500,
        body: "boom".into(),
    }));
    for i in 0..CONSECUTIVE_FAILURE_THRESHOLD {
        TestApp::ok(
            app.run(
                &owner,
                c,
                "contact.create",
                json!({ "name": format!("Fail Co {i}"), "contact_type": "customer" }),
            )
            .await,
        );
        TestApp::ok(app.run(&owner, c, "webhook_delivery.dispatch", empty()).await);
    }

    let ep_disabled = TestApp::ok(app.run(&owner, c, "webhook_endpoint.get", json!({ "id": ep_id })).await);
    assert_eq!(ep_disabled["webhook_endpoint"]["status"], "disabled");
    assert_eq!(
        ep_disabled["webhook_endpoint"]["consecutive_failures"],
        CONSECUTIVE_FAILURE_THRESHOLD
    );
    assert!(ep_disabled["webhook_endpoint"]["disabled_at"].is_string());

    // Further events are NOT delivered while disabled.
    http.clear_requests();
    TestApp::ok(
        app.run(
            &owner,
            c,
            "contact.create",
            json!({ "name": "Ignored While Disabled Co", "contact_type": "customer" }),
        )
        .await,
    );
    let r_ign = TestApp::ok(app.run(&owner, c, "webhook_delivery.dispatch", empty()).await);
    assert_eq!(r_ign["deliveries_enqueued"], 0);
    assert!(http.requests().is_empty());

    // Manual redelivery refused while disabled.
    assert_eq!(
        code(
            app.run(&owner, c, "webhook_delivery.redeliver", json!({ "id": del_id }))
                .await
        ),
        "endpoint_not_active"
    );

    // Resuming resets consecutive_failures = 0 and sets active.
    let resumed = TestApp::ok(
        app.run(&owner, c, "webhook_endpoint.resume", json!({ "id": ep_id }))
            .await,
    );
    assert_eq!(resumed["webhook_endpoint"]["status"], "active");
    assert_eq!(resumed["webhook_endpoint"]["consecutive_failures"], 0);
    assert!(resumed["webhook_endpoint"]["disabled_at"].is_null());
}

// ── 5. Concurrent claim-before-send & manual redelivery ──────────────────────

#[tokio::test]
async fn concurrent_claim_sends_once_and_manual_redelivery_preserves_event_id() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let http = attach_fake_http(&mut app);
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    let ep = TestApp::ok(
        app.run(
            &owner,
            c,
            "webhook_endpoint.create",
            json!({ "url": "https://concurrent.example.test/hook", "events": ["books.contact.created"] }),
        )
        .await,
    );
    let ep_id = Uuid::parse_str(ep["webhook_endpoint"]["id"].as_str().unwrap()).unwrap();

    TestApp::ok(
        app.run(
            &owner,
            c,
            "contact.create",
            json!({ "name": "Race Test Co", "contact_type": "customer" }),
        )
        .await,
    );

    // Enqueue without sending yet so we can race two workers on the same delivery ID.
    let now = app.now();
    let mut tx = app.store.begin(c).await.unwrap();
    let (_, enqueued) = webhook_worker::enqueue_company_events_in_tx(&mut tx, c, now, 50)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(enqueued, 1);

    let list = TestApp::ok(
        app.run(
            &owner,
            c,
            "webhook_delivery.list",
            json!({ "webhook_endpoint_id": ep_id }),
        )
        .await,
    );
    let del_id = Uuid::parse_str(list["deliveries"][0]["id"].as_str().unwrap()).unwrap();
    let orig_event_id = list["deliveries"][0]["event_id"].as_str().unwrap().to_owned();
    let orig_body = list["deliveries"][0]["request_body"].as_str().unwrap().to_owned();

    // Race two concurrent delivery attempts on the exact same delivery row.
    let (a, b) = tokio::join!(
        webhook_worker::deliver_one_webhook(
            &app.store,
            &app.state.credential_cipher,
            &app.state.webhook_http,
            c,
            del_id,
            now
        ),
        webhook_worker::deliver_one_webhook(
            &app.store,
            &app.state.credential_cipher,
            &app.state.webhook_http,
            c,
            del_id,
            now
        ),
    );
    let outcomes = [a.unwrap(), b.unwrap()];
    let succeeded = outcomes
        .iter()
        .filter(|o| matches!(o, DeliveryAttemptOutcome::Succeeded { .. }))
        .count();
    let skipped = outcomes
        .iter()
        .filter(|o| matches!(o, DeliveryAttemptOutcome::AlreadyHandled))
        .count();
    assert_eq!(succeeded, 1);
    assert_eq!(skipped, 1);
    assert_eq!(http.requests().len(), 1, "claim-before-send must never send twice");

    // Manual redelivery creates a new pending delivery with the exact same event_id and body.
    http.clear_requests();
    let redel = TestApp::ok(
        app.run(&owner, c, "webhook_delivery.redeliver", json!({ "id": del_id }))
            .await,
    );
    let redel_id = Uuid::parse_str(redel["delivery"]["id"].as_str().unwrap()).unwrap();
    assert_ne!(redel_id, del_id);
    assert_eq!(redel["delivery"]["redelivery_of_id"], del_id.to_string());
    assert_eq!(redel["delivery"]["event_id"], orig_event_id);
    assert_eq!(redel["delivery"]["request_body"], orig_body);
    assert_eq!(redel["delivery"]["status"], "pending");

    let disp = TestApp::ok(app.run(&owner, c, "webhook_delivery.dispatch", empty()).await);
    assert_eq!(disp["succeeded"], 1);
    assert_eq!(http.requests().len(), 1);
    assert_eq!(http.requests()[0].body, orig_body);
}

// ── 6. Port of Rails `spec/services/books/payments/webhooks_spec.rb` ─────────

#[tokio::test]
async fn receivables_payment_webhooks_payload_echo_guard_and_void_reasons() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let http = attach_fake_http(&mut app);
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;
    let (_ar_id, rev_id, cash_id) = setup_receivables_accounts(&app, &owner, c).await;

    // Three endpoints:
    // - `partner_crm` (owned by the originating partner system -> echo guard applies)
    // - `general` (no owner_source -> receives everything)
    // - `analytics` (different owner_source -> receives partner_crm events too)
    let ep_partner = TestApp::ok(
        app.run(
            &owner,
            c,
            "webhook_endpoint.create",
            json!({
                "url": "https://partner-crm.example.test/hooks",
                "owner_source": "partner_crm",
                "events": [
                    "books.contact.created",
                    "books.invoice.paid",
                    "books.payment.created",
                    "books.payment.applied",
                    "books.payment.voided",
                    "books.payment.refunded",
                ],
            }),
        )
        .await,
    );
    let ep_general = TestApp::ok(
        app.run(
            &owner,
            c,
            "webhook_endpoint.create",
            json!({
                "url": "https://general.example.test/hooks",
                "events": [
                    "books.contact.created",
                    "books.invoice.paid",
                    "books.payment.created",
                    "books.payment.applied",
                    "books.payment.voided",
                    "books.payment.refunded",
                ],
            }),
        )
        .await,
    );
    let ep_analytics = TestApp::ok(
        app.run(
            &owner,
            c,
            "webhook_endpoint.create",
            json!({
                "url": "https://analytics.example.test/hooks",
                "owner_source": "analytics",
                "events": [
                    "books.payment.applied",
                    "books.payment.voided",
                ],
            }),
        )
        .await,
    );
    assert!(ep_partner["webhook_endpoint"]["id"].is_string());
    assert!(ep_general["webhook_endpoint"]["id"].is_string());
    assert!(ep_analytics["webhook_endpoint"]["id"].is_string());

    // Create customer synced from `partner_crm` -> skipped for partner_crm endpoint, sent to general.
    let contact = TestApp::ok(
        app.run(
            &owner,
            c,
            "contact.create",
            json!({
                "name": "Northwind Disposal LLC",
                "contact_type": "customer",
                "source": "partner_crm",
                "external_id": "crm_cust_42",
            }),
        )
        .await,
    );
    let contact_id = Uuid::parse_str(contact["contact"]["id"].as_str().unwrap()).unwrap();

    TestApp::ok(app.run(&owner, c, "webhook_delivery.dispatch", empty()).await);
    let contact_reqs = http.requests();
    assert_eq!(
        contact_reqs.len(),
        1,
        "contact created by partner_crm must not echo back"
    );
    assert_eq!(contact_reqs[0].url, "https://general.example.test/hooks");
    http.clear_requests();

    // Create and post two invoices synced from `partner_crm`.
    let mut inv_ids = Vec::new();
    let mut inv_numbers = Vec::new();
    for (idx, ext_id, cents) in [(1, "crm_inv_201", 25_000i64), (2, "crm_inv_202", 15_000i64)] {
        let draft = TestApp::ok(
            app.run(
                &owner,
                c,
                "invoice.create",
                json!({
                    "contact_id": contact_id,
                    "issue_date": "2026-01-10",
                    "due_date": "2026-02-09",
                    "source": "partner_crm",
                    "external_id": ext_id,
                    "lines": [{
                        "description": format!("Hauling service #{idx}"),
                        "quantity": "1",
                        "unit_price_cents": cents,
                        "revenue_account_id": rev_id,
                    }],
                }),
            )
            .await,
        );
        let iid = Uuid::parse_str(draft["invoice"]["id"].as_str().unwrap()).unwrap();
        let posted = TestApp::ok(app.confirm(&owner, c, "invoice.post", json!({ "id": iid })).await);
        inv_ids.push(iid);
        inv_numbers.push(posted["invoice"]["invoice_number"].as_str().unwrap().to_owned());
    }

    // Case A (ported Rails spec): VisiBooks payment applied in two steps sends
    // `books.payment.applied` carrying EVERY active application each time, AND
    // fires `books.invoice.paid` when each invoice settles to $0.
    let pay = TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.record",
            json!({
                "contact_id": contact_id,
                "received_at": "2026-01-20",
                "amount_cents": 40_000,
                "currency": "USD",
                "method": "ach",
                "payment_reference": "ACH-778899",
            }),
        )
        .await,
    );
    let pay_id = Uuid::parse_str(pay["payment"]["id"].as_str().unwrap()).unwrap();

    // Step 1: apply $250 to invoice 1 (pays it in full).
    TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.apply",
            json!({
                "payment_id": pay_id,
                "applications": [{ "invoice_id": inv_ids[0], "amount_cents": 25_000 }],
            }),
        )
        .await,
    );
    // Step 2: apply remaining $150 to invoice 2 (pays it in full too).
    TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.apply",
            json!({
                "payment_id": pay_id,
                "applications": [{ "invoice_id": inv_ids[1], "amount_cents": 15_000 }],
            }),
        )
        .await,
    );

    TestApp::ok(app.run(&owner, c, "webhook_delivery.dispatch", empty()).await);

    // Verify partner_crm endpoint received BOTH `books.payment.applied` events
    // (because payment originated in VisiBooks, NOT partner_crm) and BOTH `books.invoice.paid`.
    let partner_applied: Vec<Value> = http
        .requests()
        .into_iter()
        .filter(|r| r.url.contains("partner-crm.example.test") && r.event_type == "books.payment.applied")
        .map(|r| serde_json::from_str::<Value>(&r.body).unwrap())
        .collect();
    assert_eq!(partner_applied.len(), 2);

    // First apply snapshot had 1 active application.
    let d1 = &partner_applied[0]["data"];
    assert_eq!(d1["payment_id"], pay_id.to_string());
    assert!(d1["external_id"].is_null());
    assert_eq!(d1["source"], "visibooks");
    assert_eq!(d1["contact_id"], contact_id.to_string());
    assert_eq!(d1["contact_external_id"], "crm_cust_42");
    assert_eq!(d1["paid_on"], "2026-01-20");
    assert_eq!(d1["amount_cents"], 40_000);
    assert_eq!(d1["currency"], "USD");
    assert_eq!(d1["method"], "ach");
    assert_eq!(d1["reference"], "ACH-778899");
    assert_eq!(
        d1["applications"],
        json!([{
            "invoice_id": inv_ids[0],
            "invoice_external_id": "crm_inv_201",
            "invoice_number": inv_numbers[0],
            "amount_cents": 25_000,
        }])
    );

    // Second apply snapshot carries BOTH active applications.
    let d2 = &partner_applied[1]["data"];
    assert_eq!(
        d2["applications"],
        json!([
            {
                "invoice_id": inv_ids[0],
                "invoice_external_id": "crm_inv_201",
                "invoice_number": inv_numbers[0],
                "amount_cents": 25_000,
            },
            {
                "invoice_id": inv_ids[1],
                "invoice_external_id": "crm_inv_202",
                "invoice_number": inv_numbers[1],
                "amount_cents": 15_000,
            }
        ])
    );

    let partner_paid: Vec<Value> = http
        .requests()
        .into_iter()
        .filter(|r| r.url.contains("partner-crm.example.test") && r.event_type == "books.invoice.paid")
        .map(|r| serde_json::from_str::<Value>(&r.body).unwrap())
        .collect();
    assert_eq!(partner_paid.len(), 2);
    assert_eq!(partner_paid[0]["data"]["invoice_id"], inv_ids[0].to_string());
    assert_eq!(partner_paid[0]["data"]["external_id"], "crm_inv_201");
    assert_eq!(partner_paid[0]["data"]["invoice_number"], inv_numbers[0]);

    // Case B (ported Rails spec): Payment originated from `partner_crm` is NEVER echoed back
    // to `partner_crm`, while `general` and `analytics` DO receive it.
    http.clear_requests();
    let inv3_draft = TestApp::ok(
        app.run(
            &owner,
            c,
            "invoice.create",
            json!({
                "contact_id": contact_id,
                "issue_date": "2026-01-12",
                "due_date": "2026-02-11",
                "external_id": "crm_inv_203",
                "lines": [{
                    "description": "Roll-off rental",
                    "quantity": "1",
                    "unit_price_cents": 18_000,
                    "revenue_account_id": rev_id,
                }],
            }),
        )
        .await,
    );
    let inv3_id = Uuid::parse_str(inv3_draft["invoice"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(app.confirm(&owner, c, "invoice.post", json!({ "id": inv3_id })).await);

    let mirrored_pay = TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.record",
            json!({
                "contact_id": contact_id,
                "received_at": "2026-01-22",
                "amount_cents": 18_000,
                "method": "card",
                "originated_from": "partner_crm",
                "external_id": "crm_pay_88",
            }),
        )
        .await,
    );
    let mirrored_pay_id = Uuid::parse_str(mirrored_pay["payment"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.apply",
            json!({
                "payment_id": mirrored_pay_id,
                "applications": [{ "invoice_id": inv3_id, "amount_cents": 18_000 }],
            }),
        )
        .await,
    );
    TestApp::ok(
        app.confirm(
            &owner,
            c,
            "payment.void",
            json!({ "id": mirrored_pay_id, "reason": "voided" }),
        )
        .await,
    );

    TestApp::ok(app.run(&owner, c, "webhook_delivery.dispatch", empty()).await);

    let echoed_to_partner: Vec<_> = http
        .requests()
        .into_iter()
        .filter(|r| r.url.contains("partner-crm.example.test"))
        .collect();
    assert!(
        echoed_to_partner.is_empty(),
        "partner_crm must receive zero echoes for its own payment, got {:?}",
        echoed_to_partner.iter().map(|r| &r.event_type).collect::<Vec<_>>()
    );

    let analytics_events: Vec<String> = http
        .requests()
        .into_iter()
        .filter(|r| r.url.contains("analytics.example.test"))
        .map(|r| r.event_type)
        .collect();
    assert_eq!(analytics_events, vec!["books.payment.applied", "books.payment.voided"]);

    // Case C (ported Rails spec): Bounced deposit says `reason: "returned"`.
    http.clear_requests();
    let conn = TestApp::ok(
        app.run(
            &owner,
            c,
            "connection.create",
            json!({
                "provider": "csv",
                "account_ids": [cash_id],
            }),
        )
        .await,
    );
    let feed_acct_id = Uuid::parse_str(conn["connection"]["feed_accounts"][0]["id"].as_str().unwrap()).unwrap();

    // Insert a bank deposit row and a return row via bank feed CSV upload.
    let csv =
        "date,description,amount\n2026-01-24,Customer Check Deposit,180.00\n2026-01-26,NSF Returned Check,-180.00\n";
    let csv_b64 = base64::engine::general_purpose::STANDARD.encode(csv);
    let uploaded = TestApp::ok(
        app.run(
            &owner,
            c,
            "feed_csv_upload.preview",
            json!({
                "feed_account_id": feed_acct_id,
                "filename": "jan.csv",
                "content_base64": csv_b64,
            }),
        )
        .await,
    );
    let upload_id = Uuid::parse_str(uploaded["feed_csv_upload_id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.run(
            &owner,
            c,
            "feed_csv_upload.confirm",
            json!({
                "id": upload_id,
                "row_indices": [0, 1],
            }),
        )
        .await,
    );

    let bank_rows = TestApp::ok(
        app.run(
            &owner,
            c,
            "bank_transaction.list",
            json!({ "feed_account_id": feed_acct_id }),
        )
        .await,
    );
    let rows = bank_rows["transactions"].as_array().unwrap();
    let deposit_id = rows
        .iter()
        .find(|r| r["amount_cents"].as_i64() == Some(18_000))
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let return_id = rows
        .iter()
        .find(|r| r["amount_cents"].as_i64() == Some(-18_000))
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let matched = TestApp::ok(
        app.run(
            &owner,
            c,
            "bank_transaction.apply_invoice_payment",
            json!({
                "id": deposit_id,
                "applications": [{ "invoice_id": inv3_id, "amount_cents": 18_000 }],
            }),
        )
        .await,
    );
    let dep_pay_id = matched["payment"]["id"].as_str().unwrap().to_owned();

    TestApp::ok(
        app.confirm(
            &owner,
            c,
            "bank_transaction.apply_payment_return",
            json!({
                "id": return_id,
                "payment_id": dep_pay_id,
            }),
        )
        .await,
    );

    TestApp::ok(app.run(&owner, c, "webhook_delivery.dispatch", empty()).await);

    let returned_voids: Vec<Value> = http
        .requests()
        .into_iter()
        .filter(|r| r.url.contains("partner-crm.example.test") && r.event_type == "books.payment.voided")
        .map(|r| serde_json::from_str::<Value>(&r.body).unwrap())
        .collect();
    assert_eq!(returned_voids.len(), 1);
    assert_eq!(
        returned_voids[0]["data"],
        json!({
            "payment_id": dep_pay_id,
            "external_id": null,
            "reason": "returned",
            "source": "visibooks",
        })
    );

    // Case D: Refund emits `books.payment.refunded` with exact fields.
    http.clear_requests();
    let refunded = TestApp::ok(
        app.confirm(
            &owner,
            c,
            "payment.refund",
            json!({
                "payment_id": pay_id,
                "amount_cents": 10_000,
                "date": "2026-01-28",
                "cash_account_id": cash_id,
                "reason": "Partial billing adjustment",
            }),
        )
        .await,
    );
    assert!(refunded["refund"]["id"].is_string());

    TestApp::ok(app.run(&owner, c, "webhook_delivery.dispatch", empty()).await);
    let refund_hooks: Vec<Value> = http
        .requests()
        .into_iter()
        .filter(|r| r.url.contains("general.example.test") && r.event_type == "books.payment.refunded")
        .map(|r| serde_json::from_str::<Value>(&r.body).unwrap())
        .collect();
    assert_eq!(refund_hooks.len(), 1);
    assert_eq!(refund_hooks[0]["data"]["payment_id"], pay_id.to_string());
    assert_eq!(refund_hooks[0]["data"]["refund_amount_cents"], 10_000);
    assert_eq!(refund_hooks[0]["data"]["full_refund"], false);
    assert!(refund_hooks[0]["data"]["invoice_ids"].is_array());
}

// ── 7. Full books catalogue (bills, debit notes, vendor payments, periods, ───
//       reconciliations) + multi-company background worker pass ─────────────

#[tokio::test]
async fn payables_periods_reconciliations_and_background_worker() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let http = attach_fake_http(&mut app);
    let owner = app.person("Owner").await;
    let c1 = app.company(&owner).await;
    let c2 = app.company(&owner).await;
    app.open_books(&owner, c1, "2026-01-01").await;
    let (_ar_id, rev_id, cash_id) = setup_receivables_accounts(&app, &owner, c1).await;
    let (_ap_id, exp_id, _clearing_id) = setup_payables_accounts(&app, &owner, c1).await;

    // Subscribe c1 to ALL 20 supported books events.
    let all_events: Vec<String> = SUPPORTED_WEBHOOK_EVENTS.iter().map(|s| (*s).to_owned()).collect();
    TestApp::ok(
        app.run(
            &owner,
            c1,
            "webhook_endpoint.create",
            json!({ "url": "https://all-c1.example.test/hook", "events": all_events }),
        )
        .await,
    );
    // Subscribe c2 to contact.created to verify multi-company background worker.
    TestApp::ok(
        app.run(
            &owner,
            c2,
            "webhook_endpoint.create",
            json!({ "url": "https://c2.example.test/hook", "events": ["books.contact.created"] }),
        )
        .await,
    );

    // 1. Contact created in both companies.
    let vendor = TestApp::ok(
        app.run(
            &owner,
            c1,
            "contact.create",
            json!({ "name": "Metro Dumpster Co", "contact_type": "vendor" }),
        )
        .await,
    );
    let vendor_id = Uuid::parse_str(vendor["contact"]["id"].as_str().unwrap()).unwrap();
    let customer = TestApp::ok(
        app.run(
            &owner,
            c1,
            "contact.create",
            json!({ "name": "Oakwood Builders", "contact_type": "customer" }),
        )
        .await,
    );
    let customer_id = Uuid::parse_str(customer["contact"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.run(
            &owner,
            c2,
            "contact.create",
            json!({ "name": "Company Two Client", "contact_type": "customer" }),
        )
        .await,
    );

    // 2. Invoice created, posted, voided.
    let inv = TestApp::ok(
        app.run(
            &owner,
            c1,
            "invoice.create",
            json!({
                "contact_id": customer_id,
                "issue_date": "2026-01-05",
                "due_date": "2026-02-04",
                "lines": [{
                    "description": "Consulting",
                    "quantity": "1",
                    "unit_price_cents": 12_000,
                    "revenue_account_id": rev_id,
                }],
            }),
        )
        .await,
    );
    let inv_id = Uuid::parse_str(inv["invoice"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(app.confirm(&owner, c1, "invoice.post", json!({ "id": inv_id })).await);
    TestApp::ok(app.confirm(&owner, c1, "invoice.void", json!({ "id": inv_id })).await);

    // 3. Bills: bill1 created/posted/paid via vendor payment; bill2 created/posted/paid via debit note;
    //    bill3 created/posted/voided.
    let mut bill_ids = Vec::new();
    for (num, amount) in [("V-1001", 30_000i64), ("V-1002", 20_000i64), ("V-1003", 10_000i64)] {
        let b = TestApp::ok(
            app.run(
                &owner,
                c1,
                "bill.create",
                json!({
                    "contact_id": vendor_id,
                    "vendor_invoice_number": num,
                    "issue_date": "2026-01-06",
                    "due_date": "2026-02-05",
                    "lines": [{
                        "account_id": exp_id,
                        "description": "Dumpster haul",
                        "quantity": "1",
                        "unit_price_cents": amount,
                    }],
                }),
            )
            .await,
        );
        let bid = Uuid::parse_str(b["bill"]["id"].as_str().unwrap()).unwrap();
        TestApp::ok(app.confirm(&owner, c1, "bill.post", json!({ "id": bid })).await);
        bill_ids.push(bid);
    }
    TestApp::ok(app.confirm(&owner, c1, "bill.void", json!({ "id": bill_ids[2] })).await);

    // Vendor payment created, applied to bill1 (pays it in full), and another vendor payment voided.
    let vp1 = TestApp::ok(
        app.run(
            &owner,
            c1,
            "vendor_payment.record",
            json!({
                "contact_id": vendor_id,
                "paid_at": "2026-01-12",
                "amount_cents": 30_000,
                "method": "ach",
            }),
        )
        .await,
    );
    let vp1_id = Uuid::parse_str(vp1["vendor_payment"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.run(
            &owner,
            c1,
            "vendor_payment.apply",
            json!({
                "vendor_payment_id": vp1_id,
                "applications": [{ "bill_id": bill_ids[0], "amount_cents": 30_000 }],
            }),
        )
        .await,
    );

    let vp2 = TestApp::ok(
        app.run(
            &owner,
            c1,
            "vendor_payment.record",
            json!({
                "contact_id": vendor_id,
                "paid_at": "2026-01-13",
                "amount_cents": 5_000,
                "method": "check",
            }),
        )
        .await,
    );
    let vp2_id = Uuid::parse_str(vp2["vendor_payment"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.confirm(&owner, c1, "vendor_payment.void", json!({ "id": vp2_id }))
            .await,
    );

    // Debit note settles bill2 -> emits `books.bill.paid` with `paid_via: "debit_note"`.
    let dn = TestApp::ok(
        app.run(
            &owner,
            c1,
            "debit_note.create",
            json!({
                "contact_id": vendor_id,
                "issue_date": "2026-01-14",
                "lines": [{
                    "account_id": exp_id,
                    "description": "Damaged unit credit",
                    "quantity": "1",
                    "unit_price_cents": 20_000,
                }],
            }),
        )
        .await,
    );
    let dn_id = Uuid::parse_str(dn["debit_note"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(app.confirm(&owner, c1, "debit_note.post", json!({ "id": dn_id })).await);
    TestApp::ok(
        app.run(
            &owner,
            c1,
            "debit_note.apply",
            json!({
                "id": dn_id,
                "applications": [{ "bill_id": bill_ids[1], "amount_cents": 20_000 }],
            }),
        )
        .await,
    );

    // 4. Reconciliation completed + period closed + period reopened (invalidates reconciliation).
    let periods = TestApp::ok(app.run(&owner, c1, "period.list", empty()).await);
    let period_id = Uuid::parse_str(periods["periods"][0]["id"].as_str().unwrap()).unwrap();
    let recon = TestApp::ok(
        app.run(
            &owner,
            c1,
            "reconciliation.create",
            json!({
                "account_id": cash_id,
                "period_id": period_id,
                "end_date": "2026-01-31",
                "ending_balance_cents": 0,
            }),
        )
        .await,
    );
    let recon_id = Uuid::parse_str(recon["reconciliation"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.run(&owner, c1, "reconciliation.complete", json!({ "id": recon_id }))
            .await,
    );
    TestApp::ok(app.run(&owner, c1, "period.close", json!({ "id": period_id })).await);
    TestApp::ok(
        app.confirm(&owner, c1, "period.reopen", json!({ "id": period_id }))
            .await,
    );

    // Dispatch both companies and verify every catalogue event and payload.
    let d1 = TestApp::ok(app.run(&owner, c1, "webhook_delivery.dispatch", empty()).await);
    assert_eq!(d1["failed"], 0);
    let d2 = TestApp::ok(app.run(&owner, c2, "webhook_delivery.dispatch", empty()).await);
    assert_eq!(d2["succeeded"], 1);

    let reqs = http.requests();
    let c2_reqs: Vec<_> = reqs.iter().filter(|r| r.url.contains("c2.example.test")).collect();
    assert_eq!(c2_reqs.len(), 1);
    assert_eq!(c2_reqs[0].event_type, "books.contact.created");

    let c1_events: Vec<String> = reqs
        .iter()
        .filter(|r| r.url.contains("all-c1.example.test"))
        .map(|r| r.event_type.clone())
        .collect();
    for expected in [
        "books.contact.created",
        "books.invoice.created",
        "books.invoice.posted",
        "books.invoice.voided",
        "books.bill.created",
        "books.bill.posted",
        "books.bill.voided",
        "books.bill.paid",
        "books.vendor_payment.created",
        "books.vendor_payment.applied",
        "books.vendor_payment.voided",
        "books.reconciliation.completed",
        "books.period.closed",
        "books.reconciliation.invalidated",
        "books.period.reopened",
    ] {
        assert!(
            c1_events.iter().any(|e| e == expected),
            "missing expected webhook event {expected}; got {c1_events:?}"
        );
    }

    // Verify `books.bill.paid` payloads:
    // - vendor payment one omits null `external_id` and carries `paid_on` + `paid_at`
    // - debit note one carries `paid_via: "debit_note"` and `debit_note_id`
    let bill_paid_payloads: Vec<Value> = reqs
        .iter()
        .filter(|r| r.event_type == "books.bill.paid")
        .map(|r| serde_json::from_str::<Value>(&r.body).unwrap()["data"].clone())
        .collect();
    assert_eq!(bill_paid_payloads.len(), 2);

    let vp_paid = bill_paid_payloads
        .iter()
        .find(|d| d["bill_id"] == bill_ids[0].to_string())
        .expect("bill1 paid via vendor payment");
    assert!(
        vp_paid.get("external_id").is_none(),
        "null external_id must be compacted out of books.bill.paid"
    );
    assert_eq!(vp_paid["paid_on"], "2026-01-12");
    assert!(vp_paid["paid_at"].is_string());

    let dn_paid = bill_paid_payloads
        .iter()
        .find(|d| d["bill_id"] == bill_ids[1].to_string())
        .expect("bill2 paid via debit note");
    assert_eq!(dn_paid["paid_via"], "debit_note");
    assert_eq!(dn_paid["debit_note_id"], dn_id.to_string());
}

// ── 8. #82 (billing plans) & #84 (contact upsert, invoice lines, split pay) ─

#[tokio::test]
async fn billing_plan_and_v1_api_events_map_and_ignore_cleanly() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let http = attach_fake_http(&mut app);
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;
    app.set_now(Utc.with_ymd_and_hms(2026, 2, 15, 12, 0, 0).unwrap());

    let (_ar_id, rev_id, _cash_id) = setup_receivables_accounts(&app, &owner, c).await;
    let (_ap_id, exp_id, _clearing_id) = setup_payables_accounts(&app, &owner, c).await;

    let all_events: Vec<String> = SUPPORTED_WEBHOOK_EVENTS.iter().map(|s| (*s).to_owned()).collect();
    TestApp::ok(
        app.run(
            &owner,
            c,
            "webhook_endpoint.create",
            json!({ "url": "https://general-82-84.example.test/hook", "events": all_events }),
        )
        .await,
    );
    TestApp::ok(
        app.run(
            &owner,
            c,
            "webhook_endpoint.create",
            json!({
                "url": "https://partner-84.example.test/hook",
                "owner_source": "partner_sync",
                "events": all_events,
            }),
        )
        .await,
    );

    // 1. #84 contact.upsert_by_external: create emits `books.contact.created`
    //    with echo guard; unchanged upsert and update emit zero webhooks.
    let upserted = TestApp::ok(
        app.run(
            &owner,
            c,
            "contact.upsert_by_external",
            json!({
                "external_source": "partner_sync",
                "external_id": "ps_cust_700",
                "name": "Summit Hauling LLC",
                "contact_type": "customer",
                "email": "billing@summit-hauling.example.test",
            }),
        )
        .await,
    );
    let contact_id = Uuid::parse_str(upserted["contact"]["id"].as_str().unwrap()).unwrap();
    assert_eq!(upserted["created"], true);

    TestApp::ok(app.run(&owner, c, "webhook_delivery.dispatch", empty()).await);
    let create_reqs = http.requests();
    assert_eq!(create_reqs.len(), 1, "partner_sync endpoint must not receive echo");
    assert_eq!(create_reqs[0].url, "https://general-82-84.example.test/hook");
    assert_eq!(create_reqs[0].event_type, "books.contact.created");
    let create_env: Value = serde_json::from_str(&create_reqs[0].body).unwrap();
    assert_eq!(create_env["data"]["contact_id"], contact_id.to_string());
    assert_eq!(create_env["data"]["external_id"], "ps_cust_700");
    assert_eq!(create_env["data"]["external_source"], "partner_sync");

    // Unchanged upsert (`contact.upsert_unchanged`) and update (`contact.updated`) -> zero webhooks.
    http.clear_requests();
    let unchanged = TestApp::ok(
        app.run(
            &owner,
            c,
            "contact.upsert_by_external",
            json!({
                "external_source": "partner_sync",
                "external_id": "ps_cust_700",
                "name": "Summit Hauling LLC",
            }),
        )
        .await,
    );
    assert_eq!(unchanged["created"], false);
    let updated = TestApp::ok(
        app.run(
            &owner,
            c,
            "contact.upsert_by_external",
            json!({
                "external_source": "partner_sync",
                "external_id": "ps_cust_700",
                "phone": "555-0199",
            }),
        )
        .await,
    );
    assert_eq!(updated["created"], false);
    let r_upsert = TestApp::ok(app.run(&owner, c, "webhook_delivery.dispatch", empty()).await);
    assert_eq!(r_upsert["deliveries_enqueued"], 0);
    assert!(http.requests().is_empty());

    // 2. #84 invoice.add_line / update_line / delete_line -> zero extra webhooks.
    let draft = TestApp::ok(
        app.run(
            &owner,
            c,
            "invoice.create",
            json!({
                "contact_id": contact_id,
                "issue_date": "2026-02-01",
                "due_date": "2026-03-03",
                "external_id": "ps_inv_801",
                "lines": [{
                    "description": "Initial bin service",
                    "quantity": "1",
                    "unit_price_cents": 10_000,
                    "revenue_account_id": rev_id,
                }],
            }),
        )
        .await,
    );
    let inv_id = Uuid::parse_str(draft["invoice"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(app.run(&owner, c, "webhook_delivery.dispatch", empty()).await);
    http.clear_requests();

    let added = TestApp::ok(
        app.run(
            &owner,
            c,
            "invoice.add_line",
            json!({
                "invoice_id": inv_id,
                "description": "Extra pickup",
                "quantity": "1",
                "unit_price_cents": 2_500,
                "revenue_account_id": rev_id,
            }),
        )
        .await,
    );
    let extra_line_id = Uuid::parse_str(added["line"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.run(
            &owner,
            c,
            "invoice.update_line",
            json!({
                "invoice_id": inv_id,
                "line_id": extra_line_id,
                "unit_price_cents": 3_000,
            }),
        )
        .await,
    );
    TestApp::ok(
        app.run(
            &owner,
            c,
            "invoice.delete_line",
            json!({
                "invoice_id": inv_id,
                "line_id": extra_line_id,
            }),
        )
        .await,
    );
    let r_lines = TestApp::ok(app.run(&owner, c, "webhook_delivery.dispatch", empty()).await);
    assert_eq!(r_lines["deliveries_enqueued"], 0);
    assert!(http.requests().is_empty());

    // 3. #84 payment.record_with_split with applications -> emits `books.payment.created`,
    //    `books.payment.applied` (with full active applications), and `books.invoice.paid`,
    //    respecting echo guard on `external_source`.
    let posted_inv = TestApp::ok(app.confirm(&owner, c, "invoice.post", json!({ "id": inv_id })).await);
    let inv_number = posted_inv["invoice"]["invoice_number"].as_str().unwrap().to_owned();
    TestApp::ok(app.run(&owner, c, "webhook_delivery.dispatch", empty()).await);
    http.clear_requests();

    let split_pay = TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.record_with_split",
            json!({
                "contact_id": contact_id,
                "received_at": "2026-02-05",
                "amount_cents": 9_700,
                "gross_amount_cents": 10_000,
                "fee_cents": 300,
                "fee_account_id": exp_id,
                "fee_description": "Card processing fee",
                "method": "card",
                "payment_reference": "CARD-4411",
                "external_source": "partner_sync",
                "external_id": "ps_pay_901",
                "applications": [{ "invoice_id": inv_id, "amount_cents": 10_000 }],
            }),
        )
        .await,
    );
    let split_pay_id = Uuid::parse_str(split_pay["payment"]["id"].as_str().unwrap()).unwrap();

    TestApp::ok(app.run(&owner, c, "webhook_delivery.dispatch", empty()).await);
    let partner_reqs: Vec<_> = http
        .requests()
        .into_iter()
        .filter(|r| r.url.contains("partner-84.example.test"))
        .collect();
    assert!(
        partner_reqs.is_empty(),
        "partner_sync must not receive echoed split payment events: {:?}",
        partner_reqs.iter().map(|r| &r.event_type).collect::<Vec<_>>()
    );

    let general_reqs: Vec<_> = http
        .requests()
        .into_iter()
        .filter(|r| r.url.contains("general-82-84.example.test"))
        .collect();
    let general_types: Vec<&str> = general_reqs.iter().map(|r| r.event_type.as_str()).collect();
    assert_eq!(
        general_types,
        vec!["books.payment.created", "books.payment.applied", "books.invoice.paid"]
    );
    let applied_env: Value = serde_json::from_str(&general_reqs[1].body).unwrap();
    assert_eq!(applied_env["data"]["payment_id"], split_pay_id.to_string());
    assert_eq!(applied_env["data"]["external_id"], "ps_pay_901");
    assert_eq!(
        applied_env["data"]["applications"],
        json!([{
            "invoice_id": inv_id,
            "invoice_external_id": "ps_inv_801",
            "invoice_number": inv_number,
            "amount_cents": 10_000,
        }])
    );
    let paid_env: Value = serde_json::from_str(&general_reqs[2].body).unwrap();
    assert_eq!(paid_env["data"]["invoice_id"], inv_id.to_string());
    assert_eq!(paid_env["data"]["invoice_number"], inv_number);

    // 4. #82 billing_plan.post_due: posting one due scheduled invoice emits
    //    EXACTLY one `books.invoice.created` and one `books.invoice.posted`
    //    (never duplicated by `scheduled_invoice_posted`).
    http.clear_requests();
    let plan = TestApp::ok(
        app.run(
            &owner,
            c,
            "billing_plan.create",
            json!({
                "contact_id": contact_id,
                "name": "Monthly Container Service",
                "effective_start": "2026-02-01",
                "effective_end": "2026-02-28",
                "revenue_account_id": rev_id,
                "segments": [{
                    "line_description": "Monthly hauling retainer",
                    "amount_cents": 45_000,
                    "frequency": "monthly",
                    "start_date": "2026-02-01",
                    "billing_day": 10,
                }],
            }),
        )
        .await,
    );
    let plan_id = Uuid::parse_str(plan["billing_plan"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.run(
            &owner,
            c,
            "billing_plan.generate_schedule",
            json!({ "id": plan_id, "as_of": "2026-02-15" }),
        )
        .await,
    );
    let post_due = TestApp::ok(
        app.run(
            &owner,
            c,
            "billing_plan.post_due",
            json!({ "billing_plan_id": plan_id, "as_of": "2026-02-15" }),
        )
        .await,
    );
    assert_eq!(post_due["posted_count"], 1);

    TestApp::ok(app.run(&owner, c, "webhook_delivery.dispatch", empty()).await);
    let bp_events: Vec<String> = http
        .requests()
        .into_iter()
        .filter(|r| r.url.contains("general-82-84.example.test"))
        .map(|r| r.event_type)
        .collect();
    assert_eq!(
        bp_events,
        vec!["books.invoice.created", "books.invoice.posted"],
        "scheduled_invoice_posted must not emit a duplicate books.invoice.posted"
    );
}

// ── 9. Cursor safety with dispatch limit & pause/resume watermark ───────────

#[tokio::test]
async fn dispatch_limit_does_not_skip_events_and_resume_does_not_replay_paused_events() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let http = attach_fake_http(&mut app);
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    let ep = TestApp::ok(
        app.run(
            &owner,
            c,
            "webhook_endpoint.create",
            json!({
                "url": "https://cursor-test.example.test/hook",
                "events": ["books.contact.created"],
            }),
        )
        .await,
    );
    let ep_id = Uuid::parse_str(ep["webhook_endpoint"]["id"].as_str().unwrap()).unwrap();

    // Create 4 contacts and dispatch with `limit: 2`: the summary event emitted
    // by `webhook_delivery.dispatch` must NOT jump the cursor past contacts 3 & 4.
    let mut created_ids = Vec::new();
    for i in 1..=4 {
        let res = TestApp::ok(
            app.run(
                &owner,
                c,
                "contact.create",
                json!({ "name": format!("Batch Contact {i}"), "contact_type": "customer" }),
            )
            .await,
        );
        created_ids.push(res["contact"]["id"].as_str().unwrap().to_owned());
    }

    // `webhook_endpoint.create` emitted `webhook_endpoint.created` after
    // initializing the cursor, so the first pass with `limit: 2` scans
    // `[webhook_endpoint.created, contact #1]` (1 delivery enqueued), and the
    // second pass scans the remaining 3 contacts (plus the unmapped summary
    // event) without skipping any contact.
    let first_pass = TestApp::ok(
        app.run(&owner, c, "webhook_delivery.dispatch", json!({ "limit": 2 }))
            .await,
    );
    assert_eq!(first_pass["events_scanned"], 2);
    assert_eq!(first_pass["deliveries_enqueued"], 1);
    assert_eq!(first_pass["succeeded"], 1);

    let second_pass = TestApp::ok(
        app.run(&owner, c, "webhook_delivery.dispatch", json!({ "limit": 10 }))
            .await,
    );
    assert_eq!(second_pass["deliveries_enqueued"], 3);
    assert_eq!(second_pass["succeeded"], 3);

    let delivered_ids: Vec<String> = http
        .requests()
        .into_iter()
        .map(|r| {
            serde_json::from_str::<Value>(&r.body).unwrap()["data"]["contact_id"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    assert_eq!(delivered_ids, created_ids);

    // Pause endpoint, create 2 contacts WITHOUT running dispatch, resume, then
    // create 1 new contact -> ONLY the post-resume contact is delivered.
    http.clear_requests();
    TestApp::ok(
        app.run(&owner, c, "webhook_endpoint.pause", json!({ "id": ep_id }))
            .await,
    );
    for name in ["During Pause One", "During Pause Two"] {
        TestApp::ok(
            app.run(
                &owner,
                c,
                "contact.create",
                json!({ "name": name, "contact_type": "customer" }),
            )
            .await,
        );
    }
    TestApp::ok(
        app.run(&owner, c, "webhook_endpoint.resume", json!({ "id": ep_id }))
            .await,
    );
    let after_resume = TestApp::ok(
        app.run(
            &owner,
            c,
            "contact.create",
            json!({ "name": "After Resume Co", "contact_type": "customer" }),
        )
        .await,
    );
    let after_resume_id = after_resume["contact"]["id"].as_str().unwrap().to_owned();

    let resumed_pass = TestApp::ok(app.run(&owner, c, "webhook_delivery.dispatch", empty()).await);
    assert_eq!(resumed_pass["deliveries_enqueued"], 1);
    assert_eq!(resumed_pass["succeeded"], 1);

    let post_reqs = http.requests();
    assert_eq!(post_reqs.len(), 1);
    let post_env: Value = serde_json::from_str(&post_reqs[0].body).unwrap();
    assert_eq!(post_env["data"]["contact_id"], after_resume_id);
}

// ── Reviewer: in-flight writers and interrupted sends ────────────────────────

/// An event id is assigned at insert, not at commit. A writer still in flight
/// with a LOWER id than an already-committed event must not be skipped: the
/// dispatcher scans nothing until that writer finishes.
#[tokio::test]
async fn in_flight_writer_holds_back_the_cursor_so_no_event_is_skipped() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let http = attach_fake_http(&mut app);
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    TestApp::ok(
        app.run(
            &owner,
            c,
            "webhook_endpoint.create",
            json!({ "url": "https://inflight.example.test/hook", "events": ["books.contact.created"] }),
        )
        .await,
    );

    // A writer takes an event id and has not committed yet.
    let mut writer = app.store.begin(c).await.unwrap();
    sqlx::query(
        "INSERT INTO events (company_id, kind, actor_kind, payload, created_at) \
         VALUES ($1, 'test.writer_in_flight', 'system', '{}'::jsonb, now())",
    )
    .bind(c)
    .execute(&mut *writer)
    .await
    .unwrap();

    // A later writer commits a higher id.
    TestApp::ok(
        app.run(
            &owner,
            c,
            "contact.create",
            json!({ "name": "Late Commit Co", "contact_type": "customer" }),
        )
        .await,
    );

    let held = TestApp::ok(app.run(&owner, c, "webhook_delivery.dispatch", empty()).await);
    assert_eq!(held["events_scanned"], 0, "must not scan past an in-flight writer");
    assert!(http.requests().is_empty());

    writer.commit().await.unwrap();

    let disp = TestApp::ok(app.run(&owner, c, "webhook_delivery.dispatch", empty()).await);
    assert_eq!(disp["succeeded"], 1);
    assert_eq!(http.requests().len(), 1);
}

/// A worker that dies after committing its claim leaves the row `sending`.
/// Once the lease expires the delivery is claimed and sent again.
#[tokio::test]
async fn interrupted_send_is_reclaimed_after_the_lease() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let http = attach_fake_http(&mut app);
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let t0 = Utc.with_ymd_and_hms(2026, 3, 1, 10, 0, 0).unwrap();
    app.set_now(t0);

    TestApp::ok(
        app.run(
            &owner,
            c,
            "webhook_endpoint.create",
            json!({ "url": "https://lease.example.test/hook", "events": ["books.contact.created"] }),
        )
        .await,
    );
    TestApp::ok(
        app.run(
            &owner,
            c,
            "contact.create",
            json!({ "name": "Lease Test Co", "contact_type": "customer" }),
        )
        .await,
    );

    let mut tx = app.store.begin(c).await.unwrap();
    let (_, enqueued) = webhook_worker::enqueue_company_events_in_tx(&mut tx, c, t0, 50)
        .await
        .unwrap();
    assert_eq!(enqueued, 1);
    let del_id: Uuid = sqlx::query_scalar("SELECT id FROM webhook_deliveries")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    // Simulate the crash: the claim commits and nothing else happens.
    let mut claim = app.store.begin(c).await.unwrap();
    assert!(
        visibooks_store::webhooks::claim_delivery_for_sending(&mut claim, del_id, t0)
            .await
            .unwrap()
            .is_some()
    );
    claim.commit().await.unwrap();

    // Still inside the lease: nobody else may send it.
    let soon = t0 + Duration::seconds(60);
    let outcome = webhook_worker::deliver_one_webhook(
        &app.store,
        &app.state.credential_cipher,
        &app.state.webhook_http,
        c,
        del_id,
        soon,
    )
    .await
    .unwrap();
    assert!(matches!(outcome, DeliveryAttemptOutcome::AlreadyHandled));
    assert!(http.requests().is_empty());

    // After the lease it is reclaimed and delivered.
    app.set_now(t0 + Duration::seconds(visibooks_store::webhooks::SENDING_LEASE_SECS + 1));
    let disp = TestApp::ok(app.run(&owner, c, "webhook_delivery.dispatch", empty()).await);
    assert_eq!(disp["succeeded"], 1);
    assert_eq!(http.requests().len(), 1);
}

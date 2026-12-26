//! Dedicated integration test binary for the multi-company background
//! outbound webhook worker (`webhook_worker::process_all_companies`, issue #85).
//!
//! Kept in its own test binary (mirroring `tests/reminder_worker.rs`) so
//! cross-company discovery runs in an isolated database with deterministic
//! company counts.

mod common;

use std::sync::Arc;

use common::TestApp;
use serde_json::json;
use visibooks_server::webhook_client::RecordingWebhookHttpClient;
use visibooks_server::webhook_worker;

#[tokio::test]
async fn background_worker_processes_multiple_companies_and_is_idempotent() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let http = Arc::new(RecordingWebhookHttpClient::new());
    app.state.webhook_http = http.clone();

    let owner = app.person("Worker Owner").await;
    let c1 = app.company(&owner).await;
    let c2 = app.company(&owner).await;
    let c3_no_hooks = app.company(&owner).await;

    TestApp::ok(
        app.run(
            &owner,
            c1,
            "webhook_endpoint.create",
            json!({
                "url": "https://company-one.example.test/hook",
                "events": ["books.contact.created"],
            }),
        )
        .await,
    );
    TestApp::ok(
        app.run(
            &owner,
            c2,
            "webhook_endpoint.create",
            json!({
                "url": "https://company-two.example.test/hook",
                "events": ["books.contact.created"],
            }),
        )
        .await,
    );

    // Emit contacts in all three companies; only c1 and c2 have endpoints.
    for (c, name) in [
        (c1, "Redwood Freight"),
        (c2, "Harbor Logistics"),
        (c3_no_hooks, "No Hook Corp"),
    ] {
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

    let first = webhook_worker::process_all_companies(&app.state).await.unwrap();
    assert_eq!(first.companies_examined, 2);
    assert_eq!(first.companies_processed, 2);
    assert_eq!(first.companies_failed, 0);
    assert_eq!(first.total_enqueued, 2);
    assert_eq!(first.total_succeeded, 2);

    let reqs = http.requests();
    assert_eq!(reqs.len(), 2);
    assert!(reqs.iter().any(|r| r.url.contains("company-one.example.test")));
    assert!(reqs.iter().any(|r| r.url.contains("company-two.example.test")));

    // Second pass with no new events enqueues and sends nothing.
    http.clear_requests();
    let second = webhook_worker::process_all_companies(&app.state).await.unwrap();
    assert_eq!(second.companies_examined, 2);
    assert_eq!(second.total_enqueued, 0);
    assert_eq!(second.total_succeeded, 0);
    assert!(http.requests().is_empty());
}

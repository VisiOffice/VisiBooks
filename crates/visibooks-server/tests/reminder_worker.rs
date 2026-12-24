//! Dedicated integration test binary for the cross-company background reminder
//! worker (`process_due_all_companies`, ported from `ProcessRemindersJob` spec)
//! so it runs in its own isolated test database without seeing other tests'
//! companies.

mod common;

use std::sync::Arc;

use chrono::{TimeZone, Utc};
use common::TestApp;
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_server::Actor;
use visibooks_server::mailer::RecordingMailer;
use visibooks_server::reminder_worker::process_due_all_companies;

fn id_of(val: &Value, key: &str) -> Uuid {
    val[key]["id"].as_str().unwrap().parse().unwrap()
}

async fn setup_company_with_due_invoice(
    app: &TestApp,
    owner: &Actor,
    customer_name: &str,
    customer_email: &str,
) -> (Uuid, Uuid) {
    let c = app.company(owner).await;
    app.open_books(owner, c, "2026-01-01").await;

    let ar = id_of(
        &TestApp::ok(
            app.run(
                owner,
                c,
                "account.create",
                json!({ "name": "Accounts Receivable", "account_type": "asset", "sub_type": "accounts_receivable" }),
            )
            .await,
        ),
        "account",
    );
    let rev = id_of(
        &TestApp::ok(
            app.run(
                owner,
                c,
                "account.create",
                json!({ "name": "Service Revenue", "account_type": "revenue", "sub_type": "income" }),
            )
            .await,
        ),
        "account",
    );
    TestApp::ok(
        app.run(
            owner,
            c,
            "settings.update",
            json!({ "ar_account_id": ar, "default_revenue_account_id": rev }),
        )
        .await,
    );

    TestApp::ok(
        app.run(
            owner,
            c,
            "reminder_policy.create",
            json!({
                "name": "Standard",
                "is_default": true,
                "active": true,
                "steps": [
                    { "position": 1, "offset_days": -3, "severity": "friendly", "subject_template": "Upcoming {{ invoice_number }}" },
                    { "position": 2, "offset_days": 0, "severity": "firm", "subject_template": "Due today {{ invoice_number }}" }
                ]
            }),
        )
        .await,
    );

    let customer = id_of(
        &TestApp::ok(
            app.run(
                owner,
                c,
                "contact.create",
                json!({ "name": customer_name, "contact_type": "customer", "email": customer_email }),
            )
            .await,
        ),
        "contact",
    );

    let draft = TestApp::ok(
        app.run(
            owner,
            c,
            "invoice.create",
            json!({
                "contact_id": customer,
                "issue_date": "2026-06-01",
                "due_date": "2026-06-10",
                "lines": [{ "description": "Quarterly service", "unit_price_cents": 25000 }]
            }),
        )
        .await,
    );
    let inv_id = id_of(&draft, "invoice");
    TestApp::ok(app.confirm(owner, c, "invoice.post", json!({ "id": inv_id })).await);
    (c, inv_id)
}

#[tokio::test]
async fn worker_processes_due_reminders_across_companies_using_injected_clock() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let mailer = Arc::new(RecordingMailer::default());
    app.state.mailer = mailer.clone();
    app.state.public_origin = Some("https://books.example.test".into());
    app.set_now(Utc.with_ymd_and_hms(2026, 6, 1, 9, 0, 0).unwrap());

    let owner_a = app.person("Owner A").await;
    let owner_b = app.person("Owner B").await;
    let (comp_a, inv_a) = setup_company_with_due_invoice(&app, &owner_a, "Alpine Electrical", "ap@alpine.test").await;
    let (comp_b, inv_b) = setup_company_with_due_invoice(&app, &owner_b, "Redwood Plumbing", "ap@redwood.test").await;

    // On 2026-06-05 (before earliest scheduled_date 2026-06-07), worker finds 0 companies.
    app.set_now(Utc.with_ymd_and_hms(2026, 6, 5, 9, 0, 0).unwrap());
    let early = process_due_all_companies(&app.state).await.unwrap();
    assert_eq!(early.companies_examined, 0);
    assert_eq!(early.total_sent, 0);
    assert_eq!(mailer.count(), 0);

    // On 2026-06-10 (both step 1 and step 2 are due for both companies): 2 companies, 4 emails.
    app.set_now(Utc.with_ymd_and_hms(2026, 6, 10, 9, 0, 0).unwrap());
    let report = process_due_all_companies(&app.state).await.unwrap();
    assert_eq!(report.companies_examined, 2);
    assert_eq!(report.companies_processed, 2);
    assert_eq!(report.companies_failed, 0);
    assert_eq!(report.total_sent, 4);
    assert_eq!(mailer.count(), 4);

    // Verify both invoices have all reminders marked sent.
    for (owner, comp, inv) in [(&owner_a, comp_a, inv_a), (&owner_b, comp_b, inv_b)] {
        let detail = TestApp::ok(app.run(owner, comp, "invoice.get", json!({ "id": inv })).await);
        let rems = detail["invoice"]["invoice_reminders"].as_array().unwrap();
        assert_eq!(rems.len(), 2);
        assert!(rems.iter().all(|r| r["status"] == "sent"));
    }

    // Re-running on the same day is a clean no-op.
    let second = process_due_all_companies(&app.state).await.unwrap();
    assert_eq!(second.companies_examined, 0);
    assert_eq!(second.total_sent, 0);
    assert_eq!(mailer.count(), 4);
}

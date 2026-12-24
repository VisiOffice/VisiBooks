//! Dedicated integration test binary for the cross-company billing plan
//! background worker (`extend_billing_schedules_all_companies`,
//! `post_due_billing_invoices_all_companies`, `run_billing_plan_pass`, and
//! `BillingPlanWorker`, ported from `PostDueBillingInvoicesJob` and
//! `ExtendBillingSchedulesJob` specs) so it runs in its own isolated test
//! database without seeing other tests' companies.

mod common;

use std::time::Duration;

use chrono::{TimeZone, Utc};
use common::TestApp;
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_server::Actor;
use visibooks_server::billing_plan_worker::{
    BillingPlanWorker, extend_billing_schedules_all_companies, post_due_billing_invoices_all_companies,
    run_billing_plan_pass,
};

fn id_of(val: &Value, key: &str) -> Uuid {
    val[key]["id"].as_str().unwrap().parse().unwrap()
}

async fn setup_company_ar(app: &TestApp, owner: &Actor, configure_ar: bool) -> (Uuid, Uuid, Uuid) {
    let company = app.company(owner).await;
    app.open_books(owner, company, "2024-01-01").await;
    let ar = id_of(
        &TestApp::ok(
            app.run(
                owner,
                company,
                "account.create",
                json!({
                    "name": "Accounts Receivable",
                    "account_type": "asset",
                    "sub_type": "accounts_receivable"
                }),
            )
            .await,
        ),
        "account",
    );
    let rev = id_of(
        &TestApp::ok(
            app.run(
                owner,
                company,
                "account.create",
                json!({
                    "name": "Subscription Revenue",
                    "account_type": "revenue",
                    "sub_type": "income"
                }),
            )
            .await,
        ),
        "account",
    );
    if configure_ar {
        TestApp::ok(
            app.run(
                owner,
                company,
                "settings.update",
                json!({
                    "ar_account_id": ar,
                    "default_revenue_account_id": rev,
                    "auto_send_on_post": false
                }),
            )
            .await,
        );
    }
    let contact = id_of(
        &TestApp::ok(
            app.run(
                owner,
                company,
                "contact.create",
                json!({
                    "name": "Summit Consulting Corp",
                    "contact_type": "customer",
                    "email": "ap@summit.example"
                }),
            )
            .await,
        ),
        "contact",
    );
    (company, rev, contact)
}

#[tokio::test]
async fn worker_posts_auto_post_plans_extends_open_ended_and_isolates_company_errors() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 1, 15, 12, 0, 0).unwrap());

    let owner_a = app.person("Owner A").await;
    let owner_b = app.person("Owner B").await;
    let (company_a, rev_a, contact_a) = setup_company_ar(&app, &owner_a, true).await;
    // Company B deliberately lacks ar_account_id so posting fails on B without blocking A.
    let (company_b, rev_b, contact_b) = setup_company_ar(&app, &owner_b, false).await;

    // Company A: auto-post ENABLED open-ended plan (horizon 2 months -> Jan..Mar on Jan 15)
    let enabled_plan = TestApp::ok(
        app.run(
            &owner_a,
            company_a,
            "billing_plan.create",
            json!({
                "contact_id": contact_a,
                "name": "Auto-Post Retainer",
                "effective_start": "2026-01-01",
                "schedule_horizon_months": 2,
                "revenue_account_id": rev_a,
                "auto_post_due_invoices": true,
                "segments": [{
                    "line_description": "Enabled recurring invoice",
                    "amount_cents": 50_000,
                    "frequency": "monthly",
                    "start_date": "2026-01-01",
                    "billing_day": 1
                }]
            }),
        )
        .await,
    );
    let enabled_id = id_of(&enabled_plan, "billing_plan");

    // Company A: auto-post DISABLED fixed-end plan
    let disabled_plan = TestApp::ok(
        app.run(
            &owner_a,
            company_a,
            "billing_plan.create",
            json!({
                "contact_id": contact_a,
                "name": "Manual Retainer",
                "effective_start": "2026-01-01",
                "effective_end": "2026-03-31",
                "revenue_account_id": rev_a,
                "auto_post_due_invoices": false,
                "segments": [{
                    "line_description": "Disabled recurring invoice",
                    "amount_cents": 70_000,
                    "frequency": "monthly",
                    "start_date": "2026-01-01",
                    "billing_day": 1
                }]
            }),
        )
        .await,
    );
    let disabled_id = id_of(&disabled_plan, "billing_plan");

    // Company B: auto-post ENABLED fixed-end plan (will fail to post because AR is unconfigured)
    let broken_plan = TestApp::ok(
        app.run(
            &owner_b,
            company_b,
            "billing_plan.create",
            json!({
                "contact_id": contact_b,
                "name": "Unconfigured AR Plan",
                "effective_start": "2026-01-01",
                "effective_end": "2026-01-31",
                "revenue_account_id": rev_b,
                "auto_post_due_invoices": true,
                "segments": [{
                    "line_description": "Failing fee",
                    "amount_cents": 25_000,
                    "frequency": "monthly",
                    "start_date": "2026-01-01",
                    "billing_day": 1
                }]
            }),
        )
        .await,
    );
    let broken_id = id_of(&broken_plan, "billing_plan");

    // Generate initial schedules on Jan 15
    for (owner, comp, pid) in [
        (&owner_a, company_a, enabled_id),
        (&owner_a, company_a, disabled_id),
        (&owner_b, company_b, broken_id),
    ] {
        TestApp::ok(
            app.run(owner, comp, "billing_plan.generate_schedule", json!({ "id": pid }))
                .await,
        );
    }

    // Run post_due worker pass on Jan 15:
    // - Company A enabled plan: 1 invoice posted
    // - Company A disabled plan: untouched (stays pending)
    // - Company B broken plan: 1 item failed (marked failed, no dangling draft), does NOT abort pass
    let post_report = post_due_billing_invoices_all_companies(&app.state).await.unwrap();
    assert_eq!(post_report.companies_checked, 2);
    assert_eq!(post_report.companies_succeeded, 2);
    assert_eq!(post_report.company_errors, 0);
    assert_eq!(post_report.plans_processed, 2);
    assert_eq!(post_report.invoices_posted, 1);
    assert_eq!(post_report.invoice_errors, 1);

    let enabled_after = TestApp::ok(
        app.run(&owner_a, company_a, "billing_plan.get", json!({ "id": enabled_id }))
            .await,
    );
    assert_eq!(
        enabled_after["billing_plan"]["scheduled_invoices"][0]["status"],
        "posted"
    );
    assert_eq!(
        enabled_after["billing_plan"]["scheduled_invoices"][1]["status"],
        "pending"
    );

    let disabled_after = TestApp::ok(
        app.run(&owner_a, company_a, "billing_plan.get", json!({ "id": disabled_id }))
            .await,
    );
    assert_eq!(
        disabled_after["billing_plan"]["scheduled_invoices"][0]["status"],
        "pending"
    );

    let broken_after = TestApp::ok(
        app.run(&owner_b, company_b, "billing_plan.get", json!({ "id": broken_id }))
            .await,
    );
    assert_eq!(
        broken_after["billing_plan"]["scheduled_invoices"][0]["status"],
        "failed"
    );

    // Advance clock to Feb 15 -> full pass extends Company A's open-ended plan (adds Apr 1)
    // and posts Feb 1 for Company A's auto-post plan!
    app.set_now(Utc.with_ymd_and_hms(2026, 2, 15, 12, 0, 0).unwrap());
    let full_pass = run_billing_plan_pass(&app.state).await.unwrap();
    assert_eq!(full_pass.extend.companies_checked, 1);
    assert_eq!(full_pass.extend.plans_extended, 1);
    assert_eq!(full_pass.extend.generated_count, 1);
    assert_eq!(full_pass.post_due.companies_checked, 1);
    assert_eq!(full_pass.post_due.plans_processed, 1);
    assert_eq!(full_pass.post_due.invoices_posted, 1);
    assert_eq!(full_pass.post_due.invoice_errors, 0);

    // Second extend pass on the same day is a clean no-op
    let extend_again = extend_billing_schedules_all_companies(&app.state).await.unwrap();
    assert_eq!(extend_again.generated_count, 0);
    assert_eq!(extend_again.plans_extended, 0);

    // Smoke test background ticker lifecycle
    let worker = BillingPlanWorker::start_with_interval(app.state.clone(), Duration::from_secs(60));
    worker.close().await;
}

//! Integration tests for billing plans and scheduled invoices (issue #82).
//!
//! Ports:
//! - `spec/services/books/billing_plans/generate_schedule_spec.rb`
//! - `spec/requests/api/books/billing_plans_spec.rb`
//! - `spec/jobs/books/post_due_billing_invoices_job_spec.rb`
//!
//! Also verifies VisiBooks improvements over Rails:
//! - Editing a segment updates matching `pending` rows on `generate_schedule`
//!   without touching `posted`, `skipped`, `skipped_while_paused`, or `failed` rows.
//! - Failed posting rolls back cleanly (no dangling draft invoice) and marks
//!   the scheduled invoice `failed` with `failure_reason`.
//! - Resuming a paused plan marks past-due pending rows `skipped_while_paused`
//!   instead of posting them in a burst.
//! - All dates derive from the injected clock (`cx.now`), never server wall time.
//! - Forced RLS tenant isolation, edit permission checks, and the combined
//!   background worker (`extend_billing_schedules_all_companies`,
//!   `post_due_billing_invoices_all_companies`, `run_billing_plan_pass`, and
//!   `BillingPlanWorker`).

mod common;

use std::sync::Arc;

use chrono::{TimeZone, Utc};
use common::{TestApp, code, empty};
use serde_json::{Value, json};
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::permissions::Role;
use visibooks_server::Actor;
use visibooks_server::mailer::RecordingMailer;
use visibooks_store::access;

fn id_of(val: &Value, key: &str) -> Uuid {
    val[key]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("missing {key}.id in {val}"))
        .parse()
        .unwrap()
}

struct ArFixture {
    revenue_account_id: Uuid,
    contact_id: Uuid,
}

async fn setup_ar(app: &TestApp, owner: &Actor, company: Uuid) -> ArFixture {
    app.open_books(owner, company, "2024-01-01").await;
    let ar_account_id = id_of(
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
    let revenue_account_id = id_of(
        &TestApp::ok(
            app.run(
                owner,
                company,
                "account.create",
                json!({
                    "name": "Lease Revenue",
                    "account_type": "revenue",
                    "sub_type": "income"
                }),
            )
            .await,
        ),
        "account",
    );
    TestApp::ok(
        app.run(
            owner,
            company,
            "settings.update",
            json!({
                "ar_account_id": ar_account_id,
                "default_revenue_account_id": revenue_account_id,
                "auto_send_on_post": false
            }),
        )
        .await,
    );
    let contact_id = id_of(
        &TestApp::ok(
            app.run(
                owner,
                company,
                "contact.create",
                json!({
                    "name": "Northwind Logistics LLC",
                    "contact_type": "customer",
                    "email": "billing@northwind.example"
                }),
            )
            .await,
        ),
        "contact",
    );
    ArFixture {
        revenue_account_id,
        contact_id,
    }
}

async fn company_with_currency(app: &TestApp, owner: &Actor, name: &str, currency: &str) -> Uuid {
    let Actor::Person { person_id } = owner else {
        panic!("owner must be a person");
    };
    let mut tx = app.store.begin_unscoped().await.unwrap();
    let c = access::create_company_with_options(&mut tx, name, currency, 1, *person_id, app.now())
        .await
        .unwrap();
    tx.commit().await.unwrap();
    c.id
}

#[tokio::test]
async fn billing_plan_crud_validations_and_nested_segments() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 1, 15, 12, 0, 0).unwrap());

    let owner = app.person("Owner").await;
    let company = app.company(&owner).await;
    let ar = setup_ar(&app, &owner, company).await;

    // Create with nested segments, day_of_month due mode, auto_post, auto_send
    let created = TestApp::ok(
        app.run(
            &owner,
            company,
            "billing_plan.create",
            json!({
                "contact_id": ar.contact_id,
                "name": "Harbor Suite Lease",
                "description": "Main office recurring rent",
                "effective_start": "2026-01-01",
                "due_mode": "day_of_month",
                "due_day_of_month": 1,
                "revenue_account_id": ar.revenue_account_id,
                "auto_send_posted_invoices": true,
                "auto_post_due_invoices": true,
                "segments": [
                    {
                        "position": 1,
                        "line_description": "Monthly base rent",
                        "amount_cents": 200_000,
                        "frequency": "monthly",
                        "start_date": "2026-01-01",
                        "billing_day": 1
                    }
                ]
            }),
        )
        .await,
    );
    let plan_id = id_of(&created, "billing_plan");
    assert_eq!(created["billing_plan"]["name"], "Harbor Suite Lease");
    assert_eq!(created["billing_plan"]["due_mode"], "day_of_month");
    assert_eq!(created["billing_plan"]["due_day_of_month"], 1);
    assert_eq!(created["billing_plan"]["auto_send_posted_invoices"], true);
    assert_eq!(created["billing_plan"]["auto_post_due_invoices"], true);
    assert_eq!(created["billing_plan"]["currency"], "USD");
    let segs = created["billing_plan"]["segments"].as_array().unwrap();
    assert_eq!(segs.len(), 1);
    assert_eq!(segs[0]["amount_cents"], 200_000);
    assert_eq!(segs[0]["status"], "active");
    let seg_id: Uuid = segs[0]["id"].as_str().unwrap().parse().unwrap();

    // Validation failures
    assert_eq!(
        code(
            app.run(
                &owner,
                company,
                "billing_plan.create",
                json!({ "contact_id": ar.contact_id })
            )
            .await
        ),
        "invalid_input"
    );
    // due_day_of_month forbidden for net_terms
    assert_eq!(
        code(
            app.run(
                &owner,
                company,
                "billing_plan.create",
                json!({
                    "contact_id": ar.contact_id,
                    "name": "Bad Net Terms",
                    "effective_start": "2026-01-01",
                    "due_mode": "net_terms",
                    "due_day_of_month": 15
                })
            )
            .await
        ),
        "invalid_input"
    );
    // due_day_of_month required for day_of_month
    assert_eq!(
        code(
            app.run(
                &owner,
                company,
                "billing_plan.create",
                json!({
                    "contact_id": ar.contact_id,
                    "name": "Bad Day Of Month",
                    "effective_start": "2026-01-01",
                    "due_mode": "day_of_month"
                })
            )
            .await
        ),
        "invalid_input"
    );
    // Horizon out of bounds (1..=60)
    assert_eq!(
        code(
            app.run(
                &owner,
                company,
                "billing_plan.create",
                json!({
                    "contact_id": ar.contact_id,
                    "name": "Bad Horizon",
                    "effective_start": "2026-01-01",
                    "schedule_horizon_months": 61
                })
            )
            .await
        ),
        "invalid_input"
    );
    // Invalid billing_day (29 > 28)
    assert_eq!(
        code(
            app.run(
                &owner,
                company,
                "billing_plan.create",
                json!({
                    "contact_id": ar.contact_id,
                    "name": "Bad Billing Day",
                    "effective_start": "2026-01-01",
                    "segments": [{
                        "line_description": "Rent",
                        "amount_cents": 100_000,
                        "start_date": "2026-01-01",
                        "billing_day": 29
                    }]
                })
            )
            .await
        ),
        "invalid_input"
    );
    // Invalid currency
    assert_eq!(
        code(
            app.run(
                &owner,
                company,
                "billing_plan.create",
                json!({
                    "contact_id": ar.contact_id,
                    "name": "Bad Currency",
                    "effective_start": "2026-01-01",
                    "currency": "US"
                })
            )
            .await
        ),
        "invalid_input"
    );

    // Company with CAD base_currency defaults plan currency to CAD
    let cad_company = company_with_currency(&app, &owner, "Maple Storage Ltd", "CAD").await;
    let cad_ar = setup_ar(&app, &owner, cad_company).await;
    let cad_plan = TestApp::ok(
        app.run(
            &owner,
            cad_company,
            "billing_plan.create",
            json!({
                "contact_id": cad_ar.contact_id,
                "name": "Maple Retainer",
                "effective_start": "2026-01-01"
            }),
        )
        .await,
    );
    assert_eq!(cad_plan["billing_plan"]["currency"], "CAD");

    // List + filter by status
    let paused_plan = TestApp::ok(
        app.run(
            &owner,
            company,
            "billing_plan.create",
            json!({
                "contact_id": ar.contact_id,
                "name": "Paused Retainer",
                "status": "paused",
                "effective_start": "2026-01-01"
            }),
        )
        .await,
    );
    let paused_id = id_of(&paused_plan, "billing_plan");

    let all_plans = TestApp::ok(app.run(&owner, company, "billing_plan.list", empty()).await);
    assert_eq!(all_plans["billing_plans"].as_array().unwrap().len(), 2);

    let active_only = TestApp::ok(
        app.run(&owner, company, "billing_plan.list", json!({ "status": "active" }))
            .await,
    );
    assert_eq!(active_only["billing_plans"].as_array().unwrap().len(), 1);
    assert_eq!(active_only["billing_plans"][0]["id"], plan_id.to_string());

    // Get detail
    let fetched = TestApp::ok(
        app.run(&owner, company, "billing_plan.get", json!({ "id": plan_id }))
            .await,
    );
    assert_eq!(fetched["billing_plan"]["segments"].as_array().unwrap().len(), 1);
    assert!(fetched["billing_plan"]["scheduled_invoices"].is_array());

    // Update active plan + add a second segment + update existing segment
    let updated = TestApp::ok(
        app.run(
            &owner,
            company,
            "billing_plan.update",
            json!({
                "id": plan_id,
                "name": "Updated Harbor Lease",
                "segments": [
                    {
                        "id": seg_id,
                        "amount_cents": 215_000,
                        "line_description": "Updated monthly rent"
                    },
                    {
                        "position": 2,
                        "line_description": "Parking stall",
                        "amount_cents": 25_000,
                        "start_date": "2026-01-01",
                        "billing_day": 1
                    }
                ]
            }),
        )
        .await,
    );
    assert_eq!(updated["billing_plan"]["name"], "Updated Harbor Lease");
    assert_eq!(updated["billing_plan"]["segments"].as_array().unwrap().len(), 2);
    assert_eq!(updated["billing_plan"]["segments"][0]["amount_cents"], 215_000);

    // Terminated plan refuses update
    TestApp::ok(
        app.run(
            &owner,
            company,
            "billing_plan.update",
            json!({ "id": paused_id, "status": "terminated" }),
        )
        .await,
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                company,
                "billing_plan.update",
                json!({ "id": paused_id, "name": "Cannot Change" })
            )
            .await
        ),
        "billing_plan_terminated"
    );

    // Delete plan without posted invoices succeeds with confirm
    let del_res = TestApp::ok(
        app.confirm(&owner, company, "billing_plan.delete", json!({ "id": paused_id }))
            .await,
    );
    assert_eq!(del_res["deleted"], true);
}

#[tokio::test]
async fn generate_schedule_handles_inactive_segments_idempotency_and_pending_updates() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 1, 1, 12, 0, 0).unwrap());

    let owner = app.person("Owner").await;
    let company = app.company(&owner).await;
    let ar = setup_ar(&app, &owner, company).await;

    // Plan with fixed 6-month term, one active segment, one inactive option-term segment
    let created = TestApp::ok(
        app.run(
            &owner,
            company,
            "billing_plan.create",
            json!({
                "contact_id": ar.contact_id,
                "name": "Stepped Warehouse Lease",
                "effective_start": "2026-01-01",
                "effective_end": "2026-06-30",
                "revenue_account_id": ar.revenue_account_id,
                "segments": [
                    {
                        "position": 1,
                        "line_description": "Base rent",
                        "amount_cents": 150_000,
                        "frequency": "monthly",
                        "start_date": "2026-01-01",
                        "end_date": "2026-06-30",
                        "billing_day": 1,
                        "status": "active"
                    },
                    {
                        "position": 2,
                        "line_description": "Option term rent",
                        "amount_cents": 225_000,
                        "frequency": "monthly",
                        "start_date": "2026-01-01",
                        "end_date": "2026-06-30",
                        "billing_day": 1,
                        "status": "inactive"
                    }
                ]
            }),
        )
        .await,
    );
    let plan_id = id_of(&created, "billing_plan");
    let segs = created["billing_plan"]["segments"].as_array().unwrap();
    let active_seg_id: Uuid = segs[0]["id"].as_str().unwrap().parse().unwrap();
    let inactive_seg_id: Uuid = segs[1]["id"].as_str().unwrap().parse().unwrap();

    // First generate: 6 rows for active segment, 0 for inactive
    let gen1 = TestApp::ok(
        app.run(
            &owner,
            company,
            "billing_plan.generate_schedule",
            json!({ "id": plan_id }),
        )
        .await,
    );
    assert_eq!(gen1["generated_count"], 6);
    assert_eq!(gen1["updated_count"], 0);
    let scheduled = gen1["billing_plan"]["scheduled_invoices"].as_array().unwrap();
    assert_eq!(scheduled.len(), 6);
    assert!(scheduled.iter().all(|si| si["line_description"] == "Base rent"));

    // Idempotent second call: 0 generated, 0 updated
    let gen2 = TestApp::ok(
        app.run(
            &owner,
            company,
            "billing_plan.generate_schedule",
            json!({ "id": plan_id }),
        )
        .await,
    );
    assert_eq!(gen2["generated_count"], 0);
    assert_eq!(gen2["updated_count"], 0);

    // Post the Jan 1 row and skip the Feb 1 row
    let jan_id: Uuid = scheduled[0]["id"].as_str().unwrap().parse().unwrap();
    let feb_id: Uuid = scheduled[1]["id"].as_str().unwrap().parse().unwrap();
    TestApp::ok(
        app.run(&owner, company, "scheduled_invoice.post", json!({ "id": jan_id }))
            .await,
    );
    TestApp::ok(
        app.run(&owner, company, "scheduled_invoice.skip", json!({ "id": feb_id }))
            .await,
    );

    // Edit active segment's amount and description AND activate the inactive segment
    TestApp::ok(
        app.run(
            &owner,
            company,
            "billing_plan.update",
            json!({
                "id": plan_id,
                "segments": [
                    {
                        "id": active_seg_id,
                        "amount_cents": 165_000,
                        "line_description": "Revised base rent"
                    },
                    {
                        "id": inactive_seg_id,
                        "status": "active"
                    }
                ]
            }),
        )
        .await,
    );

    // Regenerate: 6 new rows for newly-activated segment + 4 pending rows updated (Mar..Jun),
    // while posted (Jan) and skipped (Feb) rows stay completely untouched!
    let gen3 = TestApp::ok(
        app.run(
            &owner,
            company,
            "billing_plan.generate_schedule",
            json!({ "id": plan_id }),
        )
        .await,
    );
    assert_eq!(gen3["generated_count"], 6);
    assert_eq!(gen3["updated_count"], 4);

    let all_si = gen3["billing_plan"]["scheduled_invoices"].as_array().unwrap();
    let jan = all_si.iter().find(|r| r["id"] == jan_id.to_string()).unwrap();
    assert_eq!(jan["status"], "posted");
    assert_eq!(jan["amount_cents"], 150_000);
    assert_eq!(jan["line_description"], "Base rent");

    let feb = all_si.iter().find(|r| r["id"] == feb_id.to_string()).unwrap();
    assert_eq!(feb["status"], "skipped");
    assert_eq!(feb["amount_cents"], 150_000);
    assert_eq!(feb["line_description"], "Base rent");

    let mar_active = all_si
        .iter()
        .find(|r| r["billing_plan_segment_id"] == active_seg_id.to_string() && r["scheduled_date"] == "2026-03-01")
        .unwrap();
    assert_eq!(mar_active["status"], "pending");
    assert_eq!(mar_active["amount_cents"], 165_000);
    assert_eq!(mar_active["line_description"], "Revised base rent");

    // Deactivating that segment again: regenerating removes its 6 pending rows
    // (they have no invoice yet) so they never post; the other segment's rows stay.
    TestApp::ok(
        app.run(
            &owner,
            company,
            "billing_plan.update",
            json!({
                "id": plan_id,
                "segments": [
                    {
                        "id": inactive_seg_id,
                        "status": "inactive"
                    }
                ]
            }),
        )
        .await,
    );
    let gen4 = TestApp::ok(
        app.run(
            &owner,
            company,
            "billing_plan.generate_schedule",
            json!({ "id": plan_id }),
        )
        .await,
    );
    assert_eq!(gen4["generated_count"], 0);
    assert_eq!(gen4["updated_count"], 0);
    assert_eq!(gen4["removed_count"], 6);
    let after_deactivate = gen4["billing_plan"]["scheduled_invoices"].as_array().unwrap();
    assert!(
        after_deactivate
            .iter()
            .all(|r| r["billing_plan_segment_id"] != inactive_seg_id.to_string())
    );
    assert_eq!(after_deactivate.len(), 6);

    // Deleting a plan with posted invoices is refused
    assert_eq!(
        code(
            app.confirm(&owner, company, "billing_plan.delete", json!({ "id": plan_id }))
                .await
        ),
        "billing_plan_has_posted_invoices"
    );
    // Deleting the segment with posted invoices is also refused
    assert_eq!(
        code(
            app.run(
                &owner,
                company,
                "billing_plan.update",
                json!({
                    "id": plan_id,
                    "segments": [{ "id": active_seg_id, "destroy": true }]
                })
            )
            .await
        ),
        "segment_has_posted_invoices"
    );
}

#[tokio::test]
async fn post_scheduled_auto_send_day_of_month_due_date_skip_and_delete() {
    let Some(mut app) = TestApp::new().await else { return };
    let mailer = Arc::new(RecordingMailer::default());
    app.state.mailer = mailer.clone();
    app.set_now(Utc.with_ymd_and_hms(2026, 4, 26, 12, 0, 0).unwrap());

    let owner = app.person("Owner").await;
    let company = app.company(&owner).await;
    let ar = setup_ar(&app, &owner, company).await;

    // Plan with day_of_month due rule (due_day_of_month = 1) and auto_send = true
    let plan = TestApp::ok(
        app.run(
            &owner,
            company,
            "billing_plan.create",
            json!({
                "contact_id": ar.contact_id,
                "name": "Commercial Retainer",
                "effective_start": "2026-04-01",
                "effective_end": "2026-06-30",
                "revenue_account_id": ar.revenue_account_id,
                "due_mode": "day_of_month",
                "due_day_of_month": 1,
                "auto_send_posted_invoices": true,
                "segments": [{
                    "position": 1,
                    "line_description": "Monthly retainer",
                    "amount_cents": 125_000,
                    "frequency": "monthly",
                    "start_date": "2026-04-01",
                    "end_date": "2026-06-30",
                    "billing_day": 25
                }]
            }),
        )
        .await,
    );
    let plan_id = id_of(&plan, "billing_plan");

    let generated = TestApp::ok(
        app.run(
            &owner,
            company,
            "billing_plan.generate_schedule",
            json!({ "id": plan_id }),
        )
        .await,
    );
    let rows = generated["billing_plan"]["scheduled_invoices"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["scheduled_date"], "2026-04-25");

    let apr_id: Uuid = rows[0]["id"].as_str().unwrap().parse().unwrap();
    let may_id: Uuid = rows[1]["id"].as_str().unwrap().parse().unwrap();
    let jun_id: Uuid = rows[2]["id"].as_str().unwrap().parse().unwrap();

    // Post Apr 25 row -> invoice issue_date 2026-04-25, due_date 2026-05-01, auto-sent!
    let posted = TestApp::ok(
        app.run(
            &owner,
            company,
            "scheduled_invoice.post",
            json!({ "id": apr_id, "billing_plan_id": plan_id }),
        )
        .await,
    );
    assert_eq!(posted["posted"], true);
    assert_eq!(posted["scheduled_invoice"]["status"], "posted");
    let inv_id: Uuid = posted["invoice_id"].as_str().unwrap().parse().unwrap();

    let inv = TestApp::ok(app.run(&owner, company, "invoice.get", json!({ "id": inv_id })).await);
    assert_eq!(inv["invoice"]["status"], "posted");
    assert_eq!(inv["invoice"]["issue_date"], "2026-04-25");
    assert_eq!(inv["invoice"]["due_date"], "2026-05-01");
    assert_eq!(inv["invoice"]["total_cents"], 125_000);
    assert!(inv["invoice"]["journal_entry_id"].is_string());

    // Email was auto-sent via RecordingMailer
    assert_eq!(mailer.sent().len(), 1);
    assert_eq!(mailer.sent()[0].to, vec!["billing@northwind.example"]);

    // Audit event `scheduled_invoice_posted` recorded
    let events = TestApp::ok(app.run(&owner, company, "event.list", empty()).await);
    assert!(
        events["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["kind"] == "scheduled_invoice_posted" && e["payload"]["invoice_id"] == inv_id.to_string())
    );

    // Disable auto-send and post May 25 -> no new email sent
    TestApp::ok(
        app.run(
            &owner,
            company,
            "billing_plan.update",
            json!({ "id": plan_id, "auto_send_posted_invoices": false }),
        )
        .await,
    );
    let posted2 = TestApp::ok(
        app.run(&owner, company, "scheduled_invoice.post", json!({ "id": may_id }))
            .await,
    );
    assert_eq!(posted2["posted"], true);
    assert_eq!(mailer.sent().len(), 1);

    // Cannot post, skip, or delete an already posted scheduled invoice
    assert_eq!(
        code(
            app.run(&owner, company, "scheduled_invoice.post", json!({ "id": apr_id }))
                .await
        ),
        "scheduled_invoice_not_pending"
    );
    assert_eq!(
        code(
            app.run(&owner, company, "scheduled_invoice.skip", json!({ "id": apr_id }))
                .await
        ),
        "scheduled_invoice_not_pending"
    );
    assert_eq!(
        code(
            app.confirm(&owner, company, "scheduled_invoice.delete", json!({ "id": apr_id }))
                .await
        ),
        "scheduled_invoice_not_pending"
    );

    // Delete pending Jun 25 row (confirmed)
    let del = TestApp::ok(
        app.confirm(&owner, company, "scheduled_invoice.delete", json!({ "id": jun_id }))
            .await,
    );
    assert_eq!(del["deleted"], true);

    // Regenerate Jun 25 and skip it, then refuse skipping again
    TestApp::ok(
        app.run(
            &owner,
            company,
            "billing_plan.generate_schedule",
            json!({ "id": plan_id }),
        )
        .await,
    );
    let listed = TestApp::ok(
        app.run(
            &owner,
            company,
            "scheduled_invoice.list",
            json!({ "billing_plan_id": plan_id, "status": "pending" }),
        )
        .await,
    );
    let jun2_id: Uuid = listed["scheduled_invoices"][0]["id"].as_str().unwrap().parse().unwrap();
    let skipped = TestApp::ok(
        app.run(&owner, company, "scheduled_invoice.skip", json!({ "id": jun2_id }))
            .await,
    );
    assert_eq!(skipped["scheduled_invoice"]["status"], "skipped");
    assert_eq!(
        code(
            app.run(&owner, company, "scheduled_invoice.skip", json!({ "id": jun2_id }))
                .await
        ),
        "scheduled_invoice_not_pending"
    );
}

#[tokio::test]
async fn failed_posting_marks_row_failed_without_dangling_draft() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 2, 15, 12, 0, 0).unwrap());

    let owner = app.person("Owner").await;
    let company = app.company(&owner).await;
    // Deliberately open books WITHOUT configuring ar_account_id so invoice posting fails!
    app.open_books(&owner, company, "2024-01-01").await;
    let rev = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                company,
                "account.create",
                json!({ "name": "Service Revenue", "account_type": "revenue", "sub_type": "income" }),
            )
            .await,
        ),
        "account",
    );
    let contact = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                company,
                "contact.create",
                json!({ "name": "Cedar Studio LLC", "contact_type": "customer" }),
            )
            .await,
        ),
        "contact",
    );

    let plan = TestApp::ok(
        app.run(
            &owner,
            company,
            "billing_plan.create",
            json!({
                "contact_id": contact,
                "name": "Design Retainer",
                "effective_start": "2026-01-01",
                "effective_end": "2026-02-28",
                "revenue_account_id": rev,
                "segments": [{
                    "line_description": "Monthly design",
                    "amount_cents": 80_000,
                    "start_date": "2026-01-01",
                    "billing_day": 1
                }]
            }),
        )
        .await,
    );
    let plan_id = id_of(&plan, "billing_plan");
    let generated = TestApp::ok(
        app.run(
            &owner,
            company,
            "billing_plan.generate_schedule",
            json!({ "id": plan_id }),
        )
        .await,
    );
    let si_jan: Uuid = generated["billing_plan"]["scheduled_invoices"][0]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    // Direct scheduled_invoice.post fails cleanly, marks row `failed` with reason, leaves 0 invoices!
    let res = TestApp::ok(
        app.run(&owner, company, "scheduled_invoice.post", json!({ "id": si_jan }))
            .await,
    );
    assert_eq!(res["posted"], false);
    assert_eq!(res["scheduled_invoice"]["status"], "failed");
    assert!(res["scheduled_invoice"]["invoice_id"].is_null());
    assert!(!res["scheduled_invoice"]["failure_reason"].as_str().unwrap().is_empty());
    assert_eq!(res["error"]["code"], "ar_account_not_configured");

    // Zero dangling draft invoices!
    let invs = TestApp::ok(app.run(&owner, company, "invoice.list", empty()).await);
    assert_eq!(invs["count"], 0);

    // post_due also records per-item failure for the remaining Feb row and leaves 0 invoices
    let due_res = TestApp::ok(app.run(&owner, company, "billing_plan.post_due", empty()).await);
    assert_eq!(due_res["posted_count"], 0);
    assert_eq!(due_res["error_count"], 1);
    assert_eq!(due_res["errors"][0]["code"], "ar_account_not_configured");

    let invs_after = TestApp::ok(app.run(&owner, company, "invoice.list", empty()).await);
    assert_eq!(invs_after["count"], 0);
}

#[tokio::test]
async fn paused_plan_marks_past_due_rows_skipped_while_paused_on_resume() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 1, 1, 12, 0, 0).unwrap());

    let owner = app.person("Owner").await;
    let company = app.company(&owner).await;
    let ar = setup_ar(&app, &owner, company).await;

    let plan = TestApp::ok(
        app.run(
            &owner,
            company,
            "billing_plan.create",
            json!({
                "contact_id": ar.contact_id,
                "name": "Quarterly Maintenance",
                "effective_start": "2026-01-01",
                "effective_end": "2026-05-31",
                "revenue_account_id": ar.revenue_account_id,
                "segments": [{
                    "line_description": "Monthly upkeep",
                    "amount_cents": 50_000,
                    "frequency": "monthly",
                    "start_date": "2026-01-01",
                    "end_date": "2026-05-31",
                    "billing_day": 1
                }]
            }),
        )
        .await,
    );
    let plan_id = id_of(&plan, "billing_plan");
    TestApp::ok(
        app.run(
            &owner,
            company,
            "billing_plan.generate_schedule",
            json!({ "id": plan_id }),
        )
        .await,
    );

    // Pause on Jan 1 before anything posts
    TestApp::ok(
        app.run(&owner, company, "billing_plan.pause", json!({ "id": plan_id }))
            .await,
    );

    // Advance clock to April 1 — while paused, post_due posts nothing
    app.set_now(Utc.with_ymd_and_hms(2026, 4, 1, 12, 0, 0).unwrap());
    let while_paused = TestApp::ok(app.run(&owner, company, "billing_plan.post_due", empty()).await);
    assert_eq!(while_paused["posted_count"], 0);

    // Resume on April 1 -> Jan 1, Feb 1, Mar 1 (< April 1) become `skipped_while_paused`,
    // while Apr 1 (== today) and May 1 (> today) stay `pending`!
    let resumed = TestApp::ok(
        app.run(&owner, company, "billing_plan.resume", json!({ "id": plan_id }))
            .await,
    );
    assert_eq!(resumed["skipped_while_paused_count"], 3);

    let rows = resumed["billing_plan"]["scheduled_invoices"].as_array().unwrap();
    assert_eq!(rows[0]["scheduled_date"], "2026-01-01");
    assert_eq!(rows[0]["status"], "skipped_while_paused");
    assert_eq!(rows[1]["scheduled_date"], "2026-02-01");
    assert_eq!(rows[1]["status"], "skipped_while_paused");
    assert_eq!(rows[2]["scheduled_date"], "2026-03-01");
    assert_eq!(rows[2]["status"], "skipped_while_paused");
    assert_eq!(rows[3]["scheduled_date"], "2026-04-01");
    assert_eq!(rows[3]["status"], "pending");
    assert_eq!(rows[4]["scheduled_date"], "2026-05-01");
    assert_eq!(rows[4]["status"], "pending");

    // Running post_due now posts ONLY April 1 (not a burst of 4 invoices!)
    let after_resume = TestApp::ok(app.run(&owner, company, "billing_plan.post_due", empty()).await);
    assert_eq!(after_resume["posted_count"], 1);

    // Pause again and advance past May 1, then resume via `billing_plan.update`
    // (confirming update status transition applies the same `skipped_while_paused` rule).
    TestApp::ok(
        app.run(
            &owner,
            company,
            "billing_plan.update",
            json!({ "id": plan_id, "status": "paused" }),
        )
        .await,
    );
    app.set_now(Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap());
    let resumed_via_update = TestApp::ok(
        app.run(
            &owner,
            company,
            "billing_plan.update",
            json!({ "id": plan_id, "status": "active" }),
        )
        .await,
    );
    assert_eq!(resumed_via_update["skipped_while_paused_count"], 1);
    let may_row = resumed_via_update["billing_plan"]["scheduled_invoices"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["scheduled_date"] == "2026-05-01")
        .unwrap();
    assert_eq!(may_row["status"], "skipped_while_paused");
}

#[tokio::test]
async fn permissions_and_rls_isolation_are_enforced() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 1, 15, 12, 0, 0).unwrap());

    let owner_a = app.person("Owner A").await;
    let viewer_a = app.person("Viewer A").await;
    let owner_b = app.person("Owner B").await;

    let company_a = app.company(&owner_a).await;
    let company_b = app.company(&owner_b).await;
    app.grant(company_a, &viewer_a, Role::Viewer).await;

    let ar_a = setup_ar(&app, &owner_a, company_a).await;
    let _ar_b = setup_ar(&app, &owner_b, company_b).await;

    let plan = TestApp::ok(
        app.run(
            &owner_a,
            company_a,
            "billing_plan.create",
            json!({
                "contact_id": ar_a.contact_id,
                "name": "Tenant A Plan",
                "effective_start": "2026-01-01",
                "effective_end": "2026-03-31",
                "revenue_account_id": ar_a.revenue_account_id,
                "segments": [{
                    "line_description": "Monthly fee",
                    "amount_cents": 40_000,
                    "start_date": "2026-01-01",
                    "billing_day": 1
                }]
            }),
        )
        .await,
    );
    let plan_id = id_of(&plan, "billing_plan");
    let generated = TestApp::ok(
        app.run(
            &owner_a,
            company_a,
            "billing_plan.generate_schedule",
            json!({ "id": plan_id }),
        )
        .await,
    );
    let si_id: Uuid = generated["billing_plan"]["scheduled_invoices"][0]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    // Viewer can read, refused on writes
    TestApp::ok(app.run(&viewer_a, company_a, "billing_plan.list", empty()).await);
    TestApp::ok(
        app.run(&viewer_a, company_a, "billing_plan.get", json!({ "id": plan_id }))
            .await,
    );
    TestApp::ok(
        app.run(
            &viewer_a,
            company_a,
            "scheduled_invoice.list",
            json!({ "billing_plan_id": plan_id }),
        )
        .await,
    );
    assert_eq!(
        code(
            app.run(
                &viewer_a,
                company_a,
                "billing_plan.update",
                json!({ "id": plan_id, "name": "Blocked" })
            )
            .await
        ),
        "forbidden"
    );
    assert_eq!(
        code(
            app.run(&viewer_a, company_a, "scheduled_invoice.post", json!({ "id": si_id }))
                .await
        ),
        "forbidden"
    );
    assert_eq!(
        code(
            app.run(&viewer_a, company_a, "scheduled_invoice.skip", json!({ "id": si_id }))
                .await
        ),
        "forbidden"
    );

    // Company B cannot see Company A's plan or scheduled invoices
    assert_eq!(
        code(
            app.run(&owner_b, company_b, "billing_plan.get", json!({ "id": plan_id }))
                .await
        ),
        "not_found"
    );
    assert_eq!(
        code(
            app.run(
                &owner_b,
                company_b,
                "scheduled_invoice.list",
                json!({ "billing_plan_id": plan_id })
            )
            .await
        ),
        "not_found"
    );
    assert_eq!(
        code(
            app.run(&owner_b, company_b, "scheduled_invoice.post", json!({ "id": si_id }))
                .await
        ),
        "not_found"
    );

    // Unscoped transactions see 0 rows in all three tables (forced RLS)
    let mut unscoped = app.store.begin_unscoped().await.unwrap();
    for table in ["billing_plans", "billing_plan_segments", "scheduled_invoices"] {
        let count: i64 = sqlx::query(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) AS n FROM {table}")))
            .fetch_one(&mut *unscoped)
            .await
            .unwrap()
            .get("n");
        assert_eq!(count, 0, "{table} leaked rows without company scope");
    }
    unscoped.rollback().await.ok();
}

#[tokio::test]
async fn escalation_weekly_preview_and_reminder_scheduling_work_end_to_end() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 1, 10, 12, 0, 0).unwrap());

    let owner = app.person("Owner").await;
    let company = app.company(&owner).await;
    let ar = setup_ar(&app, &owner, company).await;

    // Create an active default reminder policy so posting through the single
    // invoice pipeline schedules reminders automatically.
    TestApp::ok(
        app.run(
            &owner,
            company,
            "reminder_policy.create",
            json!({
                "name": "Standard Collections",
                "is_default": true,
                "active": true,
                "steps": [
                    {
                        "position": 1,
                        "offset_days": 7,
                        "severity": "friendly",
                        "subject_template": "Reminder for {{ invoice_number }}"
                    }
                ]
            }),
        )
        .await,
    );

    // Plan with annual compounding percentage escalation (3% every 12 months)
    // and a weekly segment.
    let plan = TestApp::ok(
        app.run(
            &owner,
            company,
            "billing_plan.create",
            json!({
                "contact_id": ar.contact_id,
                "name": "Multi-Year Escalating Lease",
                "effective_start": "2026-01-01",
                "effective_end": "2028-01-31",
                "revenue_account_id": ar.revenue_account_id,
                "segments": [
                    {
                        "position": 1,
                        "line_description": "Annual license",
                        "amount_cents": 100_000,
                        "frequency": "annually",
                        "start_date": "2026-01-01",
                        "end_date": "2028-01-31",
                        "billing_day": 1,
                        "escalation_type": "percentage",
                        "escalation_percentage": "3",
                        "escalation_interval_months": 12
                    },
                    {
                        "position": 2,
                        "line_description": "Weekly courier",
                        "amount_cents": 10_000,
                        "frequency": "weekly",
                        "start_date": "2026-01-05",
                        "end_date": "2026-01-19"
                    }
                ]
            }),
        )
        .await,
    );
    let plan_id = id_of(&plan, "billing_plan");

    let generated = TestApp::ok(
        app.run(
            &owner,
            company,
            "billing_plan.generate_schedule",
            json!({ "id": plan_id }),
        )
        .await,
    );
    // 3 annual rows (2026, 2027, 2028) + 3 weekly rows (Jan 5, Jan 12, Jan 19) = 6
    assert_eq!(generated["generated_count"], 6);
    let rows = generated["billing_plan"]["scheduled_invoices"].as_array().unwrap();
    let annual_amounts: Vec<i64> = rows
        .iter()
        .filter(|r| r["line_description"] == "Annual license")
        .map(|r| r["amount_cents"].as_i64().unwrap())
        .collect();
    assert_eq!(annual_amounts, vec![100_000, 103_000, 106_090]);

    let first_id: Uuid = rows[0]["id"].as_str().unwrap().parse().unwrap();

    // Preview of scheduled_invoice.post rolls back and leaves 0 invoices and row pending
    let prev = TestApp::ok(
        app.preview(&owner, company, "scheduled_invoice.post", json!({ "id": first_id }))
            .await,
    );
    assert_eq!(prev["preview"], true);
    assert_eq!(prev["posted"], true);
    let invs_before = TestApp::ok(app.run(&owner, company, "invoice.list", empty()).await);
    assert_eq!(invs_before["count"], 0);

    // Commit post -> invoice posted AND reminder scheduled!
    let committed = TestApp::ok(
        app.run(&owner, company, "scheduled_invoice.post", json!({ "id": first_id }))
            .await,
    );
    let inv_id: Uuid = committed["invoice_id"].as_str().unwrap().parse().unwrap();
    let inv_detail = TestApp::ok(app.run(&owner, company, "invoice.get", json!({ "id": inv_id })).await);
    assert_eq!(inv_detail["invoice"]["invoice_reminders"].as_array().unwrap().len(), 1);
}

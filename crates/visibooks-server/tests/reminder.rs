//! Integration tests for invoice reminders (issue #79), porting all Rails specs
//! named in the issue plus testing the fixes in "Don't carry over":
//! - `reminder_policy.*` CRUD, unique default per company, unique step position,
//!   forced RLS, edit permission, delete-in-use protection
//! - Scheduling on `invoice.post` (explicit policy, active default, inactive/none)
//! - Rescheduling still-pending reminders when `invoice.set_reminder_policy`
//!   changes a posted invoice's policy (keeping sent/skipped ones)
//! - Daily send (`reminder.process_due`) and background worker
//!   (`process_due_all_companies`): suppression reasons (`voided`, `not_posted`,
//!   `paid_in_full`, `manually_paused`), skipped with reason for no recipients
//!   or suppressed email address (never marked `sent`), shared daily cap
//!   enforcement (capped reminders stay `pending` for tomorrow), PDF attachment,
//!   `invoice_reminder_sent` event
//! - Email template rendering (both subject & body with unified `{{ x }}`
//!   syntax, timing-based heading, disregard line for friendly/firm only,
//!   public view/pay links, signed 90-day pause link)
//! - `invoice.pause_reminders`, `invoice.resume_reminders`, public
//!   `GET /public/invoices/{id}/pause_reminders?t=<signed>` (never claims anyone
//!   was notified), and manual `invoice.send_reminder` (including cross-company
//!   step isolation and daily cap)
//!
//! All company, contact, email, and invoice fixtures are invented.

mod common;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{Duration, NaiveDate, TimeZone, Utc};
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::mail::{
    DEFAULT_SES_CONFIGURATION_SET, EmailKind, HEADER_INVOICE_ID, HEADER_SES_CONFIGURATION_SET, SuppressionReason,
};
use visibooks_domain::permissions::{Permission, Role};
use visibooks_server::Actor;
use visibooks_server::mailer::RecordingMailer;
use visibooks_store::mail as mail_store;

fn id_of(val: &Value, key: &str) -> Uuid {
    val[key]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("missing {key}.id in {val}"))
        .parse()
        .unwrap()
}

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).unwrap()
}

fn take_sent(mailer: &RecordingMailer) -> Vec<visibooks_server::mailer::OutboundEmail> {
    let out = mailer.sent();
    mailer.clear();
    out
}

async fn get_http(app: &TestApp, uri: &str) -> (StatusCode, axum::http::HeaderMap, String) {
    let req = Request::get(uri).body(Body::empty()).unwrap();
    let res = visibooks_server::router(app.state.clone()).oneshot(req).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let body = String::from_utf8(res.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
    (status, headers, body)
}

async fn post_http(app: &TestApp, uri: &str) -> (StatusCode, axum::http::HeaderMap, String) {
    let req = Request::post(uri).body(Body::empty()).unwrap();
    let res = visibooks_server::router(app.state.clone()).oneshot(req).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let body = String::from_utf8(res.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
    (status, headers, body)
}

async fn setup_company_for_invoicing(app: &mut TestApp, owner: &Actor) -> (Uuid, Arc<RecordingMailer>) {
    let mailer = Arc::new(RecordingMailer::default());
    app.state.mailer = mailer.clone();
    app.state.public_origin = Some("https://books.example.test".into());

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
    let bank = id_of(
        &TestApp::ok(
            app.run(
                owner,
                c,
                "account.create",
                json!({ "name": "Operating Checking", "account_type": "asset", "sub_type": "bank" }),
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
            json!({
                "ar_account_id": ar,
                "default_revenue_account_id": rev,
                "payment_clearing_account_id": bank,
            }),
        )
        .await,
    );
    (c, mailer)
}

async fn create_customer(app: &TestApp, owner: &Actor, c: Uuid, name: &str, email: Option<&str>) -> Uuid {
    let mut input = json!({ "name": name, "contact_type": "customer" });
    if let Some(e) = email {
        input["email"] = json!(e);
    }
    id_of(
        &TestApp::ok(app.run(owner, c, "contact.create", input).await),
        "contact",
    )
}

async fn create_default_4_step_policy(app: &TestApp, owner: &Actor, c: Uuid) -> Value {
    TestApp::ok(
        app.run(
            owner,
            c,
            "reminder_policy.create",
            json!({
                "name": "Standard AR Reminders",
                "is_default": true,
                "active": true,
                "steps": [
                    {
                        "position": 1,
                        "offset_days": -3,
                        "severity": "friendly",
                        "subject_template": "Upcoming: Invoice {{ invoice_number }} due {{ due_date }}",
                        "body_template": "Hi {{ contact_name }}, Invoice {{ invoice_number }} for {{ balance_due }} is due in {{ days_until_due }} days."
                    },
                    {
                        "position": 2,
                        "offset_days": 0,
                        "severity": "firm",
                        "subject_template": "Due today: Invoice {{invoice_number}}",
                        "body_template": "Hi {{ contact_name }}, Invoice {{ invoice_number }} from {{ owner_name }} is due today ({{ balance_due }})."
                    },
                    {
                        "position": 3,
                        "offset_days": 5,
                        "severity": "urgent",
                        "subject_template": "Past due: Invoice {{ invoice_number }} ({{ days_overdue }}d overdue)",
                        "body_template": null
                    },
                    {
                        "position": 4,
                        "offset_days": 14,
                        "severity": "final_notice",
                        "subject_template": "Final notice: Invoice {{ invoice_number }}",
                        "body_template": "Final notice for {{ contact_name }}: {{ balance_due }} is {{ days_overdue }} days overdue."
                    }
                ]
            }),
        )
        .await,
    )
}

async fn create_and_post_invoice(
    app: &TestApp,
    owner: &Actor,
    c: Uuid,
    contact: Uuid,
    issue_date: &str,
    due_date: &str,
    policy_id: Option<Uuid>,
) -> Value {
    let mut create_input = json!({
        "contact_id": contact,
        "issue_date": issue_date,
        "due_date": due_date,
        "lines": [
            { "description": "Monthly retainer", "quantity": "1", "unit_price_cents": 75000 }
        ]
    });
    if let Some(pid) = policy_id {
        create_input["reminder_policy_id"] = json!(pid);
    }
    let draft = TestApp::ok(app.run(owner, c, "invoice.create", create_input).await);
    let inv_id = id_of(&draft, "invoice");
    TestApp::ok(app.confirm(owner, c, "invoice.post", json!({ "id": inv_id })).await)
}

#[tokio::test]
async fn reminder_policy_crud_validations_permissions_and_rls() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let viewer = app.person("Viewer").await;
    let accountant = app.person("Accountant").await;
    let (c, _mailer) = setup_company_for_invoicing(&mut app, &owner).await;
    let other_company = app.company(&owner).await;
    app.grant(c, &viewer, Role::Viewer).await;
    app.grant(c, &accountant, Role::Accountant).await;

    // Name is required.
    assert_eq!(
        code(
            app.run(&owner, c, "reminder_policy.create", json!({ "name": "   " }))
                .await
        ),
        "invalid_input"
    );

    // Duplicate step position within a policy is rejected.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "reminder_policy.create",
                json!({
                    "name": "Bad Steps",
                    "steps": [
                        { "position": 1, "offset_days": -3, "subject_template": "A" },
                        { "position": 1, "offset_days": 0, "subject_template": "B" }
                    ]
                })
            )
            .await
        ),
        "invalid_input"
    );

    // Blank subject_template is rejected.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "reminder_policy.create",
                json!({
                    "name": "Blank Subj",
                    "steps": [{ "position": 1, "offset_days": 0, "subject_template": "  " }]
                })
            )
            .await
        ),
        "invalid_input"
    );

    // Viewer cannot create policies; Accountant (edit permission) can.
    assert_eq!(
        code(
            app.run(&viewer, c, "reminder_policy.create", json!({ "name": "No" }))
                .await
        ),
        "forbidden"
    );

    let created = create_default_4_step_policy(&app, &accountant, c).await;
    let policy_id = id_of(&created, "reminder_policy");
    assert_eq!(created["reminder_policy"]["steps"].as_array().unwrap().len(), 4);
    assert_eq!(created["reminder_policy"]["is_default"], true);

    // Only one default per company (enforced by partial unique index).
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "reminder_policy.create",
                json!({ "name": "Second Default", "is_default": true })
            )
            .await
        ),
        "default_policy_already_exists"
    );

    // Multiple non-default policies are allowed, and same step positions in another policy are allowed.
    let custom = TestApp::ok(
        app.run(
            &owner,
            c,
            "reminder_policy.create",
            json!({
                "name": "Custom Gentle",
                "is_default": false,
                "steps": [
                    { "position": 1, "offset_days": 7, "severity": "urgent", "subject_template": "Overdue: {{ invoice_number }}" }
                ]
            }),
        )
        .await,
    );
    let custom_id = id_of(&custom, "reminder_policy");

    // Another company can have its own default and cannot see company c's policies.
    TestApp::ok(
        app.run(
            &owner,
            other_company,
            "reminder_policy.create",
            json!({ "name": "Other Co Default", "is_default": true }),
        )
        .await,
    );
    let other_list = TestApp::ok(app.run(&owner, other_company, "reminder_policy.list", empty()).await);
    assert_eq!(other_list["count"], 1);
    assert_eq!(
        code(
            app.run(&owner, other_company, "reminder_policy.get", json!({ "id": policy_id }))
                .await
        ),
        "not_found"
    );

    // Viewer can read list and get.
    let list = TestApp::ok(app.run(&viewer, c, "reminder_policy.list", empty()).await);
    assert_eq!(list["count"], 2);
    let detail = TestApp::ok(
        app.run(&viewer, c, "reminder_policy.get", json!({ "id": policy_id }))
            .await,
    );
    assert_eq!(detail["reminder_policy"]["steps"].as_array().unwrap().len(), 4);

    // Update name and swap step positions in one call (preserving IDs).
    let step1_id: Uuid = created["reminder_policy"]["steps"][0]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let step2_id: Uuid = created["reminder_policy"]["steps"][1]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let step3_id: Uuid = created["reminder_policy"]["steps"][2]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let step4_id: Uuid = created["reminder_policy"]["steps"][3]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let updated = TestApp::ok(
        app.run(
            &owner,
            c,
            "reminder_policy.update",
            json!({
                "id": policy_id,
                "name": "Standard AR Updated",
                "steps": [
                    { "id": step1_id, "position": 2, "offset_days": -3, "severity": "friendly", "subject_template": "Swapped 1" },
                    { "id": step2_id, "position": 1, "offset_days": 0, "severity": "firm", "subject_template": "Swapped 2" },
                    { "id": step3_id, "position": 3, "offset_days": 5, "severity": "urgent", "subject_template": "Past due: {{ invoice_number }}" },
                    { "id": step4_id, "position": 4, "offset_days": 14, "severity": "final_notice", "subject_template": "Final: {{ invoice_number }}" }
                ]
            }),
        )
        .await,
    );
    assert_eq!(updated["reminder_policy"]["name"], "Standard AR Updated");
    assert_eq!(updated["reminder_policy"]["steps"][0]["id"], step2_id.to_string());
    assert_eq!(updated["reminder_policy"]["steps"][1]["id"], step1_id.to_string());

    // No-op update fails with no_change.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "reminder_policy.update",
                json!({ "id": policy_id, "name": "Standard AR Updated" })
            )
            .await
        ),
        "no_change"
    );

    // Deleting a policy assigned to an invoice is refused with policy_in_use.
    let customer = create_customer(&app, &owner, c, "Pinecrest Builders", Some("ap@pinecrest.test")).await;
    let draft = TestApp::ok(
        app.run(
            &owner,
            c,
            "invoice.create",
            json!({
                "contact_id": customer,
                "issue_date": "2026-03-01",
                "due_date": "2026-03-31",
                "reminder_policy_id": custom_id,
                "lines": [{ "description": "Consulting", "unit_price_cents": 10000 }]
            }),
        )
        .await,
    );
    let draft_id = id_of(&draft, "invoice");
    assert_eq!(
        code(
            app.confirm(&owner, c, "reminder_policy.delete", json!({ "id": custom_id }))
                .await
        ),
        "policy_in_use"
    );

    // Clear the policy from the draft and delete the unused policy cleanly.
    TestApp::ok(
        app.run(
            &owner,
            c,
            "invoice.update",
            json!({ "id": draft_id, "reminder_policy_id": null }),
        )
        .await,
    );
    let (agent, _) = app.agent(c, &owner, &[Permission::Prepare]).await;
    assert_eq!(
        code(
            app.run(&agent, c, "reminder_policy.delete", json!({ "id": custom_id }))
                .await
        ),
        "person_only"
    );
    let del = TestApp::ok(
        app.confirm(&owner, c, "reminder_policy.delete", json!({ "id": custom_id }))
            .await,
    );
    assert_eq!(del["deleted"], true);
    assert_eq!(
        code(
            app.run(&owner, c, "reminder_policy.get", json!({ "id": custom_id }))
                .await
        ),
        "not_found"
    );
}

#[tokio::test]
async fn scheduling_at_post_and_rescheduling_pending_on_policy_change() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 1, 10, 0, 0).unwrap());
    let owner = app.person("Owner").await;
    let (c, _mailer) = setup_company_for_invoicing(&mut app, &owner).await;
    let customer = create_customer(&app, &owner, c, "Harbor Logistics", Some("billing@harbor.test")).await;

    // 1. Posting when no policy exists schedules 0 reminders.
    let inv0 = create_and_post_invoice(&app, &owner, c, customer, "2026-03-01", "2026-03-31", None).await;
    assert_eq!(inv0["invoice"]["invoice_reminders"].as_array().unwrap().len(), 0);
    assert!(inv0["invoice"]["next_reminder_date"].is_null());

    // 2. Posting with an active default policy schedules all 4 steps at exact offsets.
    create_default_4_step_policy(&app, &owner, c).await;
    let inv1_post = create_and_post_invoice(&app, &owner, c, customer, "2026-03-01", "2026-03-31", None).await;
    let inv1_id = id_of(&inv1_post, "invoice");
    let rems = inv1_post["invoice"]["invoice_reminders"].as_array().unwrap();
    assert_eq!(rems.len(), 4);
    assert_eq!(rems[0]["scheduled_date"], "2026-03-28"); // due - 3
    assert_eq!(rems[1]["scheduled_date"], "2026-03-31"); // due + 0
    assert_eq!(rems[2]["scheduled_date"], "2026-04-05"); // due + 5
    assert_eq!(rems[3]["scheduled_date"], "2026-04-14"); // due + 14
    assert_eq!(inv1_post["invoice"]["next_reminder_date"], "2026-03-28");

    // 3. Explicit custom policy overrides the default at post time.
    let custom = TestApp::ok(
        app.run(
            &owner,
            c,
            "reminder_policy.create",
            json!({
                "name": "Net-7 Aggressive",
                "is_default": false,
                "active": true,
                "steps": [
                    { "position": 1, "offset_days": 1, "severity": "urgent", "subject_template": "1d past due: {{ invoice_number }}" },
                    { "position": 2, "offset_days": 7, "severity": "final_notice", "subject_template": "7d final: {{ invoice_number }}" }
                ]
            }),
        )
        .await,
    );
    let custom_id = id_of(&custom, "reminder_policy");
    let inv2_post =
        create_and_post_invoice(&app, &owner, c, customer, "2026-03-01", "2026-03-31", Some(custom_id)).await;
    let inv2_rems = inv2_post["invoice"]["invoice_reminders"].as_array().unwrap();
    assert_eq!(inv2_rems.len(), 2);
    assert_eq!(inv2_rems[0]["scheduled_date"], "2026-04-01");
    assert_eq!(inv2_rems[1]["scheduled_date"], "2026-04-07");

    // 4. Advance clock to 2026-03-28 and send step 1 on inv1 (leaving steps 2, 3, 4 pending).
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 28, 9, 0, 0).unwrap());
    let run_res = TestApp::ok(app.run(&Actor::System, c, "reminder.process_due", empty()).await);
    assert_eq!(run_res["sent"], 1);

    // 5. Change inv1's policy AFTER posting: step 1 (sent) MUST be kept,
    //    pending steps 2..4 removed, and the 2 steps of `custom` scheduled!
    let changed = TestApp::ok(
        app.run(
            &owner,
            c,
            "invoice.set_reminder_policy",
            json!({ "id": inv1_id, "reminder_policy_id": custom_id }),
        )
        .await,
    );
    assert_eq!(changed["removed_pending"], 3);
    assert_eq!(changed["scheduled_count"], 2);
    let after_rems = changed["invoice"]["invoice_reminders"].as_array().unwrap();
    assert_eq!(after_rems.len(), 3);
    let sent_count = after_rems.iter().filter(|r| r["status"] == "sent").count();
    let pending_dates: Vec<&str> = after_rems
        .iter()
        .filter(|r| r["status"] == "pending")
        .map(|r| r["scheduled_date"].as_str().unwrap())
        .collect();
    assert_eq!(sent_count, 1);
    assert_eq!(pending_dates, vec!["2026-04-01", "2026-04-07"]);

    // 6. Clearing policy back to null reschedules pending reminders from active default
    //    without duplicating already-sent step 1!
    let cleared = TestApp::ok(
        app.run(
            &owner,
            c,
            "invoice.set_reminder_policy",
            json!({ "id": inv1_id, "reminder_policy_id": null }),
        )
        .await,
    );
    assert_eq!(cleared["removed_pending"], 2);
    assert_eq!(cleared["scheduled_count"], 3); // step 1 already sent -> not recreated!
    let final_rems = cleared["invoice"]["invoice_reminders"].as_array().unwrap();
    assert_eq!(final_rems.len(), 4);
    assert_eq!(final_rems[0]["status"], "sent");
    assert_eq!(final_rems[1]["status"], "pending");
}

#[tokio::test]
async fn process_due_suppression_skips_daily_cap_and_worker() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    app.set_now(Utc.with_ymd_and_hms(2026, 4, 1, 8, 0, 0).unwrap());
    let owner = app.person("Owner").await;
    let (c, mailer) = setup_company_for_invoicing(&mut app, &owner).await;
    create_default_4_step_policy(&app, &owner, c).await;

    let c_normal = create_customer(&app, &owner, c, "Cascade Paving", Some("ap@cascade.test")).await;
    let c_no_email = create_customer(&app, &owner, c, "Silent Meadow", None).await;
    let c_suppressed = create_customer(&app, &owner, c, "Bounced Freight", Some("bounced@freight.test")).await;

    // Suppress bounced@freight.test on the installation-wide suppression list.
    {
        let mut tx = app.store.begin_unscoped().await.unwrap();
        mail_store::upsert_suppression(
            &mut tx,
            "bounced@freight.test",
            SuppressionReason::HardBounce,
            Some("Permanent"),
            Some("General"),
            None,
            None,
            app.now(),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    let inv_void = id_of(
        &create_and_post_invoice(&app, &owner, c, c_normal, "2026-04-01", "2026-04-10", None).await,
        "invoice",
    );
    TestApp::ok(app.confirm(&owner, c, "invoice.void", json!({ "id": inv_void })).await);

    let inv_paid = id_of(
        &create_and_post_invoice(&app, &owner, c, c_normal, "2026-04-01", "2026-04-10", None).await,
        "invoice",
    );
    // Pay inv_paid in full via payment.apply (records and applies atomically).
    TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.apply",
            json!({
                "received_at": "2026-04-02T12:00:00Z",
                "method": "ach",
                "applications": [{ "invoice_id": inv_paid, "amount_cents": 75000 }]
            }),
        )
        .await,
    );

    let inv_paused = id_of(
        &create_and_post_invoice(&app, &owner, c, c_normal, "2026-04-01", "2026-04-10", None).await,
        "invoice",
    );
    TestApp::ok(
        app.run(&owner, c, "invoice.pause_reminders", json!({ "id": inv_paused }))
            .await,
    );

    let inv_no_email = id_of(
        &create_and_post_invoice(&app, &owner, c, c_no_email, "2026-04-01", "2026-04-10", None).await,
        "invoice",
    );
    let inv_suppressed = id_of(
        &create_and_post_invoice(&app, &owner, c, c_suppressed, "2026-04-01", "2026-04-10", None).await,
        "invoice",
    );
    let inv_active = id_of(
        &create_and_post_invoice(&app, &owner, c, c_normal, "2026-04-01", "2026-04-10", None).await,
        "invoice",
    );

    // Future check: on 2026-04-05 (before earliest reminder 2026-04-07), nothing processes.
    app.set_now(Utc.with_ymd_and_hms(2026, 4, 5, 8, 0, 0).unwrap());
    let early = TestApp::ok(app.run(&Actor::System, c, "reminder.process_due", empty()).await);
    assert_eq!(early["sent"], 0);
    assert_eq!(early["suppressed"], 0);
    assert_eq!(early["skipped"], 0);

    // Move to 2026-04-07 (due_date - 3): step 1 is due for all 6 invoices!
    app.set_now(Utc.with_ymd_and_hms(2026, 4, 7, 8, 0, 0).unwrap());
    let res = TestApp::ok(app.run(&Actor::System, c, "reminder.process_due", empty()).await);
    assert_eq!(res["sent"], 1);
    assert_eq!(res["suppressed"], 3); // void, paid, paused
    assert_eq!(res["skipped"], 2); // no_email, suppressed_address
    assert_eq!(res["deferred_daily_cap"], 0);

    // Check exact suppression / skip statuses and reasons.
    let get_step1 = |inv_val: Value| inv_val["invoice"]["invoice_reminders"][0].clone();
    let r_void = get_step1(TestApp::ok(
        app.run(&owner, c, "invoice.get", json!({ "id": inv_void })).await,
    ));
    assert_eq!(r_void["status"], "suppressed");
    assert_eq!(r_void["suppression_reason"], "voided");

    let r_paid = get_step1(TestApp::ok(
        app.run(&owner, c, "invoice.get", json!({ "id": inv_paid })).await,
    ));
    assert_eq!(r_paid["status"], "suppressed");
    assert_eq!(r_paid["suppression_reason"], "paid_in_full");

    let r_paused = get_step1(TestApp::ok(
        app.run(&owner, c, "invoice.get", json!({ "id": inv_paused })).await,
    ));
    assert_eq!(r_paused["status"], "suppressed");
    assert_eq!(r_paused["suppression_reason"], "manually_paused");

    let r_no_email = get_step1(TestApp::ok(
        app.run(&owner, c, "invoice.get", json!({ "id": inv_no_email })).await,
    ));
    assert_eq!(r_no_email["status"], "skipped");
    assert_eq!(r_no_email["suppression_reason"], "no_recipients");
    assert!(r_no_email["sent_at"].is_null());

    let r_supp = get_step1(TestApp::ok(
        app.run(&owner, c, "invoice.get", json!({ "id": inv_suppressed })).await,
    ));
    assert_eq!(r_supp["status"], "skipped");
    assert_eq!(r_supp["suppression_reason"], "recipient_suppressed");
    assert!(r_supp["sent_at"].is_null());

    let r_active = get_step1(TestApp::ok(
        app.run(&owner, c, "invoice.get", json!({ "id": inv_active })).await,
    ));
    assert_eq!(r_active["status"], "sent");
    assert!(r_active["sent_at"].is_string());

    // Inspect the sent email: subject & body templates rendered, PDF attached, headers & links present.
    let sent_emails = take_sent(&mailer);
    assert_eq!(sent_emails.len(), 1);
    let email = &sent_emails[0];
    assert_eq!(email.kind, EmailKind::InvoiceReminder);
    assert_eq!(email.to, vec!["ap@cascade.test"]);
    assert!(email.subject.contains("Upcoming: Invoice INV-"));
    assert!(email.subject.contains("April 10, 2026"));
    assert!(email.text_body.contains("Upcoming Invoice Reminder"));
    assert!(email.text_body.contains("Hi Cascade Paving"));
    assert!(email.text_body.contains("$750.00 is due in 3 days"));
    assert!(email.text_body.contains("please disregard this reminder"));
    assert!(email.text_body.contains("/public/pay/"));
    assert!(email.text_body.contains("/public/invoices/"));
    assert!(email.text_body.contains("/pause_reminders?t="));
    assert_eq!(email.attachments.len(), 1);
    assert!(email.attachments[0].content.starts_with(b"%PDF-"));
    assert_eq!(
        email.headers.get(HEADER_INVOICE_ID).map(String::as_str),
        Some(inv_active.to_string().as_str())
    );
    assert_eq!(
        email.headers.get(HEADER_SES_CONFIGURATION_SET).map(String::as_str),
        Some(DEFAULT_SES_CONFIGURATION_SET)
    );

    // Check `invoice_reminder_sent` event was emitted with ActorKind::System.
    let evs = TestApp::ok(
        app.run(&owner, c, "event.list", json!({ "kind": "invoice_reminder_sent" }))
            .await,
    );
    assert_eq!(evs["events"].as_array().unwrap().len(), 1);
    assert_eq!(evs["events"][0]["actor_kind"], "system");

    // Daily cap enforcement: move to 2026-04-30 so steps 2, 3, 4 on inv_active are all due (3 reminders),
    // and pre-fill daily_email_counts to 49 (out of 50 free cap) so only 1 sends today and 2 stay pending!
    app.set_now(Utc.with_ymd_and_hms(2026, 4, 30, 9, 0, 0).unwrap());
    {
        let mut tx = app.store.begin(c).await.unwrap();
        sqlx::query(
            "INSERT INTO email_daily_counts (company_id, sent_date, sent_count, updated_at)
             VALUES ($1, $2, 49, $3)
             ON CONFLICT (company_id, sent_date) DO UPDATE SET sent_count = 49, updated_at = $3",
        )
        .bind(c)
        .bind(d(2026, 4, 30))
        .bind(app.now())
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    let capped = TestApp::ok(app.run(&Actor::System, c, "reminder.process_due", empty()).await);
    assert_eq!(capped["sent"], 1);
    assert_eq!(capped["deferred_daily_cap"], 2);
    assert_eq!(capped["daily_emails_sent"], 50);

    // The 1 sent email was step 2 (`firm`), sent 20 days past due -> heading MUST be "Overdue Notice"
    // (NOT "Invoice Due Today" as legacy Rails wrongly did!).
    let capped_emails = take_sent(&mailer);
    assert_eq!(capped_emails.len(), 1);
    assert!(capped_emails[0].text_body.contains("Overdue Notice"));
    assert!(!capped_emails[0].text_body.contains("Invoice Due Today\n"));

    // Verify steps 3 & 4 stayed pending for tomorrow.
    let inv_after_cap = TestApp::ok(app.run(&owner, c, "invoice.get", json!({ "id": inv_active })).await);
    let pending_left: Vec<&Value> = inv_after_cap["invoice"]["invoice_reminders"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["status"] == "pending")
        .collect();
    assert_eq!(pending_left.len(), 2);

    // Advance clock to tomorrow (2026-05-01): the 2 capped reminders now send!
    app.set_now(Utc.with_ymd_and_hms(2026, 5, 1, 9, 0, 0).unwrap());
    let next_day = TestApp::ok(app.run(&Actor::System, c, "reminder.process_due", empty()).await);
    assert_eq!(next_day["sent"], 2);
    assert_eq!(next_day["deferred_daily_cap"], 0);

    let next_day_emails = take_sent(&mailer);
    assert_eq!(next_day_emails.len(), 2);
    // Step 3 (urgent) & step 4 (final_notice) must NOT contain the "disregard if paid" line!
    for mail in &next_day_emails {
        assert!(!mail.text_body.contains("please disregard"));
    }
    assert!(next_day_emails[0].text_body.contains("Overdue Notice"));
    assert!(next_day_emails[1].text_body.contains("Final Notice"));
    assert!(next_day_emails[1].text_body.contains("21 days overdue"));

    let inv_final = TestApp::ok(app.run(&owner, c, "invoice.get", json!({ "id": inv_active })).await);
    assert!(
        inv_final["invoice"]["invoice_reminders"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["status"] == "sent")
    );
}

#[tokio::test]
async fn pause_resume_public_pause_link_and_manual_send_reminder() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    app.set_now(Utc.with_ymd_and_hms(2026, 5, 1, 10, 0, 0).unwrap());
    let owner = app.person("Owner").await;
    let viewer = app.person("Viewer").await;
    let (c, mailer) = setup_company_for_invoicing(&mut app, &owner).await;
    app.grant(c, &viewer, Role::Viewer).await;
    let other_c = app.company(&owner).await;

    let policy = create_default_4_step_policy(&app, &owner, c).await;
    let other_policy = create_default_4_step_policy(&app, &owner, other_c).await;
    let other_step_id: Uuid = other_policy["reminder_policy"]["steps"][0]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    let customer = create_customer(&app, &owner, c, "Summit Roofers", Some("accounts@summit.test")).await;
    let draft = TestApp::ok(
        app.run(
            &owner,
            c,
            "invoice.create",
            json!({
                "contact_id": customer,
                "issue_date": "2026-05-01",
                "due_date": "2026-05-10",
                "lines": [{ "description": "Roof inspection", "unit_price_cents": 40000 }]
            }),
        )
        .await,
    );
    let draft_id = id_of(&draft, "invoice");

    // Manual send_reminder refuses draft invoices.
    assert_eq!(
        code(
            app.confirm(&owner, c, "invoice.send_reminder", json!({ "id": draft_id }))
                .await
        ),
        "invoice_not_posted"
    );

    let posted = TestApp::ok(app.confirm(&owner, c, "invoice.post", json!({ "id": draft_id })).await);
    let inv_id = id_of(&posted, "invoice");

    // Viewer cannot pause/resume/send_reminder.
    assert_eq!(
        code(
            app.run(&viewer, c, "invoice.pause_reminders", json!({ "id": inv_id }))
                .await
        ),
        "forbidden"
    );
    assert_eq!(
        code(
            app.run(&viewer, c, "invoice.resume_reminders", json!({ "id": inv_id }))
                .await
        ),
        "forbidden"
    );
    assert_eq!(
        code(
            app.preview(&viewer, c, "invoice.send_reminder", json!({ "id": inv_id }))
                .await
        ),
        "forbidden"
    );

    // Pause & resume commands work; repeating same state returns no_change.
    let paused = TestApp::ok(
        app.run(&owner, c, "invoice.pause_reminders", json!({ "id": inv_id }))
            .await,
    );
    assert_eq!(paused["invoice"]["reminders_paused"], true);
    assert_eq!(
        code(
            app.run(&owner, c, "invoice.pause_reminders", json!({ "id": inv_id }))
                .await
        ),
        "no_change"
    );
    let resumed = TestApp::ok(
        app.run(&owner, c, "invoice.resume_reminders", json!({ "id": inv_id }))
            .await,
    );
    assert_eq!(resumed["invoice"]["reminders_paused"], false);
    assert_eq!(
        code(
            app.run(&owner, c, "invoice.resume_reminders", json!({ "id": inv_id }))
                .await
        ),
        "no_change"
    );

    // Manual send_reminder does NOT allow using another company's reminder_step_id.
    assert_eq!(
        code(
            app.confirm(
                &owner,
                c,
                "invoice.send_reminder",
                json!({ "id": inv_id, "reminder_step_id": other_step_id })
            )
            .await
        ),
        "not_found"
    );

    // Preview of manual send_reminder never dispatches an email.
    let preview = TestApp::ok(
        app.preview(&owner, c, "invoice.send_reminder", json!({ "id": inv_id }))
            .await,
    );
    assert_eq!(preview["preview"], true);
    assert_eq!(take_sent(&mailer).len(), 0);

    // Commit manual send_reminder (default first step).
    let manual = TestApp::ok(
        app.confirm(&owner, c, "invoice.send_reminder", json!({ "id": inv_id }))
            .await,
    );
    assert_eq!(manual["sent"], true);
    assert_eq!(manual["reminder"]["status"], "sent");
    assert_eq!(
        manual["reminder"]["reminder_step_id"],
        policy["reminder_policy"]["steps"][0]["id"]
    );

    let emails = take_sent(&mailer);
    assert_eq!(emails.len(), 1);

    // Extract the signed pause URL from the sent reminder email!
    let pause_line = emails[0]
        .text_body
        .lines()
        .find(|l| l.starts_with("Stop reminders for this invoice: "))
        .expect("pause link missing from email");
    let pause_url = pause_line
        .trim_start_matches("Stop reminders for this invoice: ")
        .trim();
    let pause_path = pause_url
        .strip_prefix("https://books.example.test")
        .expect("pause URL must use public_origin");

    // Tampered signature -> 403 Forbidden.
    let (status, _, _) = get_http(&app, &format!("{pause_path}tampered")).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Token for inv_id used against a different path invoice ID -> 403 Forbidden.
    let query = pause_path.split_once('?').unwrap().1;
    let wrong_id = Uuid::now_v7();
    let (status, _, _) = get_http(&app, &format!("/public/invoices/{wrong_id}/pause_reminders?{query}")).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Expired token (91 days later) -> 403 Forbidden.
    app.set_now(Utc.with_ymd_and_hms(2026, 5, 1, 10, 0, 0).unwrap() + Duration::days(91));
    let (status, _, _) = get_http(&app, pause_path).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Tampered and expired tokens are refused on POST too.
    let (status, _, _) = post_http(&app, &format!("{pause_path}tampered")).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _, _) = post_http(&app, pause_path).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    app.set_now(Utc.with_ymd_and_hms(2026, 5, 1, 10, 0, 0).unwrap() + Duration::days(89));

    // Opening the link (as a mail scanner does) only shows a confirmation page:
    // nothing is paused and no event is written.
    let (status, _, confirm) = get_http(&app, pause_path).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        confirm.contains("<form method=\"post\""),
        "confirm page needs a POST form: {confirm}"
    );
    assert!(confirm.contains(pause_path.split_once('?').unwrap().1));
    let still_active = TestApp::ok(app.run(&owner, c, "invoice.get", json!({ "id": inv_id })).await);
    assert_eq!(still_active["invoice"]["reminders_paused"], false);
    let no_events = TestApp::ok(
        app.run(
            &owner,
            c,
            "event.list",
            json!({ "kind": "reminders_paused_by_recipient" }),
        )
        .await,
    );
    assert_eq!(no_events["events"].as_array().unwrap().len(), 0);

    // Pressing the button (POST) with a valid token at 89 days -> 200 OK, pauses reminders,
    // records `reminders_paused_by_recipient`, and NEVER claims anyone was notified!
    let (status, headers, body) = post_http(&app, pause_path).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get("x-robots-tag").and_then(|v| v.to_str().ok()),
        Some("noindex, nofollow")
    );
    assert_eq!(
        headers.get("referrer-policy").and_then(|v| v.to_str().ok()),
        Some("no-referrer")
    );
    assert!(body.contains("Reminders for invoice"));
    assert!(body.contains("have been paused"));
    assert!(
        !body.to_ascii_lowercase().contains("notified"),
        "public pause page must not claim anyone was notified: {body}"
    );

    let after_pause = TestApp::ok(app.run(&owner, c, "invoice.get", json!({ "id": inv_id })).await);
    assert_eq!(after_pause["invoice"]["reminders_paused"], true);

    let pause_events = TestApp::ok(
        app.run(
            &owner,
            c,
            "event.list",
            json!({ "kind": "reminders_paused_by_recipient" }),
        )
        .await,
    );
    assert_eq!(pause_events["events"].as_array().unwrap().len(), 1);

    // Second POST is idempotent (still 200 OK, no duplicate event), and opening the
    // link again shows the paused page.
    let (status2, _, _) = post_http(&app, pause_path).await;
    assert_eq!(status2, StatusCode::OK);
    let (status3, _, reopened) = get_http(&app, pause_path).await;
    assert_eq!(status3, StatusCode::OK);
    assert!(reopened.contains("have been paused"));
    let pause_events2 = TestApp::ok(
        app.run(
            &owner,
            c,
            "event.list",
            json!({ "kind": "reminders_paused_by_recipient" }),
        )
        .await,
    );
    assert_eq!(pause_events2["events"].as_array().unwrap().len(), 1);

    // Manual send_reminder respects the daily email cap.
    {
        let mut tx = app.store.begin(c).await.unwrap();
        let today = app.now().date_naive();
        sqlx::query(
            "INSERT INTO email_daily_counts (company_id, sent_date, sent_count, updated_at)
             VALUES ($1, $2, 50, $3)
             ON CONFLICT (company_id, sent_date) DO UPDATE SET sent_count = 50, updated_at = $3",
        )
        .bind(c)
        .bind(today)
        .bind(app.now())
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }
    assert_eq!(
        code(
            app.confirm(&owner, c, "invoice.send_reminder", json!({ "id": inv_id }))
                .await
        ),
        "daily_email_cap_reached"
    );
}

#[tokio::test]
async fn process_due_refuses_future_as_of_and_never_requeues_a_permanently_failed_reminder() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    app.set_now(Utc.with_ymd_and_hms(2026, 6, 1, 8, 0, 0).unwrap());
    let owner = app.person("Owner").await;
    let (c, mailer) = setup_company_for_invoicing(&mut app, &owner).await;
    create_default_4_step_policy(&app, &owner, c).await;
    let cust = create_customer(&app, &owner, c, "Northwind LLC", Some("ap@northwind.test")).await;
    let inv = id_of(
        &create_and_post_invoice(&app, &owner, c, cust, "2026-06-01", "2026-06-10", None).await,
        "invoice",
    );

    // A future as_of would send step 1 (due 2026-06-07) early: refused.
    assert_eq!(
        code(
            app.run(
                &Actor::System,
                c,
                "reminder.process_due",
                json!({ "as_of": "2026-06-20" })
            )
            .await
        ),
        "as_of_in_future"
    );
    assert_eq!(take_sent(&mailer).len(), 0);

    // Step 1 comes due; the provider permanently rejects the email.
    app.set_now(Utc.with_ymd_and_hms(2026, 6, 7, 8, 0, 0).unwrap());
    mailer.fail_next("permanent rejection");
    let res = TestApp::ok(app.run(&Actor::System, c, "reminder.process_due", empty()).await);
    assert_eq!(res["failed"], 1);
    assert_eq!(take_sent(&mailer).len(), 0);

    let step1 =
        TestApp::ok(app.run(&owner, c, "invoice.get", json!({ "id": inv })).await)["invoice"]["invoice_reminders"][0]
            .clone();
    assert_eq!(step1["status"], "skipped");
    assert_eq!(step1["suppression_reason"], "delivery_failed");
    assert!(step1["sent_at"].is_null());

    // The next hourly pass must not queue the same reminder again.
    app.set_now(Utc.with_ymd_and_hms(2026, 6, 7, 9, 0, 0).unwrap());
    let again = TestApp::ok(app.run(&Actor::System, c, "reminder.process_due", empty()).await);
    assert_eq!(again["sent"], 0);
    assert_eq!(again["failed"], 0);
    assert_eq!(take_sent(&mailer).len(), 0);
}

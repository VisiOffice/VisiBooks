//! Integration tests for scheduled customer statements (issue #81).
//!
//! Ports `spec/requests/api/books/statement_schedules_spec.rb` and
//! `spec/jobs/books/run_statement_schedules_job_spec.rb` plus covers:
//! - Weekly & monthly (`1..=28` and `"last"`) scheduling with the injected clock
//! - Leap-year and month-end progression for `"last"`
//! - Explicit company currency (`companies.base_currency`)
//! - Exclusions, CC emails, bad addresses, and suppressed addresses (skipped, not fatal)
//! - Daily cap (`skipped_daily_cap`, `next_run_on` NOT advanced)
//! - Same-day idempotency (deterministic run key prevents duplicate sends even after pause/resume)
//! - Run history (`statement_schedule_runs`), `statement_schedule.runs` filter, and SES delivery summaries
//! - Edit permission enforcement, agent access, forced RLS isolation, and background ticker

mod common;

use std::sync::Arc;
use std::time::Duration;

use chrono::{TimeZone, Utc};
use common::{TestApp, code, empty};
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::mail::{
    DAILY_EMAIL_CAP_FREE, HEADER_SES_CONFIGURATION_SET, HEADER_STATEMENT_SCHEDULE_ID,
    HEADER_STATEMENT_SCHEDULE_RUN_KEY, HEADER_STATEMENT_SEND_EVENT_ID, SuppressionReason,
};
use visibooks_domain::permissions::{Permission, Role};
use visibooks_server::Actor;
use visibooks_server::mailer::RecordingMailer;
use visibooks_server::statement_scheduler::{StatementScheduleWorker, process_due_statement_schedules};
use visibooks_store::events::{self, ActorKind, NewEvent};
use visibooks_store::{access, mail as mail_store};

fn id_of(val: &Value, key: &str) -> Uuid {
    val[key]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("missing {key}.id in {val}"))
        .parse()
        .unwrap()
}

async fn company_with_currency(app: &TestApp, owner: &Actor, name: &str, currency: &str) -> Uuid {
    let Actor::Person { person_id } = owner else {
        panic!("owner must be a person")
    };
    let mut tx = app.store.begin_unscoped().await.unwrap();
    let c = access::create_company_with_options(&mut tx, name, currency, 1, *person_id, app.now())
        .await
        .unwrap();
    tx.commit().await.unwrap();
    c.id
}

async fn setup_ar_books(app: &TestApp, owner: &Actor, company: Uuid) {
    app.open_books(owner, company, "2023-01-01").await;
    let ar = id_of(
        &TestApp::ok(
            app.run(
                owner,
                company,
                "account.create",
                json!({ "name": "Accounts Receivable", "account_type": "asset", "sub_type": "accounts_receivable" }),
            )
            .await,
        ),
        "account",
    );
    let revenue = id_of(
        &TestApp::ok(
            app.run(
                owner,
                company,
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
            company,
            "settings.update",
            json!({
                "ar_account_id": ar,
                "default_revenue_account_id": revenue,
            }),
        )
        .await,
    );
}

async fn create_contact(
    app: &TestApp,
    owner: &Actor,
    company: Uuid,
    name: &str,
    contact_type: &str,
    email: Option<&str>,
) -> Uuid {
    let mut payload = json!({
        "name": name,
        "contact_type": contact_type,
    });
    if let Some(e) = email {
        payload["email"] = json!(e);
    }
    id_of(
        &TestApp::ok(app.run(owner, company, "contact.create", payload).await),
        "contact",
    )
}

#[allow(clippy::too_many_arguments)]
async fn post_invoice_in_currency(
    app: &TestApp,
    owner: &Actor,
    company: Uuid,
    contact_id: Uuid,
    amount_cents: i64,
    currency: &str,
    issue_date: &str,
    due_date: &str,
) -> Uuid {
    let created = TestApp::ok(
        app.run(
            owner,
            company,
            "invoice.create",
            json!({
                "contact_id": contact_id,
                "issue_date": issue_date,
                "due_date": due_date,
                "currency": currency,
                "lines": [{ "description": "Monthly retainer", "quantity": "1", "unit_price_cents": amount_cents }],
            }),
        )
        .await,
    );
    let id = id_of(&created, "invoice");
    TestApp::ok(app.confirm(owner, company, "invoice.post", json!({ "id": id })).await);
    id
}

#[tokio::test]
async fn crud_pause_resume_delete_permissions_and_rls() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 25, 9, 0, 0).unwrap());

    let owner = app.person("Morgan Owner").await;
    let accountant = app.person("Taylor Accountant").await;
    let viewer = app.person("Jordan Viewer").await;

    let company_a = company_with_currency(&app, &owner, "Northwind LLC", "USD").await;
    let company_b = company_with_currency(&app, &owner, "Cascade Co", "EUR").await;
    app.grant(company_a, &accountant, Role::Accountant).await;
    app.grant(company_a, &viewer, Role::Viewer).await;

    let excluded_a = Uuid::now_v7();
    let excluded_b = Uuid::now_v7();

    // Viewer cannot create a schedule.
    assert_eq!(
        code(
            app.run(
                &viewer,
                company_a,
                "statement_schedule.create",
                json!({
                    "name": "Unauthorized",
                    "frequency": "monthly",
                    "day_of_month": 15,
                    "start_on": "2026-03-01",
                }),
            )
            .await
        ),
        "forbidden"
    );

    // Accountant (edit permission) creates a monthly schedule (ports POST spec).
    let created = TestApp::ok(
        app.run(
            &accountant,
            company_a,
            "statement_schedule.create",
            json!({
                "name": "Monthly Statements",
                "frequency": "monthly",
                "day_of_month": 28,
                "start_on": "2026-03-26",
                "lookback_days": 30,
                "subject_template": "Statement from {{ company_name }}",
                "body_template": "Hi {{ customer_name }}",
                "cc_emails": ["owner@northwind.test", "OWNER@northwind.test"],
                "excluded_contact_ids": [excluded_a, excluded_b, excluded_a],
            }),
        )
        .await,
    );
    let sched_a = &created["statement_schedule"];
    let sched_a_id = id_of(&created, "statement_schedule");
    assert_eq!(sched_a["name"], "Monthly Statements");
    assert_eq!(sched_a["status"], "active");
    assert_eq!(sched_a["frequency"], "monthly");
    assert_eq!(sched_a["day_of_month"], 28);
    assert!(sched_a["day_of_week"].is_null());
    assert_eq!(sched_a["next_run_on"], "2026-03-28");
    assert_eq!(sched_a["currency"], "USD");
    assert_eq!(sched_a["cc_emails"], json!(["owner@northwind.test"]));
    assert_eq!(sched_a["excluded_contact_ids"], json!([excluded_a, excluded_b]));
    assert_eq!(sched_a["created_by_name"], "Taylor Accountant");

    // Default day from start_on: 31st defaults to "last", templates default to {{ x }} defaults.
    let created_b = TestApp::ok(
        app.run(
            &owner,
            company_b,
            "statement_schedule.create",
            json!({
                "name": "Month End EUR",
                "frequency": "monthly",
                "start_on": "2026-03-31",
            }),
        )
        .await,
    );
    assert_eq!(created_b["statement_schedule"]["day_of_month"], "last");
    assert_eq!(created_b["statement_schedule"]["next_run_on"], "2026-03-31");
    assert_eq!(created_b["statement_schedule"]["currency"], "EUR");
    assert!(
        created_b["statement_schedule"]["subject_template"]
            .as_str()
            .unwrap()
            .contains("{{ company_name }}")
    );
    assert!(
        created_b["statement_schedule"]["body_template"]
            .as_str()
            .unwrap()
            .contains("{{ total_due }}")
    );

    // RLS: company A list sees only company A's schedule (even for viewer).
    let list_a = TestApp::ok(app.run(&viewer, company_a, "statement_schedule.list", empty()).await);
    let arr_a = list_a["statement_schedules"].as_array().unwrap();
    assert_eq!(arr_a.len(), 1);
    assert_eq!(arr_a[0]["id"], sched_a_id.to_string());

    // Cross-company get returns not_found.
    assert_eq!(
        code(
            app.run(&owner, company_b, "statement_schedule.get", json!({ "id": sched_a_id }),)
                .await
        ),
        "not_found"
    );

    // Validation checks.
    assert_eq!(
        code(
            app.run(
                &owner,
                company_a,
                "statement_schedule.create",
                json!({
                    "name": "Bad Weekly",
                    "frequency": "weekly",
                    "day_of_month": 15,
                    "start_on": "2026-03-01",
                }),
            )
            .await
        ),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                company_a,
                "statement_schedule.create",
                json!({
                    "name": "Bad Day 29",
                    "frequency": "monthly",
                    "day_of_month": 29,
                    "start_on": "2026-03-01",
                }),
            )
            .await
        ),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                company_a,
                "statement_schedule.create",
                json!({
                    "name": "Bad Lookback",
                    "frequency": "weekly",
                    "start_on": "2026-03-01",
                    "lookback_days": 366,
                }),
            )
            .await
        ),
        "invalid_input"
    );

    // Update monthly -> weekly with day_of_week = 5 (Friday) recomputes next_run_on (ports PATCH spec).
    let updated = TestApp::ok(
        app.run(
            &accountant,
            company_a,
            "statement_schedule.update",
            json!({
                "id": sched_a_id,
                "frequency": "weekly",
                "day_of_week": 5,
                "day_of_month": null,
            }),
        )
        .await,
    );
    assert_eq!(updated["statement_schedule"]["frequency"], "weekly");
    assert_eq!(updated["statement_schedule"]["day_of_week"], 5);
    assert!(updated["statement_schedule"]["day_of_month"].is_null());
    // Anchor is max(2026-03-25, start_on=2026-03-26 Thu) = Thu -> next Friday is 2026-03-27.
    assert_eq!(updated["statement_schedule"]["next_run_on"], "2026-03-27");

    // Pause clears next_run_on; double pause is conflict (ports pause spec).
    let paused = TestApp::ok(
        app.run(
            &accountant,
            company_a,
            "statement_schedule.pause",
            json!({ "id": sched_a_id }),
        )
        .await,
    );
    assert_eq!(paused["statement_schedule"]["status"], "paused");
    assert!(paused["statement_schedule"]["next_run_on"].is_null());
    assert_eq!(
        code(
            app.run(
                &accountant,
                company_a,
                "statement_schedule.pause",
                json!({ "id": sched_a_id })
            )
            .await
        ),
        "already_paused"
    );

    // Advance clock to 2026-04-01 (Wednesday) and resume -> recomputes next_run_on from cx.now (Friday 2026-04-03).
    app.set_now(Utc.with_ymd_and_hms(2026, 4, 1, 10, 0, 0).unwrap());
    let resumed = TestApp::ok(
        app.run(
            &accountant,
            company_a,
            "statement_schedule.resume",
            json!({ "id": sched_a_id }),
        )
        .await,
    );
    assert_eq!(resumed["statement_schedule"]["status"], "active");
    assert_eq!(resumed["statement_schedule"]["next_run_on"], "2026-04-03");
    assert_eq!(
        code(
            app.run(
                &accountant,
                company_a,
                "statement_schedule.resume",
                json!({ "id": sched_a_id })
            )
            .await
        ),
        "already_active"
    );

    // Viewer cannot delete; accountant can delete (ports DELETE spec).
    assert_eq!(
        code(
            app.run(
                &viewer,
                company_a,
                "statement_schedule.delete",
                json!({ "id": sched_a_id })
            )
            .await
        ),
        "forbidden"
    );
    let deleted = TestApp::ok(
        app.run(
            &accountant,
            company_a,
            "statement_schedule.delete",
            json!({ "id": sched_a_id }),
        )
        .await,
    );
    assert_eq!(deleted["deleted"], true);

    let after = TestApp::ok(app.run(&owner, company_a, "statement_schedule.list", empty()).await);
    assert_eq!(after["statement_schedules"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn run_due_sends_statements_honors_exclusions_cc_suppressions_bad_addresses_and_idempotency() {
    let Some(mut app) = TestApp::new().await else { return };
    let mailer = Arc::new(RecordingMailer::default());
    app.state.mailer = mailer.clone();

    app.set_now(Utc.with_ymd_and_hms(2026, 3, 25, 8, 0, 0).unwrap());
    let owner = app.person("Avery Owner").await;
    let company = company_with_currency(&app, &owner, "Harbor Logistics", "USD").await;
    setup_ar_books(&app, &owner, company).await;

    let active_cust = create_contact(
        &app,
        &owner,
        company,
        "Pinecrest Retail",
        "customer",
        Some("billing@pinecrest.test"),
    )
    .await;
    let both_contact = create_contact(&app, &owner, company, "Summit Supply", "both", Some("ap@summit.test")).await;
    let excluded_cust = create_contact(
        &app,
        &owner,
        company,
        "Redwood Partners",
        "customer",
        Some("skip@redwood.test"),
    )
    .await;
    let suppressed_cust = create_contact(
        &app,
        &owner,
        company,
        "Bounced Co",
        "customer",
        Some("bounced@invalid-box.test"),
    )
    .await;
    let bad_email_cust = create_contact(
        &app,
        &owner,
        company,
        "Malformed Contact",
        "customer",
        Some("good-first@malformed.test"),
    )
    .await;
    // Corrupt stored email directly (simulating imported dirty data) to verify bad address is skipped, not fatal.
    {
        let mut tx = app.store.begin(company).await.unwrap();
        sqlx::query("UPDATE contacts SET email = 'not-an-email' WHERE id = $1")
            .bind(bad_email_cust)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    let no_email_cust = create_contact(&app, &owner, company, "No Email Co", "customer", None).await;
    let archived_cust = create_contact(
        &app,
        &owner,
        company,
        "Old Client",
        "customer",
        Some("old@archived.test"),
    )
    .await;
    TestApp::ok(
        app.run(&owner, company, "contact.archive", json!({ "id": archived_cust }))
            .await,
    );
    let _vendor_only = create_contact(
        &app,
        &owner,
        company,
        "Metro Dumpster",
        "vendor",
        Some("vendor@metro.test"),
    )
    .await;

    // Suppress bounced customer and one CC address.
    {
        let mut tx = app.store.begin_unscoped().await.unwrap();
        mail_store::upsert_suppression(
            &mut tx,
            "bounced@invalid-box.test",
            SuppressionReason::HardBounce,
            Some("Permanent"),
            Some("General"),
            None,
            Some("ses-bounce-1"),
            app.now(),
        )
        .await
        .unwrap();
        mail_store::upsert_suppression(
            &mut tx,
            "suppressed-cc@harbor.test",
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

    // Post invoices for active & excluded customers.
    post_invoice_in_currency(
        &app,
        &owner,
        company,
        active_cust,
        125_000,
        "USD",
        "2026-03-01",
        "2026-03-15",
    )
    .await;
    post_invoice_in_currency(
        &app,
        &owner,
        company,
        excluded_cust,
        50_000,
        "USD",
        "2026-03-01",
        "2026-03-31",
    )
    .await;

    // Create monthly schedule for day 26 (next_run_on = 2026-03-26).
    let created = TestApp::ok(
        app.run(
            &owner,
            company,
            "statement_schedule.create",
            json!({
                "name": "Monthly AR Statements",
                "frequency": "monthly",
                "day_of_month": 26,
                "start_on": "2026-03-01",
                "lookback_days": 30,
                "cc_emails": ["finance@harbor.test", "suppressed-cc@harbor.test"],
                "excluded_contact_ids": [excluded_cust],
            }),
        )
        .await,
    );
    let sched_id = id_of(&created, "statement_schedule");
    assert_eq!(created["statement_schedule"]["next_run_on"], "2026-03-26");

    // On 2026-03-25 (before due date), run_due processes 0 schedules and sends 0 emails.
    let early = TestApp::ok(
        app.run(&Actor::System, company, "statement_schedule.run_due", empty())
            .await,
    );
    assert_eq!(early["schedules_processed"], 0);
    assert_eq!(mailer.sent().len(), 0);

    // Advance clock to 2026-03-26 (due date!) and run as System.
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 26, 7, 0, 0).unwrap());
    let run_res = TestApp::ok(
        app.run(&Actor::System, company, "statement_schedule.run_due", empty())
            .await,
    );
    assert_eq!(run_res["run_on"], "2026-03-26");
    assert_eq!(run_res["currency"], "USD");
    assert_eq!(run_res["schedules_processed"], 1);
    assert_eq!(run_res["completed_count"], 1);
    assert_eq!(run_res["sent_count"], 2); // active_cust + both_contact
    assert_eq!(run_res["skipped_count"], 3); // suppressed_cust + bad_email_cust + no_email_cust

    let run = &run_res["runs"][0];
    let expected_run_key = format!("schedule:{sched_id}:2026-03-26");
    assert_eq!(run["status"], "completed");
    assert_eq!(run["run_key"], expected_run_key);
    assert_eq!(run["from"], "2026-02-25");
    assert_eq!(run["to"], "2026-03-26");
    assert_eq!(run["next_run_on"], "2026-04-26");

    let skipped_codes: Vec<&str> = run["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["code"].as_str().unwrap())
        .collect();
    assert!(skipped_codes.contains(&"recipient_suppressed"));
    assert!(skipped_codes.contains(&"invalid_recipients"));
    assert!(skipped_codes.contains(&"no_recipients"));
    // Verify no_email_cust was skipped and excluded/archived/vendor contacts were not even in batch.
    assert!(
        run["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["contact_id"] == no_email_cust.to_string())
    );
    assert!(
        !run["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["contact_id"] == excluded_cust.to_string())
    );
    assert!(
        !run["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["contact_id"] == suppressed_cust.to_string() && s["code"] != "recipient_suppressed")
    );

    // Inspect recorded emails: exactly 2 sent (active_cust + both_contact), valid CC kept, suppressed CC stripped, headers present.
    let sent_emails = mailer.sent();
    assert_eq!(sent_emails.len(), 2);
    assert!(
        run["sent"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["contact_id"] == both_contact.to_string())
    );
    assert!(sent_emails.iter().any(|m| m.to == vec!["ap@summit.test"]));
    let pinecrest_mail = sent_emails
        .iter()
        .find(|m| m.to == vec!["billing@pinecrest.test"])
        .expect("email for Pinecrest Retail");
    assert_eq!(pinecrest_mail.cc, vec!["finance@harbor.test"]);
    assert_eq!(
        pinecrest_mail.subject,
        "Statement from Harbor Logistics for Pinecrest Retail"
    );
    assert!(pinecrest_mail.text_body.contains("$1,250.00"));
    assert!(pinecrest_mail.text_body.contains("2026-02-25"));
    assert!(pinecrest_mail.text_body.contains("2026-03-26"));
    assert_eq!(pinecrest_mail.attachments.len(), 1);
    assert_eq!(
        pinecrest_mail
            .headers
            .get(HEADER_STATEMENT_SCHEDULE_ID)
            .map(String::as_str),
        Some(sched_id.to_string().as_str())
    );
    assert_eq!(
        pinecrest_mail
            .headers
            .get(HEADER_STATEMENT_SCHEDULE_RUN_KEY)
            .map(String::as_str),
        Some(expected_run_key.as_str())
    );
    assert!(pinecrest_mail.headers.contains_key(HEADER_STATEMENT_SEND_EVENT_ID));
    assert!(pinecrest_mail.headers.contains_key(HEADER_SES_CONFIGURATION_SET));

    // Verify schedule advanced next_run_on and set last_run_at.
    let fetched = TestApp::ok(
        app.run(&owner, company, "statement_schedule.get", json!({ "id": sched_id }))
            .await,
    );
    assert_eq!(fetched["statement_schedule"]["next_run_on"], "2026-04-26");
    assert!(fetched["statement_schedule"]["last_run_at"].is_string());
    assert_eq!(fetched["runs"].as_array().unwrap().len(), 1);
    assert_eq!(fetched["runs"][0]["status"], "completed");

    // Verify events: contact_statement_email_sent has source = "schedule", actor_kind = "system".
    let evs = TestApp::ok(
        app.run(
            &owner,
            company,
            "event.list",
            json!({ "kind": "contact_statement_email_sent" }),
        )
        .await,
    );
    let sent_events = evs["events"].as_array().unwrap();
    assert_eq!(sent_events.len(), 2);
    for ev in sent_events {
        assert_eq!(ev["actor_kind"], "system");
        assert_eq!(ev["payload"]["source"], "schedule");
        assert_eq!(ev["payload"]["schedule_id"], sched_id.to_string());
        assert_eq!(ev["payload"]["schedule_run_key"], expected_run_key);
    }

    // Same-day rerun #1: schedule already advanced -> 0 processed, still 2 emails total.
    let rerun1 = TestApp::ok(
        app.run(&Actor::System, company, "statement_schedule.run_due", empty())
            .await,
    );
    assert_eq!(rerun1["schedules_processed"], 0);
    assert_eq!(mailer.sent().len(), 2);

    // Same-day rerun #2: even if paused and resumed on the SAME day (which sets next_run_on = today 2026-03-26),
    // the deterministic run_key prevents sending any duplicate emails to already-sent contacts!
    TestApp::ok(
        app.run(&owner, company, "statement_schedule.pause", json!({ "id": sched_id }))
            .await,
    );
    let resumed_same_day = TestApp::ok(
        app.run(&owner, company, "statement_schedule.resume", json!({ "id": sched_id }))
            .await,
    );
    assert_eq!(resumed_same_day["statement_schedule"]["next_run_on"], "2026-03-26");

    let rerun2 = TestApp::ok(
        app.run(&Actor::System, company, "statement_schedule.run_due", empty())
            .await,
    );
    assert_eq!(rerun2["schedules_processed"], 1);
    assert_eq!(rerun2["sent_count"], 0);
    assert_eq!(mailer.sent().len(), 2); // STILL 2 emails!
    let rerun2_skipped_codes: Vec<&str> = rerun2["runs"][0]["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["code"].as_str().unwrap())
        .collect();
    assert_eq!(
        rerun2_skipped_codes
            .iter()
            .filter(|&&c| c == "already_sent_for_run")
            .count(),
        2
    );

    // Simulate SES delivery tracking events keyed by schedule_run_key and verify delivery_summary on statement_schedule.runs.
    {
        let mut tx = app.store.begin(company).await.unwrap();
        for (kind, idx) in [
            ("statement_email_delivered", 1),
            ("statement_email_delivered", 2),
            ("statement_email_opened", 3),
            ("statement_email_link_clicked", 4),
        ] {
            events::append(
                &mut tx,
                NewEvent {
                    company_id: company,
                    kind,
                    entity_id: Some(active_cust),
                    actor_kind: ActorKind::System,
                    actor_id: None,
                    command: None,
                    mutation_decision_id: None,
                    run_id: None,
                    payload: &json!({
                        "schedule_id": sched_id,
                        "schedule_run_key": expected_run_key,
                        "seq": idx,
                    }),
                    at: app.now(),
                },
            )
            .await
            .unwrap();
        }
        tx.commit().await.unwrap();
    }

    // Create another schedule so we verify schedule_id filter on statement_schedule.runs (ports activity spec).
    let other_sched = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                company,
                "statement_schedule.create",
                json!({
                    "name": "Other Weekly",
                    "frequency": "weekly",
                    "day_of_week": 1,
                    "start_on": "2026-03-01",
                }),
            )
            .await,
        ),
        "statement_schedule",
    );

    let filtered_runs = TestApp::ok(
        app.run(
            &owner,
            company,
            "statement_schedule.runs",
            json!({ "schedule_id": sched_id }),
        )
        .await,
    );
    let runs_arr = filtered_runs["runs"].as_array().unwrap();
    assert_eq!(runs_arr.len(), 2); // initial run + same-day rerun after pause/resume
    assert_eq!(runs_arr[0]["delivery_summary"]["delivered"], 2);
    assert_eq!(runs_arr[0]["delivery_summary"]["opened"], 1);
    assert_eq!(runs_arr[0]["delivery_summary"]["clicked"], 1);
    assert_eq!(runs_arr[0]["delivery_summary"]["bounced"], 0);
    assert_eq!(runs_arr[0]["delivery_summary"]["complaints"], 0);

    let other_runs = TestApp::ok(
        app.run(
            &owner,
            company,
            "statement_schedule.runs",
            json!({ "schedule_id": other_sched }),
        )
        .await,
    );
    assert_eq!(other_runs["runs"].as_array().unwrap().len(), 0);

    // Deleting the schedule preserves run history with schedule_id cleared.
    TestApp::ok(
        app.run(&owner, company, "statement_schedule.delete", json!({ "id": sched_id }))
            .await,
    );
    let all_runs_after_delete = TestApp::ok(app.run(&owner, company, "statement_schedule.runs", empty()).await);
    let preserved = all_runs_after_delete["runs"].as_array().unwrap();
    assert_eq!(preserved.len(), 2);
    assert!(preserved[0]["schedule_id"].is_null());
    assert_eq!(preserved[0]["schedule_name"], "Monthly AR Statements");
}

#[tokio::test]
async fn daily_cap_records_skipped_daily_cap_without_advancing_and_runs_next_day() {
    let Some(mut app) = TestApp::new().await else { return };
    let mailer = Arc::new(RecordingMailer::default());
    app.state.mailer = mailer.clone();

    app.set_now(Utc.with_ymd_and_hms(2026, 4, 10, 9, 0, 0).unwrap());
    let owner = app.person("Casey Owner").await;
    let company = company_with_currency(&app, &owner, "Beacon Works", "USD").await;
    setup_ar_books(&app, &owner, company).await;

    let cust = create_contact(
        &app,
        &owner,
        company,
        "Riverstone Inc",
        "customer",
        Some("ar@riverstone.test"),
    )
    .await;
    post_invoice_in_currency(&app, &owner, company, cust, 42_000, "USD", "2026-04-01", "2026-04-30").await;

    let sched_id = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                company,
                "statement_schedule.create",
                json!({
                    "name": "Friday Statements",
                    "frequency": "weekly",
                    "day_of_week": 5, // 2026-04-10 is Friday
                    "start_on": "2026-04-01",
                    "lookback_days": 14,
                }),
            )
            .await,
        ),
        "statement_schedule",
    );

    // Exhaust the company's daily cap for 2026-04-10.
    {
        let mut tx = app.store.begin(company).await.unwrap();
        sqlx::query(
            "INSERT INTO email_daily_counts (company_id, sent_date, sent_count, updated_at)
             VALUES ($1, $2, $3, $4)",
        )
        .bind(company)
        .bind(app.now().date_naive())
        .bind(DAILY_EMAIL_CAP_FREE)
        .bind(app.now())
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    // Run due -> skipped_daily_cap, 0 emails, next_run_on stays 2026-04-10, last_run_at stays null.
    let capped = TestApp::ok(
        app.run(&Actor::System, company, "statement_schedule.run_due", empty())
            .await,
    );
    assert_eq!(capped["schedules_processed"], 1);
    assert_eq!(capped["skipped_daily_cap_count"], 1);
    assert_eq!(capped["sent_count"], 0);
    assert_eq!(capped["runs"][0]["status"], "skipped_daily_cap");
    assert_eq!(capped["runs"][0]["next_run_on"], "2026-04-10");
    assert!(
        capped["runs"][0]["error"]
            .as_str()
            .unwrap()
            .contains("daily email limit")
    );
    assert_eq!(mailer.sent().len(), 0);

    let after_cap = TestApp::ok(
        app.run(&owner, company, "statement_schedule.get", json!({ "id": sched_id }))
            .await,
    );
    assert_eq!(after_cap["statement_schedule"]["next_run_on"], "2026-04-10");
    assert!(after_cap["statement_schedule"]["last_run_at"].is_null());

    // Next day (2026-04-11 Saturday): schedule is still due (next_run_on <= 2026-04-11), fresh daily cap -> sends!
    app.set_now(Utc.with_ymd_and_hms(2026, 4, 11, 8, 0, 0).unwrap());
    let next_day = TestApp::ok(
        app.run(&Actor::System, company, "statement_schedule.run_due", empty())
            .await,
    );
    assert_eq!(next_day["completed_count"], 1);
    assert_eq!(next_day["sent_count"], 1);
    // Next Friday after Saturday 2026-04-11 is 2026-04-17.
    assert_eq!(next_day["runs"][0]["next_run_on"], "2026-04-17");
    assert_eq!(mailer.sent().len(), 1);
}

#[tokio::test]
async fn monthly_last_leap_year_weekly_clock_and_company_currency_and_background_ticker() {
    let Some(mut app) = TestApp::new().await else { return };
    let mailer = Arc::new(RecordingMailer::default());
    app.state.mailer = mailer.clone();

    // Start in leap year February 2024.
    app.set_now(Utc.with_ymd_and_hms(2024, 2, 15, 9, 0, 0).unwrap());
    let owner = app.person("Quinn Owner").await;
    let company_eur = company_with_currency(&app, &owner, "Alpine Studio", "EUR").await;
    let company_paused = company_with_currency(&app, &owner, "Quiet Harbor", "USD").await;
    setup_ar_books(&app, &owner, company_eur).await;
    setup_ar_books(&app, &owner, company_paused).await;

    let cust_eur = create_contact(
        &app,
        &owner,
        company_eur,
        "Nordic Design",
        "customer",
        Some("accounts@nordic.test"),
    )
    .await;
    post_invoice_in_currency(
        &app,
        &owner,
        company_eur,
        cust_eur,
        85_000,
        "EUR",
        "2024-02-10",
        "2024-03-10",
    )
    .await;

    let _cust_paused = create_contact(
        &app,
        &owner,
        company_paused,
        "Silent Client",
        "customer",
        Some("silent@quiet.test"),
    )
    .await;

    // Monthly "last" schedule on EUR company.
    let sched_eur = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                company_eur,
                "statement_schedule.create",
                json!({
                    "name": "Month-End EUR",
                    "frequency": "monthly",
                    "day_of_month": "last",
                    "start_on": "2024-02-01",
                    "lookback_days": 30,
                }),
            )
            .await,
        ),
        "statement_schedule",
    );

    // Paused schedule on second company should never fire.
    TestApp::ok(
        app.run(
            &owner,
            company_paused,
            "statement_schedule.create",
            json!({
                "name": "Paused Weekly",
                "frequency": "weekly",
                "day_of_week": 4,
                "start_on": "2024-02-01",
                "status": "paused",
            }),
        )
        .await,
    );

    // On 2024-02-28 (not yet leap-year month end!), nothing is due.
    app.set_now(Utc.with_ymd_and_hms(2024, 2, 28, 12, 0, 0).unwrap());
    let pass_feb28 = process_due_statement_schedules(&app.state).await.unwrap();
    assert_eq!(pass_feb28.companies_checked, 0);
    assert_eq!(mailer.sent().len(), 0);

    // On 2024-02-29 (leap day!), background pass runs EUR company and sends EUR statement.
    app.set_now(Utc.with_ymd_and_hms(2024, 2, 29, 12, 0, 0).unwrap());
    let pass_feb29 = process_due_statement_schedules(&app.state).await.unwrap();
    assert_eq!(pass_feb29.companies_checked, 1);
    assert_eq!(pass_feb29.completed, 1);
    assert_eq!(pass_feb29.sent, 1);

    let sent = mailer.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].to, vec!["accounts@nordic.test"]);
    assert!(sent[0].text_body.contains("EUR 850.00"));

    // Next run advanced to 2024-03-31!
    let after_feb29 = TestApp::ok(
        app.run(
            &owner,
            company_eur,
            "statement_schedule.get",
            json!({ "id": sched_eur }),
        )
        .await,
    );
    assert_eq!(after_feb29["statement_schedule"]["next_run_on"], "2024-03-31");

    // Advance to 2024-03-31 and drive the real background StatementScheduleWorker loop.
    app.set_now(Utc.with_ymd_and_hms(2024, 3, 31, 6, 0, 0).unwrap());
    let worker = StatementScheduleWorker::start_with_interval(app.state.clone(), Duration::from_millis(25));
    for _ in 0..40 {
        if mailer.sent().len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    worker.close().await;

    assert_eq!(mailer.sent().len(), 2);
    let after_mar31 = TestApp::ok(
        app.run(
            &owner,
            company_eur,
            "statement_schedule.get",
            json!({ "id": sched_eur }),
        )
        .await,
    );
    // April has 30 days -> next_run_on is 2024-04-30!
    assert_eq!(after_mar31["statement_schedule"]["next_run_on"], "2024-04-30");

    // Verify agent with post scope can invoke statement_schedule.run_due directly without a person.
    let (agent_actor, _) = app.agent(company_eur, &owner, &[Permission::Post]).await;
    app.set_now(Utc.with_ymd_and_hms(2024, 4, 30, 8, 0, 0).unwrap());
    let agent_run = TestApp::ok(
        app.run(&agent_actor, company_eur, "statement_schedule.run_due", empty())
            .await,
    );
    assert_eq!(agent_run["completed_count"], 1);
    assert_eq!(agent_run["sent_count"], 1);
    assert_eq!(agent_run["runs"][0]["next_run_on"], "2024-05-31");
    assert_eq!(mailer.sent().len(), 3);
}

#[tokio::test]
async fn daily_cap_mid_run_is_not_advanced_and_resumes_without_duplicates() {
    let Some(mut app) = TestApp::new().await else { return };
    let mailer = Arc::new(RecordingMailer::default());
    app.state.mailer = mailer.clone();

    app.set_now(Utc.with_ymd_and_hms(2026, 4, 10, 9, 0, 0).unwrap());
    let owner = app.person("Casey Owner").await;
    let company = company_with_currency(&app, &owner, "Beacon Works", "USD").await;
    setup_ar_books(&app, &owner, company).await;

    for (name, email) in [("Alder Supply", "ar@alder.test"), ("Birch Goods", "ar@birch.test")] {
        let cust = create_contact(&app, &owner, company, name, "customer", Some(email)).await;
        post_invoice_in_currency(&app, &owner, company, cust, 10_000, "USD", "2026-04-01", "2026-04-30").await;
    }

    TestApp::ok(
        app.run(
            &owner,
            company,
            "statement_schedule.create",
            json!({
                "name": "Friday Statements",
                "frequency": "weekly",
                "day_of_week": 5,
                "start_on": "2026-04-01",
                "lookback_days": 14,
            }),
        )
        .await,
    );

    // Leave room for exactly one email today.
    {
        let mut tx = app.store.begin(company).await.unwrap();
        sqlx::query(
            "INSERT INTO email_daily_counts (company_id, sent_date, sent_count, updated_at)
             VALUES ($1, $2, $3, $4)",
        )
        .bind(company)
        .bind(app.now().date_naive())
        .bind(DAILY_EMAIL_CAP_FREE - 1)
        .bind(app.now())
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    let first = TestApp::ok(
        app.run(&Actor::System, company, "statement_schedule.run_due", empty())
            .await,
    );
    assert_eq!(first["sent_count"], 1);
    assert_eq!(first["skipped_daily_cap_count"], 1);
    assert_eq!(first["runs"][0]["status"], "skipped_daily_cap");
    assert_eq!(first["runs"][0]["next_run_on"], "2026-04-10");
    assert_eq!(mailer.sent().len(), 1);

    // Next day: same occurrence key, so only the customer that was cut off is emailed.
    app.set_now(Utc.with_ymd_and_hms(2026, 4, 11, 8, 0, 0).unwrap());
    let second = TestApp::ok(
        app.run(&Actor::System, company, "statement_schedule.run_due", empty())
            .await,
    );
    assert_eq!(second["completed_count"], 1);
    assert_eq!(second["sent_count"], 1);
    assert_eq!(second["runs"][0]["run_key"], first["runs"][0]["run_key"]);
    assert_eq!(second["runs"][0]["next_run_on"], "2026-04-17");
    assert_eq!(mailer.sent().len(), 2);

    // A future run_on is refused.
    let future = app
        .run(
            &Actor::System,
            company,
            "statement_schedule.run_due",
            json!({ "run_on": "2026-05-01" }),
        )
        .await;
    assert!(future.is_err());
}

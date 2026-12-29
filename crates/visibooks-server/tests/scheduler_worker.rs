//! Dedicated integration test binary for the unified background scheduler
//! (`scheduler_worker::run_recurring_pass`, `run_autopilot_pass`,
//! `run_scheduler_pass`, and `SchedulerWorker`, issue #273) so it runs in its
//! own isolated test database without seeing other tests' companies.

mod common;

use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use chrono::{NaiveDate, TimeZone, Utc};
use common::{TestApp, code, empty};
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::permissions::{Permission, Role};
use visibooks_domain::scheduler::{SchedulerJobKind, SchedulerRunStatus};
use visibooks_server::Actor;
use visibooks_server::entitlement::{Entitlement, EntitlementError, EntitlementStatus};
use visibooks_server::scheduler_worker::{
    SchedulerWorker, default_lease_ttl, run_autopilot_pass, run_recurring_pass, run_scheduler_pass,
};
use visibooks_store::bank_transactions::{self, NewImportedTransaction};
use visibooks_store::events::{self, ListEventsFilter};
use visibooks_store::scheduler::{self as store_sched, LeaseAcquisition};

fn parse_uuid(v: &Value) -> Uuid {
    Uuid::parse_str(v.as_str().expect("uuid string")).unwrap()
}

async fn create_account(
    app: &TestApp,
    actor: &Actor,
    company: Uuid,
    number: &str,
    name: &str,
    account_type: &str,
    sub_type: Option<&str>,
) -> Uuid {
    let mut payload = json!({
        "number": number,
        "name": name,
        "account_type": account_type,
    });
    if let Some(st) = sub_type {
        payload["sub_type"] = json!(st);
    }
    let res = TestApp::ok(app.run(actor, company, "account.create", payload).await);
    parse_uuid(&res["account"]["id"])
}

#[derive(Clone, Copy)]
struct FeedFixture {
    company: Uuid,
    connection_id: Uuid,
    feed_id: Uuid,
}

async fn setup_company_with_feed_and_rule(app: &TestApp, owner: &Actor) -> FeedFixture {
    let company = app.company(owner).await;
    app.open_books(owner, company, "2026-01-01").await;

    let checking = create_account(app, owner, company, "1000", "Operating Checking", "asset", Some("cash")).await;
    let office = create_account(app, owner, company, "6100", "Office Supplies", "expense", None).await;

    let conn = TestApp::ok(
        app.run(
            owner,
            company,
            "connection.create",
            json!({ "provider": "csv", "account_ids": [checking] }),
        )
        .await,
    );
    let connection_id = parse_uuid(&conn["connection"]["id"]);
    let feed_id = parse_uuid(&conn["connection"]["feed_accounts"][0]["id"]);

    TestApp::ok(
        app.run(
            owner,
            company,
            "rule.create",
            json!({
                "name": "Auto-categorize Northwind Supplies",
                "description_pattern": "NORTHWIND SUPPLIES",
                "category_account_id": office,
                "auto_apply": true,
            }),
        )
        .await,
    );

    FeedFixture {
        company,
        connection_id,
        feed_id,
    }
}

async fn seed_bank_txn(
    app: &TestApp,
    fx: FeedFixture,
    external_id: &str,
    posted_on: &str,
    description: &str,
    amount_cents: i64,
) -> Uuid {
    let mut tx = app.store.begin(fx.company).await.unwrap();
    let outcome = bank_transactions::insert_imported(
        &mut tx,
        fx.company,
        &NewImportedTransaction {
            connection_id: fx.connection_id,
            feed_account_id: fx.feed_id,
            external_id,
            posted_on: NaiveDate::parse_from_str(posted_on, "%Y-%m-%d").unwrap(),
            description: Some(description),
            amount: Cents(amount_cents),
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
}

async fn count_events(app: &TestApp, company: Uuid, kind: &str) -> usize {
    let mut tx = app.store.begin(company).await.unwrap();
    let page = events::list(
        &mut tx,
        ListEventsFilter {
            kind: Some(kind),
            limit: Some(100),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    tx.rollback().await.ok();
    page.events.len()
}

/// Entitlement fake that fails only for subjects in `failing_subjects`.
struct SelectiveFailEntitlement {
    failing_subjects: HashSet<String>,
}

impl Entitlement for SelectiveFailEntitlement {
    fn requires_subject(&self) -> bool {
        true
    }

    fn check<'a>(
        &'a self,
        subject: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<EntitlementStatus, EntitlementError>> + Send + 'a>> {
        let should_fail = self.failing_subjects.contains(subject);
        Box::pin(async move {
            if should_fail {
                Err(EntitlementError::Transport("simulated outage".into()))
            } else {
                Ok(EntitlementStatus::SelfHosted)
            }
        })
    }
}

#[tokio::test]
async fn unified_scheduler_recurring_autopilot_leases_and_isolation() {
    let Some(app) = TestApp::new().await else { return };

    // Phase 1: Recurring auto-post (flags, idempotency, paused/terminated, closed periods).
    let phase1_company = run_phase_recurring_auto_post(&app).await;
    // Disable phase 1 company's autopilot so phase 2 starts with a clean slate.
    disable_company_scheduler_flags(&app, &phase1_company.0, phase1_company.1).await;

    // Phase 2: Nightly autopilot once-per-company-per-day and settings flags.
    let phase2_companies = run_phase_autopilot_once_per_day(&app).await;
    for (owner, company) in phase2_companies {
        disable_company_scheduler_flags(&app, &owner, company).await;
    }

    // Phase 3: Leases prevent concurrent runs and recover cleanly after expiry.
    let (owner3, company3) = run_phase_leases_and_recovery(&app).await;
    disable_company_scheduler_flags(&app, &owner3, company3).await;

    // Phase 4: Per-company error isolation, permissions, and SchedulerWorker lifecycle.
    run_phase_error_isolation_permissions_and_worker(&app).await;
}

async fn disable_company_scheduler_flags(app: &TestApp, owner: &Actor, company: Uuid) {
    let current = TestApp::ok(app.run(owner, company, "settings.get", empty()).await);
    let mut patch = serde_json::Map::new();
    if current["settings"]["recurring_auto_post_enabled"] == true {
        patch.insert("recurring_auto_post_enabled".into(), json!(false));
    }
    if current["settings"]["autopilot_enabled"] == true {
        patch.insert("autopilot_enabled".into(), json!(false));
    }
    if !patch.is_empty() {
        TestApp::ok(app.run(owner, company, "settings.update", Value::Object(patch)).await);
    }
}

async fn run_phase_recurring_auto_post(app: &TestApp) -> (Actor, Uuid) {
    app.set_now(Utc.with_ymd_and_hms(2026, 1, 1, 8, 0, 0).unwrap());

    let owner = app.person("Owner").await;
    let company = app.company(&owner).await;
    app.open_books(&owner, company, "2025-12-01").await;

    let exp = create_account(app, &owner, company, "6200", "Rent Expense", "expense", None).await;
    let cash = create_account(app, &owner, company, "1000", "Operating Cash", "asset", Some("cash")).await;

    let lines = json!([
        { "account_id": exp, "side": "debit", "amount": 100_000 },
        { "account_id": cash, "side": "credit", "amount": 100_000 },
    ]);

    // 1. Active entry with auto_post = true (Jan 1, Feb 1, Mar 1)
    let auto_entry = TestApp::ok(
        app.run(
            &owner,
            company,
            "recurring.create",
            json!({
                "name": "Office Rent",
                "frequency": "monthly",
                "posting_day": 1,
                "start_date": "2026-01-01",
                "schedule_horizon_months": 3,
                "auto_post": true,
                "lines": lines,
            }),
        )
        .await,
    );
    assert_eq!(auto_entry["recurring_entry"]["auto_post"], true);
    let auto_id = parse_uuid(&auto_entry["recurring_entry"]["id"]);

    // 2. Active entry with default auto_post (false) -> must NOT auto-post
    let manual_entry = TestApp::ok(
        app.run(
            &owner,
            company,
            "recurring.create",
            json!({
                "name": "Manual Accrual",
                "frequency": "monthly",
                "posting_day": 1,
                "start_date": "2026-01-01",
                "schedule_horizon_months": 3,
                "lines": lines,
            }),
        )
        .await,
    );
    assert_eq!(manual_entry["recurring_entry"]["auto_post"], false);
    let manual_id = parse_uuid(&manual_entry["recurring_entry"]["id"]);

    // 3. Paused entry with auto_post = true -> must NEVER auto-post
    let paused_entry = TestApp::ok(
        app.run(
            &owner,
            company,
            "recurring.create",
            json!({
                "name": "Paused Retainer",
                "frequency": "monthly",
                "posting_day": 1,
                "start_date": "2026-01-01",
                "schedule_horizon_months": 3,
                "auto_post": true,
                "lines": lines,
            }),
        )
        .await,
    );
    let paused_id = parse_uuid(&paused_entry["recurring_entry"]["id"]);
    TestApp::ok(
        app.run(&owner, company, "recurring.pause", json!({ "id": paused_id }))
            .await,
    );

    // 4. Terminated entry with auto_post = true -> must NEVER auto-post
    let terminated_entry = TestApp::ok(
        app.run(
            &owner,
            company,
            "recurring.create",
            json!({
                "name": "Terminated Lease",
                "frequency": "monthly",
                "posting_day": 1,
                "start_date": "2026-01-01",
                "schedule_horizon_months": 3,
                "auto_post": true,
                "lines": lines,
            }),
        )
        .await,
    );
    let terminated_id = parse_uuid(&terminated_entry["recurring_entry"]["id"]);
    TestApp::ok(
        app.confirm(&owner, company, "recurring.terminate", json!({ "id": terminated_id }))
            .await,
    );

    // Create and close January 2026 period so Jan 1 is in a CLOSED period while
    // Feb 1 is in an open period.
    let jan_period = TestApp::ok(
        app.run(
            &owner,
            company,
            "period.create",
            json!({
                "name": "January 2026",
                "start_date": "2026-01-01",
                "end_date": "2026-01-31",
            }),
        )
        .await,
    );
    let jan_period_id = parse_uuid(&jan_period["period"]["id"]);
    TestApp::ok(
        app.run(&owner, company, "period.close", json!({ "id": jan_period_id }))
            .await,
    );

    // Advance clock to Feb 5 and run the scheduler recurring pass.
    app.set_now(Utc.with_ymd_and_hms(2026, 2, 5, 4, 0, 0).unwrap());
    let pass1 = run_recurring_pass(&app.state).await.unwrap();
    assert_eq!(pass1.companies_examined, 1);
    assert_eq!(pass1.companies_processed, 1);
    assert_eq!(pass1.companies_failed, 0);
    assert_eq!(pass1.entries_posted, 1, "only Feb 1 of auto_post entry should post");
    assert_eq!(pass1.entry_errors, 1, "Jan 1 in closed period must be refused");

    // Verify zero orphaned draft journal entries from the closed-period refusal.
    let drafts = TestApp::ok(
        app.run(&owner, company, "journal.list", json!({ "status": "draft" }))
            .await,
    );
    assert_eq!(drafts["journal_entries"].as_array().unwrap().len(), 0);

    // Verify posted entries: exactly 1 (Feb 1 of Office Rent), attributed to Actor::System.
    let posted_jes = TestApp::ok(
        app.run(&owner, company, "journal.list", json!({ "status": "posted" }))
            .await,
    );
    let jes = posted_jes["journal_entries"].as_array().unwrap();
    assert_eq!(jes.len(), 1);
    assert_eq!(jes[0]["entry_date"], "2026-02-01");
    assert_eq!(jes[0]["created_by"], Value::Null);

    let mut ev_tx = app.store.begin(company).await.unwrap();
    let post_events = events::list(
        &mut ev_tx,
        ListEventsFilter {
            kind: Some("recurring.entry_posted"),
            limit: Some(10),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    ev_tx.rollback().await.ok();
    assert_eq!(post_events.events.len(), 1);
    assert_eq!(post_events.events[0].actor_kind, "system");

    // Verify manual, paused, and terminated entries all remain untouched (pending).
    for (id, label) in [
        (manual_id, "manual"),
        (paused_id, "paused"),
        (terminated_id, "terminated"),
    ] {
        let detail = TestApp::ok(app.run(&owner, company, "recurring.get", json!({ "id": id })).await);
        for se in detail["recurring_entry"]["scheduled_entries"].as_array().unwrap() {
            assert_eq!(se["status"], "pending", "{label} entry must not auto-post");
        }
    }

    // Double tick / simulated restart on the same day: Feb 1 does NOT post again;
    // Jan 1 is still refused because January is still closed.
    let pass2 = run_recurring_pass(&app.state).await.unwrap();
    assert_eq!(pass2.entries_posted, 0);
    assert_eq!(pass2.entry_errors, 1);

    let mut lease_tx = app.store.begin(company).await.unwrap();
    let lease = store_sched::get_lease(&mut lease_tx, company, SchedulerJobKind::RecurringPostDue)
        .await
        .unwrap()
        .expect("lease row recorded");
    lease_tx.rollback().await.ok();
    assert_eq!(lease.holder_id, None);
    assert_eq!(lease.leased_until, None);
    assert_eq!(lease.last_status, Some(SchedulerRunStatus::Failed));
    assert!(
        lease.last_error.as_deref().unwrap_or("").contains("period_not_open"),
        "expected period_not_open in lease.last_error, got {:?}",
        lease.last_error
    );

    // Reopen January 2026 -> next tick posts Jan 1 cleanly and clears consecutive_failures.
    TestApp::ok(
        app.confirm(&owner, company, "period.reopen", json!({ "id": jan_period_id }))
            .await,
    );
    let pass3 = run_recurring_pass(&app.state).await.unwrap();
    assert_eq!(pass3.entries_posted, 1);
    assert_eq!(pass3.entry_errors, 0);

    let mut lease_tx = app.store.begin(company).await.unwrap();
    let lease_ok = store_sched::get_lease(&mut lease_tx, company, SchedulerJobKind::RecurringPostDue)
        .await
        .unwrap()
        .unwrap();
    lease_tx.rollback().await.ok();
    assert_eq!(lease_ok.last_status, Some(SchedulerRunStatus::Succeeded));
    assert_eq!(lease_ok.last_error, None);
    assert_eq!(lease_ok.consecutive_failures, 0);

    // Another tick on Feb 5 sees 0 eligible companies (completely idempotent).
    let pass4 = run_recurring_pass(&app.state).await.unwrap();
    assert_eq!(pass4.companies_examined, 0);
    assert_eq!(pass4.entries_posted, 0);

    // Disable per-company recurring_auto_post_enabled and advance to Mar 5 ->
    // scheduler skips the company and recurring.post_due_auto returns skipped.
    TestApp::ok(
        app.run(
            &owner,
            company,
            "settings.update",
            json!({ "recurring_auto_post_enabled": false }),
        )
        .await,
    );
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 5, 4, 0, 0).unwrap());

    let pass5 = run_recurring_pass(&app.state).await.unwrap();
    assert_eq!(pass5.companies_examined, 0);
    assert_eq!(pass5.entries_posted, 0);

    let direct_skipped = TestApp::ok(app.run(&owner, company, "recurring.post_due_auto", empty()).await);
    assert_eq!(direct_skipped["skipped"], true);
    assert_eq!(direct_skipped["skip_reason"], "recurring_auto_post_disabled");
    assert_eq!(direct_skipped["posted_count"], 0);

    // Manual person-only `recurring.post_due` still posts both the auto_post Mar 1
    // occurrence AND the manual entry's Jan/Feb/Mar occurrences.
    let manual_post = TestApp::ok(app.run(&owner, company, "recurring.post_due", empty()).await);
    assert_eq!(manual_post["posted"].as_array().unwrap().len(), 4);

    // Confirm auto_entry now has all 3 occurrences posted (and never double-posted).
    let auto_after = TestApp::ok(
        app.run(&owner, company, "recurring.get", json!({ "id": auto_id }))
            .await,
    );
    let statuses: Vec<&str> = auto_after["recurring_entry"]["scheduled_entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["status"].as_str().unwrap())
        .collect();
    assert_eq!(statuses, vec!["posted", "posted", "posted"]);
    (owner, company)
}

async fn run_phase_autopilot_once_per_day(app: &TestApp) -> Vec<(Actor, Uuid)> {
    app.set_now(Utc.with_ymd_and_hms(2026, 2, 10, 2, 0, 0).unwrap());

    let owner = app.person("Owner Autopilot").await;

    // Company A: new company starts with autopilot_enabled = false; owner switches it on.
    let fx_a = setup_company_with_feed_and_rule(app, &owner).await;
    let company_a = fx_a.company;
    let default_settings = TestApp::ok(app.run(&owner, company_a, "settings.get", empty()).await);
    assert_eq!(
        default_settings["settings"]["autopilot_enabled"], false,
        "new company must have autopilot_enabled off by default"
    );
    // Switching autopilot_enabled on is a person-only settings change.
    let (agent_a, _) = app
        .agent(
            company_a,
            &owner,
            &[Permission::Read, Permission::Prepare, Permission::Post],
        )
        .await;
    assert_eq!(
        code(
            app.run(
                &agent_a,
                company_a,
                "settings.update",
                json!({ "autopilot_enabled": true }),
            )
            .await
        ),
        "person_only"
    );
    TestApp::ok(
        app.run(
            &owner,
            company_a,
            "settings.update",
            json!({ "autopilot_enabled": true }),
        )
        .await,
    );
    let txn_a1 = seed_bank_txn(app, fx_a, "nw-day1", "2026-02-09", "NORTHWIND SUPPLIES #101", -4_500).await;

    // Company B: books open, autopilot_enabled left at default false (skipped by scheduler)
    let fx_b = setup_company_with_feed_and_rule(app, &owner).await;
    let company_b = fx_b.company;
    let b_settings = TestApp::ok(app.run(&owner, company_b, "settings.get", empty()).await);
    assert_eq!(b_settings["settings"]["autopilot_enabled"], false);
    let txn_b1 = seed_bank_txn(app, fx_b, "nw-b1", "2026-02-09", "NORTHWIND SUPPLIES #201", -3_200).await;

    // Company C: books_kept_elsewhere = true (even with autopilot_enabled = true)
    let company_c = setup_company_with_feed_and_rule(app, &owner).await.company;
    TestApp::ok(
        app.run(
            &owner,
            company_c,
            "settings.update",
            json!({ "books_kept_elsewhere": true, "autopilot_enabled": true }),
        )
        .await,
    );

    // Company D: books not opened (ledger_start_date is null)
    let company_d = app.company(&owner).await;

    // First autopilot pass on 2026-02-10: only Company A runs.
    let pass1 = run_autopilot_pass(&app.state).await.unwrap();
    assert_eq!(pass1.companies_examined, 1);
    assert_eq!(pass1.companies_processed, 1);
    assert_eq!(pass1.companies_failed, 0);
    assert_eq!(pass1.auto_applied, 1);

    let a_txn = TestApp::ok(
        app.run(&owner, company_a, "bank_transaction.get", json!({ "id": txn_a1 }))
            .await,
    );
    assert_eq!(a_txn["transaction"]["status"], "categorized");
    assert_eq!(count_events(app, company_a, "automation.autopilot_completed").await, 1);

    let b_txn = TestApp::ok(
        app.run(&owner, company_b, "bank_transaction.get", json!({ "id": txn_b1 }))
            .await,
    );
    assert_eq!(b_txn["transaction"]["status"], "pending");
    assert_eq!(count_events(app, company_b, "automation.autopilot_completed").await, 0);
    assert_eq!(count_events(app, company_c, "automation.autopilot_completed").await, 0);
    assert_eq!(count_events(app, company_d, "automation.autopilot_completed").await, 0);

    // Direct one-company command on disabled Company B skips cleanly with autopilot_disabled.
    let b_direct = TestApp::ok(app.run(&owner, company_b, "automation.autopilot", empty()).await);
    assert_eq!(b_direct["skipped"], true);
    assert_eq!(b_direct["skip_reason"], "autopilot_disabled");

    // Seed another pending transaction in Company A on the SAME day (2026-02-10)
    // and run a second tick (simulating double tick / restart). Autopilot MUST
    // NOT run a second time on 2026-02-10!
    app.set_now(Utc.with_ymd_and_hms(2026, 2, 10, 14, 0, 0).unwrap());
    let txn_a2 = seed_bank_txn(
        app,
        fx_a,
        "nw-day1-later",
        "2026-02-10",
        "NORTHWIND SUPPLIES #102",
        -6_100,
    )
    .await;

    let pass2 = run_autopilot_pass(&app.state).await.unwrap();
    assert_eq!(pass2.companies_examined, 0);
    assert_eq!(pass2.companies_processed, 0);
    assert_eq!(count_events(app, company_a, "automation.autopilot_completed").await, 1);

    let a_txn2_same_day = TestApp::ok(
        app.run(&owner, company_a, "bank_transaction.get", json!({ "id": txn_a2 }))
            .await,
    );
    assert_eq!(a_txn2_same_day["transaction"]["status"], "pending");

    // Advance clock to the next UTC day (2026-02-11): autopilot runs once again.
    app.set_now(Utc.with_ymd_and_hms(2026, 2, 11, 2, 0, 0).unwrap());
    let pass3 = run_autopilot_pass(&app.state).await.unwrap();
    assert_eq!(pass3.companies_examined, 1);
    assert_eq!(pass3.companies_processed, 1);
    assert_eq!(pass3.auto_applied, 1);
    assert_eq!(count_events(app, company_a, "automation.autopilot_completed").await, 2);

    let a_txn2_next_day = TestApp::ok(
        app.run(&owner, company_a, "bank_transaction.get", json!({ "id": txn_a2 }))
            .await,
    );
    assert_eq!(a_txn2_next_day["transaction"]["status"], "categorized");

    vec![(owner.clone(), company_a), (owner, company_c)]
}

async fn run_phase_leases_and_recovery(app: &TestApp) -> (Actor, Uuid) {
    let t0 = Utc.with_ymd_and_hms(2026, 3, 10, 1, 0, 0).unwrap();
    app.set_now(t0);

    let owner = app.person("Owner Leases").await;
    let fx = setup_company_with_feed_and_rule(app, &owner).await;
    let company = fx.company;
    TestApp::ok(
        app.run(
            &owner,
            company,
            "settings.update",
            json!({ "autopilot_enabled": true }),
        )
        .await,
    );
    seed_bank_txn(app, fx, "nw-lease-1", "2026-03-09", "NORTHWIND SUPPLIES LEASE", -2_500).await;

    let exp = create_account(app, &owner, company, "6300", "Insurance Expense", "expense", None).await;
    let cash = create_account(app, &owner, company, "1010", "Checking Two", "asset", Some("cash")).await;
    TestApp::ok(
        app.run(
            &owner,
            company,
            "recurring.create",
            json!({
                "name": "Monthly Insurance",
                "frequency": "monthly",
                "posting_day": 1,
                "start_date": "2026-03-01",
                "schedule_horizon_months": 2,
                "auto_post": true,
                "lines": [
                    { "account_id": exp, "side": "debit", "amount": 25_000 },
                    { "account_id": cash, "side": "credit", "amount": 25_000 },
                ],
            }),
        )
        .await,
    );

    // Instance 1 acquires leases for both jobs on this company.
    let ttl = default_lease_ttl();
    let mut tx = app.store.begin(company).await.unwrap();
    assert_eq!(
        store_sched::acquire_lease(
            &mut tx,
            company,
            SchedulerJobKind::RecurringPostDue,
            "instance-1",
            ttl,
            t0,
            None,
        )
        .await
        .unwrap(),
        LeaseAcquisition::Acquired {
            holder_id: "instance-1".into()
        }
    );
    assert_eq!(
        store_sched::acquire_lease(
            &mut tx,
            company,
            SchedulerJobKind::NightlyAutopilot,
            "instance-1",
            ttl,
            t0,
            Some(t0.date_naive()),
        )
        .await
        .unwrap(),
        LeaseAcquisition::Acquired {
            holder_id: "instance-1".into()
        }
    );
    // Competing direct acquisition while leased must be refused immediately.
    assert_eq!(
        store_sched::acquire_lease(
            &mut tx,
            company,
            SchedulerJobKind::NightlyAutopilot,
            "instance-2",
            ttl,
            t0 + chrono::Duration::seconds(30),
            Some(t0.date_naive()),
        )
        .await
        .unwrap(),
        LeaseAcquisition::AlreadyLeased
    );
    tx.commit().await.unwrap();

    // Instance 2 runs the full scheduler pass 1 minute later: both passes skip
    // this company because Instance 1 still holds unexpired leases.
    app.set_now(t0 + chrono::Duration::minutes(1));
    let blocked = run_scheduler_pass(&app.state).await.unwrap();
    assert_eq!(blocked.recurring.companies_examined, 1);
    assert_eq!(blocked.recurring.companies_skipped_leased, 1);
    assert_eq!(blocked.recurring.companies_processed, 0);
    assert_eq!(blocked.recurring.entries_posted, 0);
    assert_eq!(blocked.autopilot.companies_examined, 1);
    assert_eq!(blocked.autopilot.companies_skipped_leased, 1);
    assert_eq!(blocked.autopilot.companies_processed, 0);
    assert_eq!(blocked.autopilot.auto_applied, 0);

    // Instance 1 crashes without releasing; advance past lease TTL (+11 min).
    // Instance 2 reclaims both leases and completes both passes.
    let t_recovered = t0 + chrono::Duration::minutes(11);
    app.set_now(t_recovered);
    let recovered = run_scheduler_pass(&app.state).await.unwrap();
    assert_eq!(recovered.recurring.companies_processed, 1);
    assert_eq!(recovered.recurring.entries_posted, 1);
    assert_eq!(recovered.autopilot.companies_processed, 1);
    assert_eq!(recovered.autopilot.auto_applied, 1);

    // Stale holder ("instance-1") attempting to release/mark failed afterwards
    // must NOT clobber the completed lease state.
    let mut stale_tx = app.store.begin(company).await.unwrap();
    let stale_updated = store_sched::release_lease(
        &mut stale_tx,
        company,
        SchedulerJobKind::NightlyAutopilot,
        "instance-1",
        SchedulerRunStatus::Failed,
        None,
        Some("stale crash error"),
        t_recovered + chrono::Duration::seconds(5),
    )
    .await
    .unwrap();
    assert!(!stale_updated);
    let row = store_sched::get_lease(&mut stale_tx, company, SchedulerJobKind::NightlyAutopilot)
        .await
        .unwrap()
        .unwrap();
    stale_tx.rollback().await.ok();
    assert_eq!(row.last_status, Some(SchedulerRunStatus::Succeeded));
    assert_eq!(row.last_run_date, Some(t_recovered.date_naive()));
    assert_eq!(row.last_error, None);
    (owner, company)
}

async fn run_phase_error_isolation_permissions_and_worker(app: &TestApp) {
    app.set_now(Utc.with_ymd_and_hms(2026, 4, 5, 3, 0, 0).unwrap());

    let owner_a = app.person("Owner Alpha").await;
    let owner_b = app.person("Owner Beta").await;

    let fx_a = setup_company_with_feed_and_rule(app, &owner_a).await;
    let company_a = fx_a.company;
    let fx_b = setup_company_with_feed_and_rule(app, &owner_b).await;
    let company_b = fx_b.company;
    TestApp::ok(
        app.run(
            &owner_a,
            company_a,
            "settings.update",
            json!({ "autopilot_enabled": true }),
        )
        .await,
    );
    TestApp::ok(
        app.run(
            &owner_b,
            company_b,
            "settings.update",
            json!({ "autopilot_enabled": true }),
        )
        .await,
    );
    seed_bank_txn(app, fx_a, "nw-alpha", "2026-04-04", "NORTHWIND SUPPLIES ALPHA", -1_900).await;
    seed_bank_txn(app, fx_b, "nw-beta", "2026-04-04", "NORTHWIND SUPPLIES BETA", -2_100).await;

    // Look up Owner Beta's subject so our entitlement fake fails ONLY Company B.
    let mut sub_tx = app.store.begin_unscoped().await.unwrap();
    let beta_subject = visibooks_store::access::company_owner_subject(&mut sub_tx, company_b)
        .await
        .unwrap()
        .expect("beta owner subject");
    sub_tx.rollback().await.ok();

    let mut failing_state = app.state.clone();
    failing_state.entitlement = Arc::new(SelectiveFailEntitlement {
        failing_subjects: HashSet::from([beta_subject]),
    });

    // Autopilot pass fails on Company B without aborting Company A.
    let report = run_autopilot_pass(&failing_state).await.unwrap();
    assert_eq!(report.companies_examined, 2);
    assert_eq!(report.companies_processed, 1);
    assert_eq!(report.companies_failed, 1);
    assert_eq!(report.auto_applied, 1);

    // Company B's error is recorded on its lease row with last_run_date still None
    // so a subsequent pass retries once the outage clears.
    let mut tx_b = app.store.begin(company_b).await.unwrap();
    let failed_lease = store_sched::get_lease(&mut tx_b, company_b, SchedulerJobKind::NightlyAutopilot)
        .await
        .unwrap()
        .expect("failed lease row recorded");
    tx_b.rollback().await.ok();
    assert_eq!(failed_lease.last_status, Some(SchedulerRunStatus::Failed));
    assert_eq!(failed_lease.consecutive_failures, 1);
    assert_eq!(failed_lease.last_run_date, None);
    assert!(failed_lease.last_error.is_some());

    // Once entitlement recovers, the next pass skips already-completed Company A
    // and succeeds on Company B, resetting consecutive_failures to 0.
    let retry = run_autopilot_pass(&app.state).await.unwrap();
    assert_eq!(retry.companies_examined, 1);
    assert_eq!(retry.companies_processed, 1);
    assert_eq!(retry.companies_failed, 0);
    assert_eq!(retry.auto_applied, 1);

    let mut tx_b2 = app.store.begin(company_b).await.unwrap();
    let ok_lease = store_sched::get_lease(&mut tx_b2, company_b, SchedulerJobKind::NightlyAutopilot)
        .await
        .unwrap()
        .unwrap();
    tx_b2.rollback().await.ok();
    assert_eq!(ok_lease.last_status, Some(SchedulerRunStatus::Succeeded));
    assert_eq!(ok_lease.consecutive_failures, 0);
    assert_eq!(ok_lease.last_error, None);
    assert_eq!(
        ok_lease.last_run_date,
        Some(NaiveDate::from_ymd_opt(2026, 4, 5).unwrap())
    );

    // Permissions on recurring.post_due_auto vs recurring.post_due:
    // - Viewer is forbidden on recurring.post_due_auto
    // - Agent is refused on recurring.post_due_auto (Control is never granted to agents)
    // - Agent still receives person_only on recurring.post_due
    // - Accountant and Actor::System can run recurring.post_due_auto directly for one company
    let viewer = app.person("Viewer").await;
    app.grant(company_a, &viewer, Role::Viewer).await;
    let accountant = app.person("Accountant").await;
    app.grant(company_a, &accountant, Role::Accountant).await;
    let (agent_full, _) = app
        .agent(
            company_a,
            &owner_a,
            &[Permission::Read, Permission::Prepare, Permission::Post],
        )
        .await;

    assert_eq!(
        code(app.run(&viewer, company_a, "recurring.post_due_auto", empty()).await),
        "forbidden"
    );
    assert_eq!(
        code(app.run(&agent_full, company_a, "recurring.post_due", empty()).await),
        "person_only"
    );
    assert_eq!(
        code(
            app.run(&agent_full, company_a, "recurring.post_due_auto", empty())
                .await
        ),
        "mutation_not_authorized"
    );
    let acct_res = TestApp::ok(
        app.run(&accountant, company_a, "recurring.post_due_auto", empty())
            .await,
    );
    assert_eq!(acct_res["skipped"], false);
    assert_eq!(acct_res["posted_count"], 0);
    let sys_res = TestApp::ok(
        app.run(&Actor::System, company_a, "recurring.post_due_auto", empty())
            .await,
    );
    assert_eq!(sys_res["skipped"], false);
    assert_eq!(sys_res["posted_count"], 0);

    // Smoke test background ticker startup and graceful shutdown.
    let worker = SchedulerWorker::start_with_interval(app.state.clone(), Duration::from_secs(60));
    worker.close().await;
}

#[tokio::test]
async fn outbound_off_skips_scheduled_passes_without_touching_books() {
    let Some(app) = TestApp::new().await else { return };
    let mut state = app.state.clone();
    state.outbound = visibooks_server::outbound::OutboundMode::Off;

    let recurring = run_recurring_pass(&state).await.unwrap();
    assert!(recurring.skipped_outbound_off);
    assert_eq!(recurring.companies_processed, 0);
    assert_eq!(recurring.entries_posted, 0);

    let autopilot = run_autopilot_pass(&state).await.unwrap();
    assert!(autopilot.skipped_outbound_off);
}

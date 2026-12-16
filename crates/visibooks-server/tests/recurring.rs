mod common;

use chrono::{TimeZone, Utc};
use common::{TestApp, code, empty};
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::permissions::{Permission, Role};

async fn create_account(
    app: &TestApp,
    actor: &visibooks_server::Actor,
    company: Uuid,
    number: &str,
    name: &str,
    account_type: &str,
) -> Uuid {
    let res = TestApp::ok(
        app.run(
            actor,
            company,
            "account.create",
            json!({
                "number": number,
                "name": name,
                "account_type": account_type,
            }),
        )
        .await,
    );
    Uuid::parse_str(res["account"]["id"].as_str().unwrap()).unwrap()
}

fn parse_uuid(v: &Value) -> Uuid {
    Uuid::parse_str(v.as_str().expect("uuid string")).unwrap()
}

// --- Ported from spec/services/books/recurring_entries/generate_schedule_spec.rb ---

#[tokio::test]
async fn schedule_generation_frequencies_end_date_posting_day_and_idempotency() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 1, 1, 12, 0, 0).unwrap());

    let owner = app.person("Alice").await;
    let company = app.company(&owner).await;
    let exp = create_account(&app, &owner, company, "6100", "Depreciation Expense", "expense").await;
    let accum = create_account(&app, &owner, company, "1510", "Accumulated Depreciation", "asset").await;

    let lines = json!([
        { "account_id": exp, "side": "debit", "amount": 50_000 },
        { "account_id": accum, "side": "credit", "amount": 50_000 },
    ]);

    // Monthly, 12-month horizon -> 12 entries (2026-01-01..2026-12-01).
    let monthly = TestApp::ok(
        app.run(
            &owner,
            company,
            "recurring.create",
            json!({
                "name": "Monthly Dep",
                "frequency": "monthly",
                "posting_day": 1,
                "start_date": "2026-01-01",
                "schedule_horizon_months": 12,
                "lines": lines,
            }),
        )
        .await,
    );
    assert_eq!(monthly["generated_count"], 12);
    let m_sched = monthly["recurring_entry"]["scheduled_entries"].as_array().unwrap();
    assert_eq!(m_sched.len(), 12);
    assert_eq!(m_sched.first().unwrap()["scheduled_date"], "2026-01-01");
    assert_eq!(m_sched.last().unwrap()["scheduled_date"], "2026-12-01");

    // Idempotency: re-running generate_schedule on the same day creates 0 duplicates (no_change).
    let monthly_id = parse_uuid(&monthly["recurring_entry"]["id"]);
    assert_eq!(
        code(
            app.run(
                &owner,
                company,
                "recurring.generate_schedule",
                json!({ "id": monthly_id })
            )
            .await
        ),
        "no_change"
    );
    let after_idem = TestApp::ok(
        app.run(&owner, company, "recurring.get", json!({ "id": monthly_id }))
            .await,
    );
    assert_eq!(
        after_idem["recurring_entry"]["scheduled_entries"]
            .as_array()
            .unwrap()
            .len(),
        12
    );

    // Quarterly, 12-month horizon -> 4 entries.
    let quarterly = TestApp::ok(
        app.run(
            &owner,
            company,
            "recurring.create",
            json!({
                "name": "Quarterly Dep",
                "frequency": "quarterly",
                "posting_day": 1,
                "start_date": "2026-01-01",
                "schedule_horizon_months": 12,
                "lines": lines,
            }),
        )
        .await,
    );
    assert_eq!(quarterly["generated_count"], 4);
    assert_eq!(
        quarterly["recurring_entry"]["scheduled_entries"]
            .as_array()
            .unwrap()
            .len(),
        4
    );

    // Annual, 12-month horizon -> 1 entry.
    let annual = TestApp::ok(
        app.run(
            &owner,
            company,
            "recurring.create",
            json!({
                "name": "Annual Insurance",
                "frequency": "annually",
                "posting_day": 1,
                "start_date": "2026-01-01",
                "schedule_horizon_months": 12,
                "lines": lines,
            }),
        )
        .await,
    );
    assert_eq!(annual["generated_count"], 1);
    assert_eq!(
        annual["recurring_entry"]["scheduled_entries"][0]["scheduled_date"],
        "2026-01-01"
    );

    // With end_date 2026-06-30 -> 6 entries, last is 2026-06-01.
    let bounded = TestApp::ok(
        app.run(
            &owner,
            company,
            "recurring.create",
            json!({
                "name": "Six Month Lease",
                "frequency": "monthly",
                "posting_day": 1,
                "start_date": "2026-01-01",
                "end_date": "2026-06-30",
                "schedule_horizon_months": 12,
                "lines": lines,
            }),
        )
        .await,
    );
    assert_eq!(bounded["generated_count"], 6);
    let b_sched = bounded["recurring_entry"]["scheduled_entries"].as_array().unwrap();
    assert_eq!(b_sched.len(), 6);
    assert_eq!(b_sched.last().unwrap()["scheduled_date"], "2026-06-01");

    // Don't carry over fix: end_date falling exactly on a posting date (2026-06-01) IS included.
    let exact_end = TestApp::ok(
        app.run(
            &owner,
            company,
            "recurring.create",
            json!({
                "name": "Exact End Date",
                "frequency": "monthly",
                "posting_day": 1,
                "start_date": "2026-01-01",
                "end_date": "2026-06-01",
                "schedule_horizon_months": 12,
                "lines": lines,
            }),
        )
        .await,
    );
    assert_eq!(exact_end["generated_count"], 6);
    let e_sched = exact_end["recurring_entry"]["scheduled_entries"].as_array().unwrap();
    assert_eq!(e_sched.len(), 6);
    assert_eq!(e_sched.last().unwrap()["scheduled_date"], "2026-06-01");

    // posting_day = 15, 3-month horizon -> Jan 15, Feb 15, Mar 15.
    let mid_month = TestApp::ok(
        app.run(
            &owner,
            company,
            "recurring.create",
            json!({
                "name": "Mid-Month Rent",
                "frequency": "monthly",
                "posting_day": 15,
                "start_date": "2026-01-01",
                "schedule_horizon_months": 3,
                "lines": lines,
            }),
        )
        .await,
    );
    let mid_dates: Vec<&str> = mid_month["recurring_entry"]["scheduled_entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["scheduled_date"].as_str().unwrap())
        .collect();
    assert_eq!(mid_dates, vec!["2026-01-15", "2026-02-15", "2026-03-15"]);

    // Advancing clock by 1 month generates exactly 1 more entry for monthly without duplicating existing 12.
    app.set_now(Utc.with_ymd_and_hms(2026, 2, 1, 12, 0, 0).unwrap());
    let extended = TestApp::ok(
        app.run(
            &owner,
            company,
            "recurring.generate_schedule",
            json!({ "id": monthly_id }),
        )
        .await,
    );
    assert_eq!(extended["generated_count"], 1);
    let ext_sched = extended["recurring_entry"]["scheduled_entries"].as_array().unwrap();
    assert_eq!(ext_sched.len(), 13);
    assert_eq!(ext_sched.last().unwrap()["scheduled_date"], "2027-01-01");
}

// --- Ported from spec/services/books/recurring_entries/post_scheduled_entry_spec.rb ---

#[tokio::test]
async fn post_scheduled_entry_creates_rule_journal_entry_audit_event_and_enforces_guards() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 1, 1, 12, 0, 0).unwrap());

    let owner = app.person("Alice").await;
    let company = app.company(&owner).await;
    let exp = create_account(&app, &owner, company, "6100", "Depreciation Expense", "expense").await;
    let accum = create_account(&app, &owner, company, "1510", "Accumulated Depreciation", "asset").await;

    let created = TestApp::ok(
        app.run(
            &owner,
            company,
            "recurring.create",
            json!({
                "name": "Monthly Depreciation",
                "memo": "Depreciation for office equipment",
                "frequency": "monthly",
                "posting_day": 1,
                "start_date": "2026-01-01",
                "schedule_horizon_months": 6,
                "lines": [
                    { "account_id": exp, "side": "debit", "amount": 50_000, "position": 1 },
                    { "account_id": accum, "side": "credit", "amount": 50_000, "position": 2 },
                ],
            }),
        )
        .await,
    );
    let recurring_id = parse_uuid(&created["recurring_entry"]["id"]);
    let v1_id = parse_uuid(&created["recurring_entry"]["rule_version_id"]);
    let v1_sha = created["recurring_entry"]["definition_sha256"]
        .as_str()
        .unwrap()
        .to_owned();
    let sched = created["recurring_entry"]["scheduled_entries"].as_array().unwrap();
    let se1_id = parse_uuid(&sched[0]["id"]);
    let se2_id = parse_uuid(&sched[1]["id"]);
    let se3_id = parse_uuid(&sched[2]["id"]);
    let se4_id = parse_uuid(&sched[3]["id"]);

    // Shared posting path: refuses until books are opened!
    assert_eq!(
        code(
            app.run(&owner, company, "recurring.post_scheduled", json!({ "id": se1_id }))
                .await
        ),
        "ledger_start_date_missing"
    );

    // Open books at 2026-01-01.
    app.open_books(&owner, company, "2026-01-01").await;

    // Post first scheduled entry.
    let posted = TestApp::ok(
        app.run(&owner, company, "recurring.post_scheduled", json!({ "id": se1_id }))
            .await,
    );
    assert_eq!(posted["scheduled_entry"]["status"], "posted");
    let je1_id = parse_uuid(&posted["scheduled_entry"]["journal_entry_id"]);
    assert_eq!(posted["scheduled_entry"]["rule_version_id"], v1_id.to_string());
    assert_eq!(posted["rule_version"]["version_number"], 1);
    assert_eq!(posted["rule_version"]["definition_sha256"], v1_sha);

    let je1 = &posted["journal_entry"];
    assert_eq!(je1["id"], je1_id.to_string());
    assert_eq!(je1["status"], "posted");
    assert_eq!(je1["entry_date"], "2026-01-01");
    assert_eq!(je1["memo"], "Depreciation for office equipment");
    assert_eq!(je1["source"], "rule");
    assert_eq!(je1["lines"].as_array().unwrap().len(), 2);
    assert_eq!(je1["lines"][0]["account_id"], exp.to_string());
    assert_eq!(je1["lines"][0]["side"], "debit");
    assert_eq!(je1["lines"][0]["amount"], 50_000);
    assert_eq!(je1["lines"][1]["account_id"], accum.to_string());
    assert_eq!(je1["lines"][1]["side"], "credit");
    assert_eq!(je1["lines"][1]["amount"], 50_000);

    // Audit event recurring.entry_posted carries version number & definition SHA-256.
    let events = TestApp::ok(
        app.run(
            &owner,
            company,
            "event.list",
            json!({ "kind": "recurring.entry_posted" }),
        )
        .await,
    );
    let ev = &events["events"][0];
    assert_eq!(ev["payload"]["scheduled_entry_id"], se1_id.to_string());
    assert_eq!(ev["payload"]["journal_entry_id"], je1_id.to_string());
    assert_eq!(ev["payload"]["recurring_entry_name"], "Monthly Depreciation");
    assert_eq!(ev["payload"]["rule_version"], 1);
    assert_eq!(ev["payload"]["rule_definition_sha256"], v1_sha);
    assert_eq!(ev["payload"]["scheduled_date"], "2026-01-01");

    // Refuses to post if already posted.
    assert_eq!(
        code(
            app.run(&owner, company, "recurring.post_scheduled", json!({ "id": se1_id }))
                .await
        ),
        "scheduled_entry_not_pending"
    );

    // Refuses to post if skipped.
    TestApp::ok(
        app.run(&owner, company, "recurring.skip", json!({ "id": se3_id }))
            .await,
    );
    assert_eq!(
        code(
            app.run(&owner, company, "recurring.post_scheduled", json!({ "id": se3_id }))
                .await
        ),
        "scheduled_entry_not_pending"
    );
    assert_eq!(
        code(
            app.run(&owner, company, "recurring.skip", json!({ "id": se3_id }))
                .await
        ),
        "scheduled_entry_not_pending"
    );

    // Refuses to post if recurring entry is paused.
    TestApp::ok(
        app.run(&owner, company, "recurring.pause", json!({ "id": recurring_id }))
            .await,
    );
    assert_eq!(
        code(
            app.run(&owner, company, "recurring.post_scheduled", json!({ "id": se2_id }))
                .await
        ),
        "recurring_entry_not_active"
    );
    // Resume (reuses content-addressed v1!).
    let resumed = TestApp::ok(
        app.run(&owner, company, "recurring.resume", json!({ "id": recurring_id }))
            .await,
    );
    assert_eq!(resumed["recurring_entry"]["status"], "active");
    assert_eq!(resumed["recurring_entry"]["rule_version"], 1);
    assert_eq!(resumed["recurring_entry"]["definition_sha256"], v1_sha);

    // Update template lines (50_000 -> 75_000): se2 uses updated amounts & new rule version.
    let updated = TestApp::ok(
        app.run(
            &owner,
            company,
            "recurring.update",
            json!({
                "id": recurring_id,
                "lines": [
                    { "account_id": exp, "side": "debit", "amount": 75_000, "position": 1 },
                    { "account_id": accum, "side": "credit", "amount": 75_000, "position": 2 },
                ],
            }),
        )
        .await,
    );
    let v_updated_num = updated["recurring_entry"]["rule_version"].as_i64().unwrap();
    let v_updated_sha = updated["recurring_entry"]["definition_sha256"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(v_updated_num > 1);
    assert_ne!(v_updated_sha, v1_sha);

    let posted2 = TestApp::ok(
        app.run(&owner, company, "recurring.post_scheduled", json!({ "id": se2_id }))
            .await,
    );
    assert_eq!(posted2["journal_entry"]["lines"][0]["amount"], 75_000);
    assert_eq!(posted2["journal_entry"]["lines"][1]["amount"], 75_000);
    assert_eq!(posted2["rule_version"]["version_number"], v_updated_num);
    assert_eq!(posted2["rule_version"]["definition_sha256"], v_updated_sha);

    // Period closed refuses posting.
    let apr = TestApp::ok(
        app.run(
            &owner,
            company,
            "period.create",
            json!({ "name": "April 2026", "start_date": "2026-04-01", "end_date": "2026-04-30" }),
        )
        .await,
    );
    let apr_id = parse_uuid(&apr["period"]["id"]);
    TestApp::ok(app.run(&owner, company, "period.close", json!({ "id": apr_id })).await);
    assert_eq!(
        code(
            app.run(&owner, company, "recurring.post_scheduled", json!({ "id": se4_id }))
                .await
        ),
        "period_not_open"
    );
}

#[tokio::test]
async fn line_contacts_are_copied_onto_posted_entry_and_default_memo_is_used() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 1, 15, 12, 0, 0).unwrap());

    let owner = app.person("Alice").await;
    let company = app.company(&owner).await;
    app.open_books(&owner, company, "2026-01-01").await;

    let rent = create_account(&app, &owner, company, "6200", "Rent Expense", "expense").await;
    let cash = create_account(&app, &owner, company, "1000", "Cash", "asset").await;
    let landlord: Uuid = TestApp::ok(
        app.run(
            &owner,
            company,
            "contact.create",
            json!({ "name": "Landlord LLC", "contact_type": "vendor" }),
        )
        .await,
    )["contact"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let other_contact: Uuid = TestApp::ok(
        app.run(
            &owner,
            company,
            "contact.create",
            json!({ "name": "Other Partner", "contact_type": "both" }),
        )
        .await,
    )["contact"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    // Case 1: single contact on one line, no memo -> default memo "Recurring: <name>" + line & entry contact copied.
    let single = TestApp::ok(
        app.run(
            &owner,
            company,
            "recurring.create",
            json!({
                "name": "Office Rent",
                "frequency": "monthly",
                "posting_day": 1,
                "start_date": "2026-01-01",
                "schedule_horizon_months": 2,
                "source": "fixed_asset",
                "lines": [
                    { "account_id": rent, "side": "debit", "amount": 200_000, "contact_id": landlord },
                    { "account_id": cash, "side": "credit", "amount": 200_000 },
                ],
            }),
        )
        .await,
    );
    assert_eq!(single["recurring_entry"]["source"], "fixed_asset");
    let se_id = parse_uuid(&single["recurring_entry"]["scheduled_entries"][0]["id"]);
    let posted = TestApp::ok(
        app.run(&owner, company, "recurring.post_scheduled", json!({ "id": se_id }))
            .await,
    );
    assert_eq!(posted["journal_entry"]["memo"], "Recurring: Office Rent");
    assert_eq!(posted["journal_entry"]["contact_id"], landlord.to_string());
    assert_eq!(posted["journal_entry"]["lines"][0]["contact_id"], landlord.to_string());
    assert!(posted["journal_entry"]["lines"][1]["contact_id"].is_null());

    // Case 2: distinct contacts on two lines -> each line preserves its contact_id; entry contact_id is null.
    let multi = TestApp::ok(
        app.run(
            &owner,
            company,
            "recurring.create",
            json!({
                "name": "Split Allocation",
                "frequency": "monthly",
                "posting_day": 1,
                "start_date": "2026-01-01",
                "schedule_horizon_months": 2,
                "lines": [
                    { "account_id": rent, "side": "debit", "amount": 100_000, "contact_id": landlord },
                    { "account_id": cash, "side": "credit", "amount": 100_000, "contact_id": other_contact },
                ],
            }),
        )
        .await,
    );
    let se_multi_id = parse_uuid(&multi["recurring_entry"]["scheduled_entries"][0]["id"]);
    let posted_multi = TestApp::ok(
        app.run(
            &owner,
            company,
            "recurring.post_scheduled",
            json!({ "id": se_multi_id }),
        )
        .await,
    );
    assert!(posted_multi["journal_entry"]["contact_id"].is_null());
    assert_eq!(
        posted_multi["journal_entry"]["lines"][0]["contact_id"],
        landlord.to_string()
    );
    assert_eq!(
        posted_multi["journal_entry"]["lines"][1]["contact_id"],
        other_contact.to_string()
    );
}

#[tokio::test]
async fn editing_schedule_parameters_regenerates_and_removes_stale_pending_entries() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 1, 1, 12, 0, 0).unwrap());

    let owner = app.person("Alice").await;
    let company = app.company(&owner).await;
    app.open_books(&owner, company, "2026-01-01").await;

    let exp = create_account(&app, &owner, company, "6100", "Expense", "expense").await;
    let cash = create_account(&app, &owner, company, "1000", "Cash", "asset").await;

    let created = TestApp::ok(
        app.run(
            &owner,
            company,
            "recurring.create",
            json!({
                "name": "Retainer",
                "frequency": "monthly",
                "posting_day": 1,
                "start_date": "2026-01-01",
                "schedule_horizon_months": 6,
                "lines": [
                    { "account_id": exp, "side": "debit", "amount": 10_000 },
                    { "account_id": cash, "side": "credit", "amount": 10_000 },
                ],
            }),
        )
        .await,
    );
    let recurring_id = parse_uuid(&created["recurring_entry"]["id"]);
    let sched = created["recurring_entry"]["scheduled_entries"].as_array().unwrap();
    assert_eq!(sched.len(), 6);

    // Post Jan 1 and skip Feb 1; Mar 1..Jun 1 remain pending.
    let jan_id = parse_uuid(&sched[0]["id"]);
    let feb_id = parse_uuid(&sched[1]["id"]);
    TestApp::ok(
        app.run(&owner, company, "recurring.post_scheduled", json!({ "id": jan_id }))
            .await,
    );
    TestApp::ok(
        app.run(&owner, company, "recurring.skip", json!({ "id": feb_id }))
            .await,
    );

    // Change posting_day from 1 -> 15 and frequency monthly -> quarterly and start_date -> 2026-03-01.
    let updated = TestApp::ok(
        app.run(
            &owner,
            company,
            "recurring.update",
            json!({
                "id": recurring_id,
                "frequency": "quarterly",
                "posting_day": 15,
                "start_date": "2026-03-01",
            }),
        )
        .await,
    );
    // The 4 stale pending entries (Mar 1, Apr 1, May 1, Jun 1) are removed;
    // new quarterly dates from Mar 1 on day 15 within 6-month horizon (< 2026-07-01): Mar 15, Jun 15.
    assert_eq!(updated["removed_count"], 4);
    assert_eq!(updated["generated_count"], 2);

    let after_sched = updated["recurring_entry"]["scheduled_entries"].as_array().unwrap();
    let pairs: Vec<(&str, &str)> = after_sched
        .iter()
        .map(|s| (s["scheduled_date"].as_str().unwrap(), s["status"].as_str().unwrap()))
        .collect();
    assert_eq!(
        pairs,
        vec![
            ("2026-01-01", "posted"),
            ("2026-02-01", "skipped"),
            ("2026-03-15", "pending"),
            ("2026-06-15", "pending"),
        ]
    );
}

#[tokio::test]
async fn post_due_isolates_failures_and_respects_required_segments_and_date_gate() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 5, 12, 0, 0).unwrap());

    let owner = app.person("Alice").await;
    let company = app.company(&owner).await;
    app.open_books(&owner, company, "2026-01-01").await;

    let exp = create_account(&app, &owner, company, "6100", "Expense", "expense").await;
    let seg_exp = create_account(&app, &owner, company, "6200", "Segmented Expense", "expense").await;
    let cash = create_account(&app, &owner, company, "1000", "Cash", "asset").await;

    // Close February 2026 so Feb 1 fails while Jan 1 and Mar 1 succeed!
    let feb = TestApp::ok(
        app.run(
            &owner,
            company,
            "period.create",
            json!({ "name": "February 2026", "start_date": "2026-02-01", "end_date": "2026-02-28" }),
        )
        .await,
    );
    let feb_id = parse_uuid(&feb["period"]["id"]);
    TestApp::ok(app.run(&owner, company, "period.close", json!({ "id": feb_id })).await);

    // Enable segmentation and require a segment on `seg_exp`.
    TestApp::ok(
        app.run(
            &owner,
            company,
            "settings.update",
            json!({ "segmentation_enabled": true }),
        )
        .await,
    );
    let st = TestApp::ok(
        app.run(
            &owner,
            company,
            "segment_type.create",
            json!({ "name": "Department", "code": "dept" }),
        )
        .await,
    );
    let st_id = parse_uuid(&st["segment_type"]["id"]);
    TestApp::ok(
        app.run(
            &owner,
            company,
            "segment_requirement.set",
            json!({ "account_id": seg_exp, "segment_type_ids": [st_id] }),
        )
        .await,
    );

    // Active recurring entry 1: Jan 1 (open), Feb 1 (closed), Mar 1 (open), Apr 1 (future).
    TestApp::ok(
        app.run(
            &owner,
            company,
            "recurring.create",
            json!({
                "name": "Regular Rent",
                "frequency": "monthly",
                "posting_day": 1,
                "start_date": "2026-01-01",
                "schedule_horizon_months": 3,
                "lines": [
                    { "account_id": exp, "side": "debit", "amount": 10_000 },
                    { "account_id": cash, "side": "credit", "amount": 10_000 },
                ],
            }),
        )
        .await,
    );

    // Active recurring entry 2 using seg_exp: fails due to missing_required_segment!
    TestApp::ok(
        app.run(
            &owner,
            company,
            "recurring.create",
            json!({
                "name": "Needs Segment",
                "frequency": "monthly",
                "posting_day": 1,
                "start_date": "2026-03-01",
                "schedule_horizon_months": 2,
                "lines": [
                    { "account_id": seg_exp, "side": "debit", "amount": 5_000 },
                    { "account_id": cash, "side": "credit", "amount": 5_000 },
                ],
            }),
        )
        .await,
    );

    // Paused recurring entry: should NOT be attempted by post_due.
    let paused = TestApp::ok(
        app.run(
            &owner,
            company,
            "recurring.create",
            json!({
                "name": "Paused Entry",
                "frequency": "monthly",
                "posting_day": 1,
                "start_date": "2026-01-01",
                "schedule_horizon_months": 2,
                "lines": [
                    { "account_id": exp, "side": "debit", "amount": 2_000 },
                    { "account_id": cash, "side": "credit", "amount": 2_000 },
                ],
            }),
        )
        .await,
    );
    TestApp::ok(
        app.run(
            &owner,
            company,
            "recurring.pause",
            json!({ "id": paused["recurring_entry"]["id"] }),
        )
        .await,
    );

    // Run post_due as of 2026-03-05.
    let due_res = TestApp::ok(app.run(&owner, company, "recurring.post_due", empty()).await);
    assert_eq!(due_res["posted"].as_array().unwrap().len(), 2);
    assert_eq!(due_res["journal_entry_ids"].as_array().unwrap().len(), 2);
    let errs = due_res["errors"].as_array().unwrap();
    assert_eq!(errs.len(), 2);
    let err_codes: Vec<&str> = errs.iter().map(|e| e["code"].as_str().unwrap()).collect();
    assert!(err_codes.contains(&"period_not_open"), "got {err_codes:?}");
    assert!(err_codes.contains(&"missing_required_segment"), "got {err_codes:?}");

    // Verify no orphaned draft journal entries were left behind by failed items!
    let drafts = TestApp::ok(
        app.run(&owner, company, "journal.list", json!({ "status": "draft" }))
            .await,
    );
    assert_eq!(drafts["journal_entries"].as_array().unwrap().len(), 0);

    // Running post_due again when only failing entries remain returns posted=[] and errors=[...].
    let retry_res = TestApp::ok(app.run(&owner, company, "recurring.post_due", empty()).await);
    assert_eq!(retry_res["posted"].as_array().unwrap().len(), 0);
    assert_eq!(retry_res["errors"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn sign_off_roles_terminate_confirm_preview_immutability_and_rls() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 1, 1, 12, 0, 0).unwrap());

    let owner = app.person("Owner").await;
    let viewer = app.person("Viewer").await;
    let company_a = app.company(&owner).await;
    let company_b = app.company(&owner).await;
    app.grant(company_a, &viewer, Role::Viewer).await;
    app.open_books(&owner, company_a, "2026-01-01").await;

    let (agent, _) = app
        .agent(
            company_a,
            &owner,
            &[Permission::Read, Permission::Prepare, Permission::Post],
        )
        .await;

    let exp = create_account(&app, &owner, company_a, "6100", "Expense", "expense").await;
    let cash = create_account(&app, &owner, company_a, "1000", "Cash", "asset").await;

    let create_payload = json!({
        "name": "Monthly SaaS",
        "frequency": "monthly",
        "posting_day": 1,
        "start_date": "2026-01-01",
        "schedule_horizon_months": 3,
        "lines": [
            { "account_id": exp, "side": "debit", "amount": 9_900 },
            { "account_id": cash, "side": "credit", "amount": 9_900 },
        ],
    });

    // Preview rolls back cleanly.
    let preview = TestApp::ok(
        app.preview(&owner, company_a, "recurring.create", create_payload.clone())
            .await,
    );
    assert_eq!(preview["preview"], true);
    let list_before = TestApp::ok(app.run(&owner, company_a, "recurring.list", empty()).await);
    assert_eq!(list_before["recurring_entries"].as_array().unwrap().len(), 0);

    // Viewer is forbidden on writes; agent gets person_only on create.
    assert_eq!(
        code(
            app.run(&viewer, company_a, "recurring.create", create_payload.clone())
                .await
        ),
        "forbidden"
    );
    assert_eq!(
        code(
            app.run(&agent, company_a, "recurring.create", create_payload.clone())
                .await
        ),
        "person_only"
    );

    // Owner creates.
    let created = TestApp::ok(app.run(&owner, company_a, "recurring.create", create_payload).await);
    let rec_id = parse_uuid(&created["recurring_entry"]["id"]);
    let se_id = parse_uuid(&created["recurring_entry"]["scheduled_entries"][0]["id"]);

    // Viewer and Agent can read list, get, list_scheduled, versions.
    for actor in [&viewer, &agent] {
        TestApp::ok(app.run(actor, company_a, "recurring.list", empty()).await);
        TestApp::ok(
            app.run(actor, company_a, "recurring.get", json!({ "id": rec_id }))
                .await,
        );
        TestApp::ok(
            app.run(
                actor,
                company_a,
                "recurring.list_scheduled",
                json!({ "recurring_entry_id": rec_id }),
            )
            .await,
        );
        TestApp::ok(
            app.run(actor, company_a, "recurring.versions", json!({ "id": rec_id }))
                .await,
        );
    }

    // Agent is blocked by person_only on update, resume, terminate, post_due, post_scheduled, skip.
    assert_eq!(
        code(
            app.run(
                &agent,
                company_a,
                "recurring.update",
                json!({ "id": rec_id, "name": "X" })
            )
            .await
        ),
        "person_only"
    );
    assert_eq!(
        code(
            app.run(&agent, company_a, "recurring.resume", json!({ "id": rec_id }))
                .await
        ),
        "person_only"
    );
    assert_eq!(
        code(
            app.run(&agent, company_a, "recurring.terminate", json!({ "id": rec_id }))
                .await
        ),
        "person_only"
    );
    assert_eq!(
        code(app.run(&agent, company_a, "recurring.post_due", empty()).await),
        "person_only"
    );
    assert_eq!(
        code(
            app.run(&agent, company_a, "recurring.post_scheduled", json!({ "id": se_id }))
                .await
        ),
        "person_only"
    );
    assert_eq!(
        code(
            app.run(&agent, company_a, "recurring.skip", json!({ "id": se_id }))
                .await
        ),
        "person_only"
    );

    // Agent CAN run recurring.pause and recurring.generate_schedule!
    let paused_by_agent = TestApp::ok(
        app.run(&agent, company_a, "recurring.pause", json!({ "id": rec_id }))
            .await,
    );
    assert_eq!(paused_by_agent["recurring_entry"]["status"], "paused");
    app.set_now(Utc.with_ymd_and_hms(2026, 2, 1, 12, 0, 0).unwrap());
    let gen_by_agent = TestApp::ok(
        app.run(
            &agent,
            company_a,
            "recurring.generate_schedule",
            json!({ "id": rec_id }),
        )
        .await,
    );
    assert_eq!(gen_by_agent["generated_count"], 1);

    // Viewer cannot pause or generate_schedule.
    assert_eq!(
        code(
            app.run(&viewer, company_a, "recurring.pause", json!({ "id": rec_id }))
                .await
        ),
        "forbidden"
    );
    assert_eq!(
        code(
            app.run(
                &viewer,
                company_a,
                "recurring.generate_schedule",
                json!({ "id": rec_id })
            )
            .await
        ),
        "forbidden"
    );

    // Terminate requires Confirmed (preview + confirm_token).
    assert_eq!(
        code(
            app.run(&owner, company_a, "recurring.terminate", json!({ "id": rec_id }))
                .await
        ),
        "needs_confirmation"
    );
    let terminated = TestApp::ok(
        app.confirm(&owner, company_a, "recurring.terminate", json!({ "id": rec_id }))
            .await,
    );
    assert_eq!(terminated["recurring_entry"]["status"], "terminated");

    // Terminated entry cannot be edited, paused, resumed, terminated again, or have schedule generated.
    assert_eq!(
        code(
            app.run(
                &owner,
                company_a,
                "recurring.update",
                json!({ "id": rec_id, "name": "Nope" })
            )
            .await
        ),
        "recurring_entry_terminated"
    );
    assert_eq!(
        code(
            app.run(&owner, company_a, "recurring.pause", json!({ "id": rec_id }))
                .await
        ),
        "recurring_entry_not_active"
    );
    assert_eq!(
        code(
            app.run(&owner, company_a, "recurring.resume", json!({ "id": rec_id }))
                .await
        ),
        "recurring_entry_not_paused"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                company_a,
                "recurring.generate_schedule",
                json!({ "id": rec_id })
            )
            .await
        ),
        "recurring_entry_terminated"
    );
    assert_eq!(
        code(
            app.confirm(&owner, company_a, "recurring.terminate", json!({ "id": rec_id }))
                .await
        ),
        "recurring_entry_terminated"
    );

    // Rule versions are strictly immutable at the database level.
    {
        let mut tx = app.store.begin(company_a).await.unwrap();
        let upd_err = sqlx::query("UPDATE recurring_rule_versions SET source = 'hacked'")
            .execute(&mut *tx)
            .await
            .unwrap_err();
        assert!(upd_err.to_string().contains("immutable"), "{upd_err}");
        tx.rollback().await.unwrap();

        let mut tx2 = app.store.begin(company_a).await.unwrap();
        let del_err = sqlx::query("DELETE FROM recurring_rule_versions")
            .execute(&mut *tx2)
            .await
            .unwrap_err();
        assert!(del_err.to_string().contains("immutable"), "{del_err}");
        tx2.rollback().await.unwrap();
    }

    // RLS isolation: company_b cannot see company_a's recurring entries or scheduled entries.
    let list_b = TestApp::ok(app.run(&owner, company_b, "recurring.list", empty()).await);
    assert_eq!(list_b["recurring_entries"].as_array().unwrap().len(), 0);
    assert_eq!(
        code(
            app.run(&owner, company_b, "recurring.get", json!({ "id": rec_id }))
                .await
        ),
        "not_found"
    );
    assert_eq!(
        code(
            app.run(&owner, company_b, "recurring.post_scheduled", json!({ "id": se_id }))
                .await
        ),
        "not_found"
    );
}

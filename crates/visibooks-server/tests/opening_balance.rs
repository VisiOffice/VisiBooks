mod common;

use axum::body::Body;
use axum::http::Request;
use chrono::{NaiveDate, TimeZone, Utc};
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::ledger::{EntryKind, EntrySource, EntryType, Side};
use visibooks_domain::permissions::{Permission, Role};
use visibooks_store::journal::{self, NewJournalEntry, NewJournalLine};
use visibooks_store::periods;

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).unwrap()
}

async fn create_account(app: &TestApp, actor: &visibooks_server::Actor, company: Uuid, input: Value) -> Uuid {
    let v = TestApp::ok(app.run(actor, company, "account.create", input).await);
    Uuid::parse_str(v["account"]["id"].as_str().unwrap()).unwrap()
}

async fn mcp(app: &TestApp, key: &str, body: Value) -> Value {
    let req = Request::post("/mcp")
        .header("authorization", format!("Bearer {key}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let res = visibooks_server::router(app.state.clone()).oneshot(req).await.unwrap();
    serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap()
}

#[tokio::test]
async fn get_returns_empty_state_before_opening_balance_is_set() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    let res = TestApp::ok(app.run(&owner, c, "opening_balance.get", empty()).await);
    assert!(res["ledger_start_date"].is_null());
    assert!(res["opening_entry"].is_null());
    assert!(res["active_version"].is_null());
    assert_eq!(res["locked"], false);
    assert_eq!(res["loan_suggestions"], json!([]));

    let versions = TestApp::ok(app.run(&owner, c, "opening_balance.versions", empty()).await);
    assert_eq!(versions["versions"], json!([]));
}

#[tokio::test]
async fn permissions_person_only_confirmed_preview_and_mcp_visibility() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let viewer = app.person("Viewer").await;
    let c = app.company(&owner).await;
    app.grant(c, &viewer, Role::Viewer).await;

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Cash", "number": "1010", "account_type": "asset", "sub_type": "cash" }),
    )
    .await;

    let input = json!({
        "ledger_start_date": "2026-01-01",
        "lines": [{ "account_id": cash, "debit": 50_000, "credit": 0 }]
    });

    // Viewer can read, cannot save.
    TestApp::ok(app.run(&viewer, c, "opening_balance.get", empty()).await);
    TestApp::ok(app.run(&viewer, c, "opening_balance.versions", empty()).await);
    assert_eq!(
        code(app.preview(&viewer, c, "opening_balance.save", input.clone()).await),
        "forbidden"
    );

    // Agent (even with Post scope) gets person_only and MCP hides write tools.
    let (agent, key) = app
        .agent(c, &owner, &[Permission::Read, Permission::Prepare, Permission::Post])
        .await;
    TestApp::ok(app.run(&agent, c, "opening_balance.get", empty()).await);
    TestApp::ok(app.run(&agent, c, "opening_balance.versions", empty()).await);
    assert_eq!(
        code(app.preview(&agent, c, "opening_balance.save", input.clone()).await),
        "person_only"
    );
    assert_eq!(
        code(
            app.preview(
                &agent,
                c,
                "opening_balance.import",
                json!({ "ledger_start_date": "2026-01-01", "accounts": [] })
            )
            .await
        ),
        "person_only"
    );

    let tools = mcp(&app, &key, json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })).await;
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"opening_balance_get"));
    assert!(names.contains(&"opening_balance_versions"));
    assert!(!names.contains(&"opening_balance_save"));
    assert!(!names.contains(&"opening_balance_import"));

    // Confirmed tier: direct run without confirm_token is refused.
    assert_eq!(
        code(app.run(&owner, c, "opening_balance.save", input.clone()).await),
        "needs_confirmation"
    );

    // Preview shows exact effect (including Opening Equity plug) and rolls back cleanly.
    let preview = TestApp::ok(app.preview(&owner, c, "opening_balance.save", input.clone()).await);
    assert_eq!(preview["preview"], true);
    assert!(preview["confirm_token"].as_str().is_some());
    assert_eq!(preview["ledger_start_date"], "2026-01-01");
    assert_eq!(preview["opening_entry"]["status"], "posted");
    assert_eq!(preview["opening_entry"]["total_debits"], 50_000);
    assert_eq!(preview["active_version"]["version_number"], 1);

    // After preview rollback, nothing persisted: no start date, no period, no Opening Equity, no entry.
    let after_preview = TestApp::ok(app.run(&owner, c, "opening_balance.get", empty()).await);
    assert!(after_preview["ledger_start_date"].is_null());
    assert!(after_preview["opening_entry"].is_null());
    assert!(after_preview["active_version"].is_null());
    let accts = TestApp::ok(app.run(&owner, c, "account.list", empty()).await);
    assert_eq!(accts["accounts"].as_array().unwrap().len(), 1);
    let periods_res = TestApp::ok(app.run(&owner, c, "period.list", empty()).await);
    assert_eq!(periods_res["periods"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn save_creates_opening_entry_plugs_opening_equity_creates_period_and_versions() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Alice").await;
    let c = app.company(&owner).await;

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Cash", "number": "1010", "account_type": "asset", "sub_type": "cash" }),
    )
    .await;
    let ar = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Accounts Receivable", "number": "1100", "account_type": "asset", "sub_type": "accounts_receivable" }),
    )
    .await;
    let ap = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Accounts Payable", "number": "2000", "account_type": "liability", "sub_type": "accounts_payable" }),
    )
    .await;

    let saved = TestApp::ok(
        app.confirm(
            &owner,
            c,
            "opening_balance.save",
            json!({
                "ledger_start_date": "2026-01-01",
                "lines": [
                    { "account_id": cash, "debit": 50_000, "credit": 0 },
                    { "account_id": ar, "debit": 12_000, "credit": 0 },
                    { "account_id": ap, "debit": 0, "credit": 8_000 }
                ],
                "evidence": { "note": "Initial setup" }
            }),
        )
        .await,
    );

    assert_eq!(saved["ledger_start_date"], "2026-01-01");
    assert_eq!(saved["locked"], false);
    assert_eq!(saved["opening_entry"]["status"], "posted");
    assert_eq!(saved["opening_entry"]["kind"], "opening");
    assert_eq!(saved["opening_entry"]["entry_date"], "2026-01-01");
    assert_eq!(saved["opening_entry"]["total_debits"], 62_000);
    assert_eq!(saved["opening_entry"]["total_credits"], 62_000);

    // Auto-created Opening Equity offset line: 50_000 + 12_000 - 8_000 = 54_000 credit.
    let lines = saved["opening_entry"]["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 4);
    let oe_line = lines.iter().find(|l| l["account_name"] == "Opening Equity").unwrap();
    assert_eq!(oe_line["side"], "credit");
    assert_eq!(oe_line["amount"], 54_000);
    assert_eq!(oe_line["account_number"], "3010");

    // Auto-created period covers Jan 2026.
    let periods_res = TestApp::ok(app.run(&owner, c, "period.list", empty()).await);
    let periods_arr = periods_res["periods"].as_array().unwrap();
    assert_eq!(periods_arr.len(), 1);
    assert_eq!(periods_arr[0]["start_date"], "2026-01-01");
    assert_eq!(periods_arr[0]["end_date"], "2026-01-31");

    // Version 1 recorded with full line snapshot including account_number and account_name.
    let v1 = &saved["active_version"];
    assert_eq!(v1["version_number"], 1);
    assert_eq!(v1["source"], "manual");
    assert_eq!(v1["lifecycle_status"], "active");
    assert_eq!(v1["ledger_start_date"], "2026-01-01");
    assert_eq!(v1["journal_entry_reference_id"], saved["opening_entry"]["id"]);
    assert_eq!(v1["evidence"], json!({ "note": "Initial setup" }));
    assert!(v1["supersedes_id"].is_null());
    let snap_lines = v1["snapshot"]["lines"].as_array().unwrap();
    assert_eq!(snap_lines.len(), 4);
    assert!(snap_lines.iter().any(|l| l["account_id"] == cash.to_string()
        && l["account_number"] == "1010"
        && l["account_name"] == "Cash"
        && l["debit_amount_minor"] == 50_000));

    // Settings and setup.status both reflect the start date & posted opening balance.
    let st = TestApp::ok(app.run(&owner, c, "settings.get", empty()).await);
    assert_eq!(st["settings"]["ledger_start_date"], "2026-01-01");
    let setup = TestApp::ok(app.run(&owner, c, "setup.status", empty()).await);
    assert_eq!(setup["has_ledger_start_date"], true);
    assert_eq!(setup["has_opening_balances"], true);

    // Events emitted include opening_balance.created.
    let events = TestApp::ok(app.run(&owner, c, "event.list", empty()).await);
    let ob_event = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "opening_balance.created")
        .unwrap();
    assert_eq!(ob_event["payload"]["version_number"], 1);
    assert_eq!(ob_event["payload"]["reopened_reconciliation_ids"], json!([]));
}

#[tokio::test]
async fn strips_user_supplied_opening_equity_and_zero_lines_and_reuses_existing_period() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Cash", "number": "1010", "account_type": "asset" }),
    )
    .await;
    let ap = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Accounts Payable", "number": "2000", "account_type": "liability" }),
    )
    .await;
    let oe = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Opening Equity", "number": "3050", "account_type": "equity", "sub_type": "owners_equity" }),
    )
    .await;

    TestApp::ok(
        app.run(
            &owner,
            c,
            "period.create",
            json!({ "name": "Jan 2026", "start_date": "2026-01-01", "end_date": "2026-01-31" }),
        )
        .await,
    );

    let saved = TestApp::ok(
        app.confirm(
            &owner,
            c,
            "opening_balance.save",
            json!({
                "ledger_start_date": "2026-01-01",
                "lines": [
                    { "account_id": cash, "debit": 10_000, "credit": 0 },
                    { "account_id": oe, "debit": 0, "credit": 99_999 },
                    { "account_id": ap, "debit": 0, "credit": 0 },
                    { "account_id": ap, "debit": 0, "credit": 5_000 }
                ]
            }),
        )
        .await,
    );

    // Reused the existing period instead of creating another.
    let periods_res = TestApp::ok(app.run(&owner, c, "period.list", empty()).await);
    assert_eq!(periods_res["periods"].as_array().unwrap().len(), 1);

    // User's 99_999 Opening Equity line stripped; system plugged 5_000 credit to existing OE account.
    let lines = saved["opening_entry"]["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 3);
    let oe_line = lines.iter().find(|l| l["account_id"] == oe.to_string()).unwrap();
    assert_eq!(oe_line["side"], "credit");
    assert_eq!(oe_line["amount"], 5_000);
    assert_eq!(oe_line["account_number"], "3050");
}

#[tokio::test]
async fn upsert_replaces_in_place_supersedes_version_allows_backward_shift_and_start_fresh() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Cash", "number": "1010", "account_type": "asset" }),
    )
    .await;
    let ap = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Accounts Payable", "number": "2000", "account_type": "liability" }),
    )
    .await;

    let first = TestApp::ok(
        app.confirm(
            &owner,
            c,
            "opening_balance.save",
            json!({
                "ledger_start_date": "2026-01-01",
                "lines": [
                    { "account_id": cash, "debit": 50_000, "credit": 0 },
                    { "account_id": ap, "debit": 0, "credit": 8_000 }
                ]
            }),
        )
        .await,
    );
    let first_entry_id = first["opening_entry"]["id"].as_str().unwrap().to_owned();
    let v1_id = first["active_version"]["id"].as_str().unwrap().to_owned();

    // Second save updates in place, keeping the same opening entry id and superseding v1.
    app.set_now(Utc.with_ymd_and_hms(2026, 1, 16, 12, 0, 0).unwrap());
    let second = TestApp::ok(
        app.confirm(
            &owner,
            c,
            "opening_balance.save",
            json!({
                "ledger_start_date": "2026-01-01",
                "lines": [
                    { "account_id": cash, "debit": 99_000, "credit": 0 },
                    { "account_id": ap, "debit": 0, "credit": 5_000 }
                ]
            }),
        )
        .await,
    );
    assert_eq!(second["opening_entry"]["id"], first_entry_id);
    assert_eq!(second["opening_entry"]["total_debits"], 99_000);
    assert_eq!(second["active_version"]["version_number"], 2);
    assert_eq!(second["active_version"]["supersedes_id"], v1_id);
    let v2_id = second["active_version"]["id"].as_str().unwrap().to_owned();

    // Backward start-date shift expands the ledger window (Jan 1 -> Dec 1).
    app.set_now(Utc.with_ymd_and_hms(2026, 1, 17, 12, 0, 0).unwrap());
    let third = TestApp::ok(
        app.confirm(
            &owner,
            c,
            "opening_balance.save",
            json!({
                "ledger_start_date": "2025-12-01",
                "lines": [
                    { "account_id": cash, "debit": 40_000, "credit": 0 },
                    { "account_id": ap, "debit": 0, "credit": 40_000 }
                ]
            }),
        )
        .await,
    );
    assert_eq!(third["ledger_start_date"], "2025-12-01");
    assert_eq!(third["opening_entry"]["id"], first_entry_id);
    assert_eq!(third["opening_entry"]["entry_date"], "2025-12-01");
    // Balanced lines need no Opening Equity plug.
    assert_eq!(third["opening_entry"]["lines"].as_array().unwrap().len(), 2);
    assert_eq!(third["active_version"]["version_number"], 3);
    assert_eq!(third["active_version"]["supersedes_id"], v2_id);

    // Start fresh (empty lines): destroys the opening entry, keeps the date, records v4.
    app.set_now(Utc.with_ymd_and_hms(2026, 1, 18, 12, 0, 0).unwrap());
    let fourth = TestApp::ok(
        app.confirm(
            &owner,
            c,
            "opening_balance.save",
            json!({
                "ledger_start_date": "2026-01-01",
                "lines": []
            }),
        )
        .await,
    );
    assert_eq!(fourth["ledger_start_date"], "2026-01-01");
    assert!(fourth["opening_entry"].is_null());
    assert_eq!(fourth["active_version"]["version_number"], 4);
    assert!(fourth["active_version"]["journal_entry_reference_id"].is_null());
    assert_eq!(fourth["active_version"]["snapshot"]["lines"], json!([]));

    // Verify full version history chain v4 -> v3 -> v2 -> v1.
    let hist = TestApp::ok(app.run(&owner, c, "opening_balance.versions", empty()).await);
    let versions = hist["versions"].as_array().unwrap();
    assert_eq!(versions.len(), 4);
    assert_eq!(versions[0]["version_number"], 4);
    assert_eq!(versions[0]["lifecycle_status"], "active");
    assert_eq!(versions[1]["version_number"], 3);
    assert_eq!(versions[1]["lifecycle_status"], "superseded");
    assert_eq!(versions[1]["end_reason"], "opening_balance_replaced");
    assert_eq!(versions[3]["version_number"], 1);
    assert_eq!(versions[3]["lifecycle_status"], "superseded");
    assert_eq!(versions[3]["end_reason"], "opening_balance_replaced");
    assert!(
        versions[3]["snapshot"]["lines"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["account_id"] == cash.to_string() && l["debit_amount_minor"] == 50_000)
    );
}

#[tokio::test]
async fn captures_legacy_baseline_version_before_first_versioned_edit() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Cash", "number": "1010", "account_type": "asset" }),
    )
    .await;
    let equity = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Opening Equity", "number": "3010", "account_type": "equity", "sub_type": "owners_equity" }),
    )
    .await;

    // Seed an unversioned posted opening entry directly in the store (like legacy data).
    let legacy_entry_id = {
        let mut tx = app.store.begin(c).await.unwrap();
        let period = periods::ensure_open_period_for(&mut tx, c, d(2026, 1, 1), app.now())
            .await
            .unwrap()
            .period;
        visibooks_store::settings::set_ledger_start_date(&mut tx, c, Some(d(2026, 1, 1)), app.now())
            .await
            .unwrap();
        let draft = journal::create(
            &mut tx,
            c,
            NewJournalEntry {
                period_id: period.id,
                entry_date: d(2026, 1, 1),
                memo: Some("Legacy opening"),
                entry_type: EntryType::Standard,
                source: EntrySource::Manual,
                kind: EntryKind::Opening,
                contact_id: None,
                created_by: None,
                csv_upload_id: None,
            },
            &[
                NewJournalLine {
                    account_id: cash,
                    side: Side::Debit,
                    amount: Cents(25_000),
                    memo: None,
                    contact_id: None,
                    position: 1,
                },
                NewJournalLine {
                    account_id: equity,
                    side: Side::Credit,
                    amount: Cents(25_000),
                    memo: None,
                    contact_id: None,
                    position: 2,
                },
            ],
            app.now(),
        )
        .await
        .unwrap();
        journal::mark_posted(&mut tx, draft.id, app.now()).await.unwrap();
        tx.commit().await.unwrap();
        draft.id
    };

    // First versioned edit captures v1 as `legacy` baseline and records v2 as `manual`.
    let updated = TestApp::ok(
        app.confirm(
            &owner,
            c,
            "opening_balance.save",
            json!({
                "ledger_start_date": "2026-01-01",
                "lines": [{ "account_id": cash, "debit": 30_000, "credit": 0 }]
            }),
        )
        .await,
    );

    assert_eq!(updated["opening_entry"]["id"], legacy_entry_id.to_string());
    assert_eq!(updated["active_version"]["version_number"], 2);
    assert_eq!(updated["active_version"]["source"], "manual");

    let hist = TestApp::ok(app.run(&owner, c, "opening_balance.versions", empty()).await);
    let versions = hist["versions"].as_array().unwrap();
    assert_eq!(versions.len(), 2);
    let v1 = &versions[1];
    assert_eq!(v1["version_number"], 1);
    assert_eq!(v1["source"], "legacy");
    assert_eq!(v1["lifecycle_status"], "superseded");
    assert_eq!(v1["evidence"]["captured_before_first_versioned_edit"], true);
    assert!(
        v1["snapshot"]["lines"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["account_id"] == cash.to_string() && l["debit_amount_minor"] == 25_000)
    );
    assert_eq!(versions[0]["supersedes_id"], v1["id"]);
}

#[tokio::test]
async fn lock_start_date_shift_guard_and_ledger_boundary_on_journal_post() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Cash", "number": "1010", "account_type": "asset" }),
    )
    .await;
    let ar = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Accounts Receivable", "number": "1100", "account_type": "asset" }),
    )
    .await;

    TestApp::ok(
        app.confirm(
            &owner,
            c,
            "opening_balance.save",
            json!({
                "ledger_start_date": "2026-01-01",
                "lines": [{ "account_id": cash, "debit": 50_000, "credit": 0 }]
            }),
        )
        .await,
    );

    // Pre-boundary normal entry (Dec 15 2025) cannot be posted once ledger_start_date = 2026-01-01.
    let pre_draft = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create",
            json!({
                "entry_date": "2025-12-15",
                "memo": "Before start date",
                "lines": [
                    { "account_id": cash, "side": "debit", "amount": 5_000 },
                    { "account_id": ar, "side": "credit", "amount": 5_000 }
                ]
            }),
        )
        .await,
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "journal.post",
                json!({ "id": pre_draft["journal_entry"]["id"] })
            )
            .await
        ),
        "date_before_ledger_start"
    );

    // A draft normal entry does NOT lock opening balances.
    let jan_draft = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create",
            json!({
                "entry_date": "2026-01-15",
                "memo": "Normal sale",
                "lines": [
                    { "account_id": cash, "side": "debit", "amount": 1_000 },
                    { "account_id": ar, "side": "credit", "amount": 1_000 }
                ]
            }),
        )
        .await,
    );
    let get_before_post = TestApp::ok(app.run(&owner, c, "opening_balance.get", empty()).await);
    assert_eq!(get_before_post["locked"], false);

    // Posting the normal entry on Jan 15 succeeds; while Jan 2026 is open,
    // opening balances remain editable via reversal + replacement (`locked == false`).
    TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.post",
            json!({ "id": jan_draft["journal_entry"]["id"] }),
        )
        .await,
    );

    let get_after_post = TestApp::ok(app.run(&owner, c, "opening_balance.get", empty()).await);
    assert_eq!(get_after_post["locked"], false);

    // Moving start date forward to Feb 1 would orphan the Jan 15 posted entry -> refused!
    assert_eq!(
        code(
            app.preview(
                &owner,
                c,
                "opening_balance.save",
                json!({
                    "ledger_start_date": "2026-02-01",
                    "lines": [{ "account_id": cash, "debit": 50_000, "credit": 0 }]
                })
            )
            .await
        ),
        "start_date_shift_refused"
    );

    // Saving identical balances on the same date is refused as no_change.
    assert_eq!(
        code(
            app.preview(
                &owner,
                c,
                "opening_balance.save",
                json!({
                    "ledger_start_date": "2026-01-01",
                    "lines": [{ "account_id": cash, "debit": 50_000, "credit": 0 }]
                })
            )
            .await
        ),
        "no_change"
    );
}

#[tokio::test]
async fn triggers_preserve_normal_immutability_locked_opening_immutability_and_version_append_only() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let co_a = app.company(&owner).await;
    let co_b = app.company(&owner).await;

    let cash = create_account(
        &app,
        &owner,
        co_a,
        json!({ "name": "Cash", "number": "1010", "account_type": "asset" }),
    )
    .await;
    let ar = create_account(
        &app,
        &owner,
        co_a,
        json!({ "name": "AR", "number": "1100", "account_type": "asset" }),
    )
    .await;

    let saved = TestApp::ok(
        app.confirm(
            &owner,
            co_a,
            "opening_balance.save",
            json!({
                "ledger_start_date": "2026-01-01",
                "lines": [{ "account_id": cash, "debit": 20_000, "credit": 0 }]
            }),
        )
        .await,
    );
    let opening_id = Uuid::parse_str(saved["opening_entry"]["id"].as_str().unwrap()).unwrap();
    let v1_id = Uuid::parse_str(saved["active_version"]["id"].as_str().unwrap()).unwrap();

    // RLS: company B sees nothing from company A.
    let get_b = TestApp::ok(app.run(&owner, co_b, "opening_balance.get", empty()).await);
    assert!(get_b["opening_entry"].is_null());
    assert!(get_b["active_version"].is_null());

    // Direct SQL: unlocked opening entry STILL cannot be updated/deleted without the GUC.
    {
        let mut tx = app.store.begin(co_a).await.unwrap();
        let err = sqlx::query("UPDATE journal_entries SET status = 'draft', posted_at = NULL WHERE id = $1")
            .bind(opening_id)
            .execute(&mut *tx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("immutable"), "{err}");
    }
    {
        let mut tx = app.store.begin(co_a).await.unwrap();
        let err = sqlx::query("DELETE FROM journal_entries WHERE id = $1")
            .bind(opening_id)
            .execute(&mut *tx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("cannot be deleted"), "{err}");
    }

    // Post a normal entry so the opening entry becomes locked.
    let normal_draft = TestApp::ok(
        app.run(
            &owner,
            co_a,
            "journal.create",
            json!({
                "entry_date": "2026-01-10",
                "memo": "Normal posted",
                "lines": [
                    { "account_id": cash, "side": "debit", "amount": 5_000 },
                    { "account_id": ar, "side": "credit", "amount": 5_000 }
                ]
            }),
        )
        .await,
    );
    let normal_id = Uuid::parse_str(normal_draft["journal_entry"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(app.run(&owner, co_a, "journal.post", json!({ "id": normal_id })).await);

    // Non-opening posted entry is STILL strictly immutable even when allow_opening_replace = 'on'.
    {
        let mut tx = app.store.begin(co_a).await.unwrap();
        sqlx::query("SELECT set_config('visibooks.allow_opening_replace', 'on', true)")
            .execute(&mut *tx)
            .await
            .unwrap();
        let err = sqlx::query("UPDATE journal_entries SET status = 'draft', posted_at = NULL WHERE id = $1")
            .bind(normal_id)
            .execute(&mut *tx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("immutable"), "{err}");
    }
    {
        let mut tx = app.store.begin(co_a).await.unwrap();
        sqlx::query("SELECT set_config('visibooks.allow_opening_replace', 'on', true)")
            .execute(&mut *tx)
            .await
            .unwrap();
        let err = sqlx::query("DELETE FROM journal_entries WHERE id = $1")
            .bind(normal_id)
            .execute(&mut *tx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("cannot be deleted"), "{err}");
    }

    // Locked opening entry is ALSO strictly immutable even when allow_opening_replace = 'on'.
    {
        let mut tx = app.store.begin(co_a).await.unwrap();
        sqlx::query("SELECT set_config('visibooks.allow_opening_replace', 'on', true)")
            .execute(&mut *tx)
            .await
            .unwrap();
        let err = sqlx::query("UPDATE journal_entries SET status = 'draft', posted_at = NULL WHERE id = $1")
            .bind(opening_id)
            .execute(&mut *tx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("locked"), "{err}");
    }
    {
        let mut tx = app.store.begin(co_a).await.unwrap();
        sqlx::query("SELECT set_config('visibooks.allow_opening_replace', 'on', true)")
            .execute(&mut *tx)
            .await
            .unwrap();
        let err = sqlx::query("DELETE FROM journal_entries WHERE id = $1")
            .bind(opening_id)
            .execute(&mut *tx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("locked"), "{err}");
    }

    // opening_balance_versions is append-only: DELETE and content UPDATE are refused.
    {
        let mut tx = app.store.begin(co_a).await.unwrap();
        let err = sqlx::query("DELETE FROM opening_balance_versions WHERE id = $1")
            .bind(v1_id)
            .execute(&mut *tx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("append-only"), "{err}");
    }
    {
        let mut tx = app.store.begin(co_a).await.unwrap();
        let err = sqlx::query("UPDATE opening_balance_versions SET snapshot = '{}'::jsonb WHERE id = $1")
            .bind(v1_id)
            .execute(&mut *tx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("append-only"), "{err}");
    }
}

#[tokio::test]
async fn csv_import_matches_or_creates_accounts_and_records_csv_import_version() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Operating Cash", "number": "1010", "account_type": "asset", "sub_type": "cash" }),
    )
    .await;

    let imported = TestApp::ok(
        app.confirm(
            &owner,
            c,
            "opening_balance.import",
            json!({
                "ledger_start_date": "2026-01-01",
                "accounts": [
                    { "name": "operating cash", "account_type": "asset", "sub_type": "cash", "amount": 75_000 },
                    { "name": "Credit Card", "account_type": "liability", "sub_type": "credit_card", "amount": 15_000 },
                    { "name": "Equipment Overdraft", "account_type": "asset", "sub_type": "other_asset", "amount": -5_000 },
                    { "name": "Zero Account", "account_type": "asset", "sub_type": null, "amount": 0 }
                ]
            }),
        )
        .await,
    );

    assert_eq!(imported["active_version"]["source"], "csv_import");
    assert_eq!(imported["active_version"]["version_number"], 1);
    // Zero Account was skipped; Operating Cash matched case-insensitively; 2 new accounts created (Credit Card, Equipment Overdraft).
    assert_eq!(imported["created_account_ids"].as_array().unwrap().len(), 2);

    let lines = imported["opening_entry"]["lines"].as_array().unwrap();
    let cash_line = lines.iter().find(|l| l["account_id"] == cash.to_string()).unwrap();
    assert_eq!(cash_line["side"], "debit");
    assert_eq!(cash_line["amount"], 75_000);

    let cc_line = lines.iter().find(|l| l["account_name"] == "Credit Card").unwrap();
    assert_eq!(cc_line["side"], "credit");
    assert_eq!(cc_line["amount"], 15_000);

    let overdraft_line = lines
        .iter()
        .find(|l| l["account_name"] == "Equipment Overdraft")
        .unwrap();
    assert_eq!(overdraft_line["side"], "credit");
    assert_eq!(overdraft_line["amount"], 5_000);

    // 75_000 debit - (15_000 + 5_000) credit = 55_000 credit to Opening Equity.
    let oe_line = lines.iter().find(|l| l["account_name"] == "Opening Equity").unwrap();
    assert_eq!(oe_line["side"], "credit");
    assert_eq!(oe_line["amount"], 55_000);
}

fn tb_balance(tb: &Value, account_id: Uuid) -> i64 {
    tb["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["account_id"] == account_id.to_string())
        .map(|a| a["balance"].as_i64().unwrap())
        .unwrap_or(0)
}

#[tokio::test]
async fn correct_opening_balances_after_posting_reverses_replaces_previews_and_reports_agree() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Cash", "number": "1010", "account_type": "asset", "sub_type": "cash" }),
    )
    .await;
    let ar = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Accounts Receivable", "number": "1100", "account_type": "asset", "sub_type": "accounts_receivable" }),
    )
    .await;
    let ap = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Accounts Payable", "number": "2000", "account_type": "liability", "sub_type": "accounts_payable" }),
    )
    .await;
    let revenue = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Revenue", "number": "4000", "account_type": "revenue" }),
    )
    .await;
    TestApp::ok(
        app.run(
            &owner,
            c,
            "connection.create",
            json!({ "provider": "csv", "account_ids": [cash] }),
        )
        .await,
    );

    // 1. Save initial opening balances (v1): Cash 50k, AR 12k, AP 8k -> OE 54k.
    let v1_res = TestApp::ok(
        app.confirm(
            &owner,
            c,
            "opening_balance.save",
            json!({
                "ledger_start_date": "2026-01-01",
                "lines": [
                    { "account_id": cash, "debit": 50_000, "credit": 0 },
                    { "account_id": ar, "debit": 12_000, "credit": 0 },
                    { "account_id": ap, "debit": 0, "credit": 8_000 }
                ],
                "evidence": { "note": "Initial balances" }
            }),
        )
        .await,
    );
    let v1_entry_id = v1_res["opening_entry"]["id"].as_str().unwrap().to_owned();
    let v1_ver_id = v1_res["active_version"]["id"].as_str().unwrap().to_owned();
    let oe = Uuid::parse_str(
        v1_res["opening_entry"]["lines"]
            .as_array()
            .unwrap()
            .iter()
            .find(|l| l["account_name"] == "Opening Equity")
            .unwrap()["account_id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert!(v1_res["reversed_opening_entry"].is_null());
    assert!(v1_res["reversal_entry"].is_null());

    // 2. Post a normal journal entry on Jan 15: Cash Dr 10k, Revenue Cr 10k.
    let sale_draft = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create",
            json!({
                "entry_date": "2026-01-15",
                "memo": "January sale",
                "lines": [
                    { "account_id": cash, "side": "debit", "amount": 10_000 },
                    { "account_id": revenue, "side": "credit", "amount": 10_000 }
                ]
            }),
        )
        .await,
    );
    TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.post",
            json!({ "id": sale_draft["journal_entry"]["id"] }),
        )
        .await,
    );

    // 3. Preview correction (Cash 50k -> 70k, AP 8k -> 5k, AR unchanged 12k -> OE 54k -> 77k).
    let v2_input = json!({
        "ledger_start_date": "2026-01-01",
        "lines": [
            { "account_id": cash, "debit": 70_000, "credit": 0 },
            { "account_id": ar, "debit": 12_000, "credit": 0 },
            { "account_id": ap, "debit": 0, "credit": 5_000 }
        ],
        "evidence": { "note": "First correction" }
    });
    let preview = TestApp::ok(app.preview(&owner, c, "opening_balance.save", v2_input.clone()).await);
    assert_eq!(preview["preview"], true);
    assert!(preview["confirm_token"].as_str().is_some());

    let changes = preview["balance_changes"].as_array().unwrap();
    // Only Cash, AP, and Opening Equity moved; AR and Revenue did not move and are omitted.
    assert_eq!(changes.len(), 3);
    assert_eq!(
        changes[0],
        json!({
            "account_id": cash,
            "account_number": "1010",
            "account_name": "Cash",
            "normal_balance": "debit",
            "before": 60_000,
            "after": 80_000,
            "delta": 20_000,
        })
    );
    assert_eq!(
        changes[1],
        json!({
            "account_id": ap,
            "account_number": "2000",
            "account_name": "Accounts Payable",
            "normal_balance": "credit",
            "before": 8_000,
            "after": 5_000,
            "delta": -3_000,
        })
    );
    assert_eq!(
        changes[2],
        json!({
            "account_id": oe,
            "account_number": "3010",
            "account_name": "Opening Equity",
            "normal_balance": "credit",
            "before": 54_000,
            "after": 77_000,
            "delta": 23_000,
        })
    );

    // Preview must leave nothing behind in the database.
    let get_after_preview = TestApp::ok(app.run(&owner, c, "opening_balance.get", empty()).await);
    assert_eq!(get_after_preview["opening_entry"]["id"], v1_entry_id);
    assert_eq!(get_after_preview["opening_entry"]["status"], "posted");
    assert_eq!(get_after_preview["active_version"]["version_number"], 1);
    let versions_after_preview = TestApp::ok(app.run(&owner, c, "opening_balance.versions", empty()).await);
    assert_eq!(versions_after_preview["versions"].as_array().unwrap().len(), 1);
    let entries_after_preview = TestApp::ok(app.run(&owner, c, "journal.list", empty()).await);
    assert_eq!(entries_after_preview["journal_entries"].as_array().unwrap().len(), 2);
    let tb_after_preview = TestApp::ok(
        app.run(&owner, c, "report.trial_balance", json!({ "as_of": "2026-01-31" }))
            .await,
    );
    assert_eq!(tb_balance(&tb_after_preview, cash), 60_000);

    // 4. Commit first correction (v2).
    app.set_now(Utc.with_ymd_and_hms(2026, 1, 20, 12, 0, 0).unwrap());
    let v2_res = TestApp::ok(app.confirm(&owner, c, "opening_balance.save", v2_input.clone()).await);
    let v2_entry_id = v2_res["opening_entry"]["id"].as_str().unwrap().to_owned();
    let v2_ver_id = v2_res["active_version"]["id"].as_str().unwrap().to_owned();
    let rev1_id = v2_res["reversal_entry"]["id"].as_str().unwrap().to_owned();

    assert_ne!(v2_entry_id, v1_entry_id);
    assert_eq!(v2_res["opening_entry"]["status"], "posted");
    assert_eq!(v2_res["opening_entry"]["kind"], "opening");
    assert_eq!(v2_res["opening_entry"]["entry_date"], "2026-01-01");
    assert_eq!(v2_res["reversed_opening_entry"]["id"], v1_entry_id);
    assert_eq!(v2_res["reversed_opening_entry"]["status"], "reversed");
    assert_eq!(v2_res["reversed_opening_entry"]["reversed_by_id"], rev1_id);
    assert_eq!(v2_res["reversal_entry"]["status"], "posted");
    assert_eq!(v2_res["reversal_entry"]["entry_type"], "reversing");
    assert_eq!(v2_res["reversal_entry"]["reversal_of_id"], v1_entry_id);
    assert_eq!(v2_res["reversal_entry"]["entry_date"], "2026-01-01");
    assert_eq!(v2_res["active_version"]["version_number"], 2);
    assert_eq!(v2_res["active_version"]["supersedes_id"], v1_ver_id);
    assert_eq!(v2_res["active_version"]["journal_entry_reference_id"], v2_entry_id);

    // Verify reversal linkage through journal.get.
    let v1_fetched = TestApp::ok(app.run(&owner, c, "journal.get", json!({ "id": v1_entry_id })).await);
    assert_eq!(v1_fetched["journal_entry"]["status"], "reversed");
    assert_eq!(v1_fetched["journal_entry"]["reversed_by_id"], rev1_id);
    let rev1_fetched = TestApp::ok(app.run(&owner, c, "journal.get", json!({ "id": rev1_id })).await);
    assert_eq!(rev1_fetched["journal_entry"]["status"], "posted");
    assert_eq!(rev1_fetched["journal_entry"]["entry_type"], "reversing");
    assert_eq!(rev1_fetched["journal_entry"]["reversal_of_id"], v1_entry_id);

    // Saving identical balances again is refused as no_change.
    assert_eq!(
        code(app.preview(&owner, c, "opening_balance.save", v2_input).await),
        "no_change"
    );

    // Version history has both v2 (active) and v1 (superseded).
    let hist_v2 = TestApp::ok(app.run(&owner, c, "opening_balance.versions", empty()).await);
    let vers_v2 = hist_v2["versions"].as_array().unwrap();
    assert_eq!(vers_v2.len(), 2);
    assert_eq!(vers_v2[0]["version_number"], 2);
    assert_eq!(vers_v2[0]["lifecycle_status"], "active");
    assert_eq!(vers_v2[0]["journal_entry_reference_id"], v2_entry_id);
    assert_eq!(vers_v2[1]["version_number"], 1);
    assert_eq!(vers_v2[1]["lifecycle_status"], "superseded");
    assert_eq!(vers_v2[1]["journal_entry_reference_id"], v1_entry_id);

    // Trial balance, balance sheet, and ledger invariants agree (old opening entry NOT counted twice).
    let tb2 = TestApp::ok(
        app.run(&owner, c, "report.trial_balance", json!({ "as_of": "2026-01-31" }))
            .await,
    );
    assert_eq!(tb2["in_balance"], true);
    assert_eq!(tb2["difference"], 0);
    assert_eq!(tb_balance(&tb2, cash), 80_000);
    assert_eq!(tb_balance(&tb2, ar), 12_000);
    assert_eq!(tb_balance(&tb2, ap), 5_000);
    assert_eq!(tb_balance(&tb2, oe), 77_000);
    assert_eq!(tb_balance(&tb2, revenue), 10_000);

    let bs2 = TestApp::ok(
        app.run(&owner, c, "report.balance_sheet", json!({ "as_of": "2026-01-31" }))
            .await,
    );
    assert_eq!(bs2["in_balance"], true);
    assert_eq!(bs2["asset_total"], 92_000);
    assert_eq!(bs2["liability_total"], 5_000);
    assert_eq!(bs2["equity_total"], 77_000);
    assert_eq!(bs2["current_earnings"], 10_000);
    assert_eq!(bs2["liabilities_plus_equity"], 92_000);

    let inv2 = TestApp::ok(app.run(&owner, c, "ledger.check_invariants", empty()).await);
    assert_eq!(inv2["ok"], true);
    assert_eq!(inv2["clean"], true);
    assert!(
        inv2["passed"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p == "trial_balance_ties")
    );

    // 5. Second correction (v3 -> three versions, two reversals):
    // Cash 70k -> 65k, AR 12k -> 15k, AP unchanged 5k -> OE 77k -> 75k.
    app.set_now(Utc.with_ymd_and_hms(2026, 1, 25, 12, 0, 0).unwrap());
    let v3_res = TestApp::ok(
        app.confirm(
            &owner,
            c,
            "opening_balance.save",
            json!({
                "ledger_start_date": "2026-01-01",
                "lines": [
                    { "account_id": cash, "debit": 65_000, "credit": 0 },
                    { "account_id": ar, "debit": 15_000, "credit": 0 },
                    { "account_id": ap, "debit": 0, "credit": 5_000 }
                ],
                "evidence": { "note": "Second correction" }
            }),
        )
        .await,
    );
    let v3_entry_id = v3_res["opening_entry"]["id"].as_str().unwrap().to_owned();
    let rev2_id = v3_res["reversal_entry"]["id"].as_str().unwrap().to_owned();

    assert_ne!(v3_entry_id, v2_entry_id);
    assert_ne!(v3_entry_id, v1_entry_id);
    assert_eq!(v3_res["reversed_opening_entry"]["id"], v2_entry_id);
    assert_eq!(v3_res["reversed_opening_entry"]["status"], "reversed");
    assert_eq!(v3_res["reversed_opening_entry"]["reversed_by_id"], rev2_id);
    assert_eq!(v3_res["reversal_entry"]["reversal_of_id"], v2_entry_id);
    assert_eq!(v3_res["active_version"]["version_number"], 3);
    assert_eq!(v3_res["active_version"]["supersedes_id"], v2_ver_id);

    let v3_changes = v3_res["balance_changes"].as_array().unwrap();
    assert_eq!(v3_changes.len(), 3);
    assert_eq!(v3_changes[0]["account_id"], cash.to_string());
    assert_eq!(v3_changes[0]["before"], 80_000);
    assert_eq!(v3_changes[0]["after"], 75_000);
    assert_eq!(v3_changes[0]["delta"], -5_000);
    assert_eq!(v3_changes[1]["account_id"], ar.to_string());
    assert_eq!(v3_changes[1]["before"], 12_000);
    assert_eq!(v3_changes[1]["after"], 15_000);
    assert_eq!(v3_changes[1]["delta"], 3_000);
    assert_eq!(v3_changes[2]["account_id"], oe.to_string());
    assert_eq!(v3_changes[2]["before"], 77_000);
    assert_eq!(v3_changes[2]["after"], 75_000);
    assert_eq!(v3_changes[2]["delta"], -2_000);

    // Three versions in lineage; two reversals and three opening entries in journal.
    let hist_v3 = TestApp::ok(app.run(&owner, c, "opening_balance.versions", empty()).await);
    let vers_v3 = hist_v3["versions"].as_array().unwrap();
    assert_eq!(vers_v3.len(), 3);
    assert_eq!(vers_v3[0]["version_number"], 3);
    assert_eq!(vers_v3[0]["lifecycle_status"], "active");
    assert_eq!(vers_v3[1]["version_number"], 2);
    assert_eq!(vers_v3[1]["lifecycle_status"], "superseded");
    assert_eq!(vers_v3[2]["version_number"], 1);
    assert_eq!(vers_v3[2]["lifecycle_status"], "superseded");

    let all_entries = TestApp::ok(app.run(&owner, c, "journal.list", empty()).await);
    let entries_arr = all_entries["journal_entries"].as_array().unwrap();
    let reversing_count = entries_arr.iter().filter(|e| e["entry_type"] == "reversing").count();
    let reversed_opening_count = entries_arr
        .iter()
        .filter(|e| e["kind"] == "opening" && e["status"] == "reversed")
        .count();
    let posted_opening_count = entries_arr
        .iter()
        .filter(|e| e["kind"] == "opening" && e["status"] == "posted")
        .count();
    assert_eq!(reversing_count, 2);
    assert_eq!(reversed_opening_count, 2);
    assert_eq!(posted_opening_count, 1);

    // Reports and invariants still agree after two corrections.
    let tb3 = TestApp::ok(
        app.run(&owner, c, "report.trial_balance", json!({ "as_of": "2026-01-31" }))
            .await,
    );
    assert_eq!(tb3["in_balance"], true);
    assert_eq!(tb_balance(&tb3, cash), 75_000);
    assert_eq!(tb_balance(&tb3, ar), 15_000);
    assert_eq!(tb_balance(&tb3, ap), 5_000);
    assert_eq!(tb_balance(&tb3, oe), 75_000);
    assert_eq!(tb_balance(&tb3, revenue), 10_000);

    let bs3 = TestApp::ok(
        app.run(&owner, c, "report.balance_sheet", json!({ "as_of": "2026-01-31" }))
            .await,
    );
    assert_eq!(bs3["in_balance"], true);
    assert_eq!(bs3["asset_total"], 90_000);
    assert_eq!(bs3["liability_total"], 5_000);
    assert_eq!(bs3["equity_total"], 75_000);
    assert_eq!(bs3["current_earnings"], 10_000);
    assert_eq!(bs3["liabilities_plus_equity"], 90_000);

    let inv3 = TestApp::ok(app.run(&owner, c, "ledger.check_invariants", empty()).await);
    assert_eq!(inv3["ok"], true);
    assert_eq!(inv3["clean"], true);
}

#[tokio::test]
async fn correct_opening_balances_refused_when_start_or_downstream_period_closed_and_accepted_after_reopen() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Cash", "number": "1010", "account_type": "asset", "sub_type": "cash" }),
    )
    .await;
    let revenue = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Revenue", "number": "4000", "account_type": "revenue" }),
    )
    .await;

    TestApp::ok(
        app.confirm(
            &owner,
            c,
            "opening_balance.save",
            json!({
                "ledger_start_date": "2026-01-01",
                "lines": [{ "account_id": cash, "debit": 50_000, "credit": 0 }]
            }),
        )
        .await,
    );

    let sale = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create",
            json!({
                "entry_date": "2026-01-15",
                "memo": "Jan sale",
                "lines": [
                    { "account_id": cash, "side": "debit", "amount": 10_000 },
                    { "account_id": revenue, "side": "credit", "amount": 10_000 }
                ]
            }),
        )
        .await,
    );
    TestApp::ok(
        app.run(&owner, c, "journal.post", json!({ "id": sale["journal_entry"]["id"] }))
            .await,
    );

    // Find Jan 2026 period and also create Feb 2026 and Dec 2025.
    let periods_res = TestApp::ok(app.run(&owner, c, "period.list", empty()).await);
    let jan_id = periods_res["periods"][0]["id"].as_str().unwrap().to_owned();

    let feb = TestApp::ok(
        app.run(
            &owner,
            c,
            "period.create",
            json!({ "name": "February 2026", "start_date": "2026-02-01", "end_date": "2026-02-28" }),
        )
        .await,
    );
    let feb_id = feb["period"]["id"].as_str().unwrap().to_owned();

    let dec = TestApp::ok(
        app.run(
            &owner,
            c,
            "period.create",
            json!({ "name": "December 2025", "start_date": "2025-12-01", "end_date": "2025-12-31" }),
        )
        .await,
    );
    let dec_id = dec["period"]["id"].as_str().unwrap().to_owned();

    // Close Jan 2026 -> opening_balance.get reports locked and save is refused with opening_balance_period_closed.
    TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": jan_id })).await);
    let get_jan_closed = TestApp::ok(app.run(&owner, c, "opening_balance.get", empty()).await);
    assert_eq!(get_jan_closed["locked"], true);

    let correction = json!({
        "ledger_start_date": "2026-01-01",
        "lines": [{ "account_id": cash, "debit": 65_000, "credit": 0 }]
    });
    assert_eq!(
        code(app.preview(&owner, c, "opening_balance.save", correction.clone()).await),
        "opening_balance_period_closed"
    );

    // Close Feb 2026, then reopen Jan 2026: Feb 2026 is still closed so balances in Feb 2026 would change -> refused!
    TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": feb_id })).await);
    TestApp::ok(app.confirm(&owner, c, "period.reopen", json!({ "id": jan_id })).await);

    let get_feb_closed = TestApp::ok(app.run(&owner, c, "opening_balance.get", empty()).await);
    assert_eq!(get_feb_closed["locked"], true);
    assert_eq!(
        code(app.preview(&owner, c, "opening_balance.save", correction.clone()).await),
        "opening_balance_period_closed"
    );

    // Reopen Feb 2026, and close Dec 2025 (before start date, so Dec 2025 balances are unaffected):
    // opening_balance.get is unlocked and the correction succeeds!
    TestApp::ok(app.confirm(&owner, c, "period.reopen", json!({ "id": feb_id })).await);
    TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": dec_id })).await);

    let get_open = TestApp::ok(app.run(&owner, c, "opening_balance.get", empty()).await);
    assert_eq!(get_open["locked"], false);

    let saved = TestApp::ok(app.confirm(&owner, c, "opening_balance.save", correction).await);
    assert_eq!(saved["active_version"]["version_number"], 2);
    assert_eq!(saved["reversed_opening_entry"]["status"], "reversed");
    assert_eq!(saved["opening_entry"]["status"], "posted");

    let tb = TestApp::ok(
        app.run(&owner, c, "report.trial_balance", json!({ "as_of": "2026-01-31" }))
            .await,
    );
    assert_eq!(tb["in_balance"], true);
    assert_eq!(tb_balance(&tb, cash), 75_000);
}

#[tokio::test]
async fn start_fresh_then_post_then_add_and_clear_opening_balances_via_reversal() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Cash", "number": "1010", "account_type": "asset", "sub_type": "cash" }),
    )
    .await;
    let revenue = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Revenue", "number": "4000", "account_type": "revenue" }),
    )
    .await;
    TestApp::ok(
        app.run(
            &owner,
            c,
            "connection.create",
            json!({ "provider": "csv", "account_ids": [cash] }),
        )
        .await,
    );

    // 1. Open books starting fresh (no opening entry).
    TestApp::ok(
        app.confirm(
            &owner,
            c,
            "opening_balance.save",
            json!({ "ledger_start_date": "2026-01-01", "lines": [] }),
        )
        .await,
    );

    // 2. Post a normal entry.
    let sale = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create",
            json!({
                "entry_date": "2026-01-15",
                "memo": "Sale",
                "lines": [
                    { "account_id": cash, "side": "debit", "amount": 10_000 },
                    { "account_id": revenue, "side": "credit", "amount": 10_000 }
                ]
            }),
        )
        .await,
    );
    TestApp::ok(
        app.run(&owner, c, "journal.post", json!({ "id": sale["journal_entry"]["id"] }))
            .await,
    );

    // 3. Add opening balances after posting: posts opening entry (no prior entry to reverse).
    let added = TestApp::ok(
        app.confirm(
            &owner,
            c,
            "opening_balance.save",
            json!({
                "ledger_start_date": "2026-01-01",
                "lines": [{ "account_id": cash, "debit": 50_000, "credit": 0 }]
            }),
        )
        .await,
    );
    assert!(added["reversed_opening_entry"].is_null());
    assert!(added["reversal_entry"].is_null());
    assert_eq!(added["opening_entry"]["status"], "posted");
    assert_eq!(added["active_version"]["version_number"], 2);
    let added_entry_id = added["opening_entry"]["id"].as_str().unwrap().to_owned();
    let cash_change = added["balance_changes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|ch| ch["account_id"] == cash.to_string())
        .unwrap();
    assert_eq!(cash_change["before"], 10_000);
    assert_eq!(cash_change["after"], 60_000);
    assert_eq!(cash_change["delta"], 50_000);

    // 4. Clear back to start fresh after posting: reverses the opening entry instead of deleting it.
    app.set_now(Utc.with_ymd_and_hms(2026, 1, 20, 12, 0, 0).unwrap());
    let cleared = TestApp::ok(
        app.confirm(
            &owner,
            c,
            "opening_balance.save",
            json!({ "ledger_start_date": "2026-01-01", "lines": [] }),
        )
        .await,
    );
    assert!(cleared["opening_entry"].is_null());
    assert_eq!(cleared["reversed_opening_entry"]["id"], added_entry_id);
    assert_eq!(cleared["reversed_opening_entry"]["status"], "reversed");
    assert_eq!(cleared["reversal_entry"]["reversal_of_id"], added_entry_id);
    assert_eq!(cleared["active_version"]["version_number"], 3);

    let tb = TestApp::ok(
        app.run(&owner, c, "report.trial_balance", json!({ "as_of": "2026-01-31" }))
            .await,
    );
    assert_eq!(tb["in_balance"], true);
    assert_eq!(tb_balance(&tb, cash), 10_000);
    let inv = TestApp::ok(app.run(&owner, c, "ledger.check_invariants", empty()).await);
    assert_eq!(inv["ok"], true);
    assert_eq!(inv["clean"], true);
}

#[tokio::test]
async fn agent_cannot_correct_opening_balances_after_posting() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Cash", "number": "1010", "account_type": "asset", "sub_type": "cash" }),
    )
    .await;
    let revenue = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Revenue", "number": "4000", "account_type": "revenue" }),
    )
    .await;

    TestApp::ok(
        app.confirm(
            &owner,
            c,
            "opening_balance.save",
            json!({
                "ledger_start_date": "2026-01-01",
                "lines": [{ "account_id": cash, "debit": 50_000, "credit": 0 }]
            }),
        )
        .await,
    );

    let sale = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create",
            json!({
                "entry_date": "2026-01-15",
                "memo": "Sale",
                "lines": [
                    { "account_id": cash, "side": "debit", "amount": 10_000 },
                    { "account_id": revenue, "side": "credit", "amount": 10_000 }
                ]
            }),
        )
        .await,
    );
    TestApp::ok(
        app.run(&owner, c, "journal.post", json!({ "id": sale["journal_entry"]["id"] }))
            .await,
    );

    let (agent, _key) = app
        .agent(c, &owner, &[Permission::Read, Permission::Prepare, Permission::Post])
        .await;

    let correction = json!({
        "ledger_start_date": "2026-01-01",
        "lines": [{ "account_id": cash, "debit": 70_000, "credit": 0 }]
    });
    assert_eq!(
        code(app.preview(&agent, c, "opening_balance.save", correction.clone()).await),
        "person_only"
    );
    assert_eq!(
        code(app.run(&agent, c, "opening_balance.save", correction).await),
        "person_only"
    );
    assert_eq!(
        code(
            app.preview(
                &agent,
                c,
                "opening_balance.import",
                json!({
                    "ledger_start_date": "2026-01-01",
                    "accounts": [{ "name": "Cash", "account_type": "asset", "amount": 70_000 }]
                })
            )
            .await
        ),
        "person_only"
    );
}

mod common;

use axum::body::Body;
use axum::http::Request;
use chrono::{TimeZone, Utc};
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use visibooks_domain::permissions::{Permission, Role};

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
async fn chart_templates_lists_all_templates_and_supports_filtering() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    let all = TestApp::ok(app.run(&owner, c, "chart.templates", empty()).await);
    let templates = all["templates"].as_array().unwrap();
    let summary: Vec<(&str, u64)> = templates
        .iter()
        .map(|t| (t["id"].as_str().unwrap(), t["account_count"].as_u64().unwrap()))
        .collect();
    assert_eq!(
        summary,
        vec![
            ("standard_accrual", 24),
            ("cash_basis", 18),
            ("property", 22),
            ("personal", 53),
            ("fiduciary", 27),
            ("blank", 0),
        ]
    );
    assert!(all.get("event_ids").is_none(), "Read commands must not emit events");

    let filtered = TestApp::ok(
        app.run(&owner, c, "chart.templates", json!({ "template": "fiduciary" }))
            .await,
    );
    let list = filtered["templates"].as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["id"], "fiduciary");
    assert_eq!(list[0]["accounts"].as_array().unwrap().len(), 27);

    // Unknown template or unknown field refused.
    assert_eq!(
        code(
            app.run(&owner, c, "chart.templates", json!({ "template": "nonexistent" }))
                .await
        ),
        "invalid_input"
    );
    assert_eq!(
        code(app.run(&owner, c, "chart.templates", json!({ "extra": 1 })).await),
        "invalid_input"
    );
}

#[tokio::test]
async fn chart_seed_standard_accrual_matches_rails_spec() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c1 = app.company(&owner).await;
    let c2 = app.company(&owner).await;

    let t = Utc.with_ymd_and_hms(2026, 3, 1, 8, 30, 0).unwrap();
    app.set_now(t);

    // Preview shows the 24 accounts without persisting them.
    let preview = TestApp::ok(app.preview(&owner, c1, "chart.seed", empty()).await);
    assert_eq!(preview["preview"], true);
    assert_eq!(preview["template"], "standard_accrual");
    assert_eq!(preview["accounts"].as_array().unwrap().len(), 24);
    let before = TestApp::ok(app.run(&owner, c1, "account.list", empty()).await);
    assert!(before["accounts"].as_array().unwrap().is_empty());

    // Ports Rails chart_seeder_spec.rb: default template creates 24 starter accounts.
    let seeded = TestApp::ok(app.run(&owner, c1, "chart.seed", empty()).await);
    assert_eq!(seeded["template"], "standard_accrual");
    assert_eq!(seeded["seeded"], true);
    let accounts = seeded["accounts"].as_array().unwrap();
    assert_eq!(accounts.len(), 24);
    assert_eq!(accounts[0]["created_at"], json!(t));

    let numbers: Vec<&str> = accounts.iter().map(|a| a["number"].as_str().unwrap()).collect();
    for expected in ["1000", "2000", "3000", "4000", "5000", "6000"] {
        assert!(numbers.contains(&expected), "missing {expected}");
    }

    // Ports Rails chart_seeder_spec.rb: exact account type counts.
    let count_type = |ty: &str| accounts.iter().filter(|a| a["account_type"] == ty).count();
    assert_eq!(count_type("asset"), 6);
    assert_eq!(count_type("liability"), 5);
    assert_eq!(count_type("equity"), 3);
    assert_eq!(count_type("revenue"), 2);
    assert_eq!(count_type("expense"), 8);

    // Ports Rails chart_seeder_spec.rb: contra-account normal balances and owner-facing flag.
    let by_num = |num: &str| accounts.iter().find(|a| a["number"] == num).unwrap();
    assert_eq!(by_num("1400")["normal_balance"], "credit");
    assert_eq!(by_num("1400")["sub_type"], "contra_asset");
    assert_eq!(by_num("3200")["normal_balance"], "debit");
    assert_eq!(by_num("3200")["sub_type"], "draws");
    assert_eq!(by_num("2400")["faces_owner"], true);
    assert_eq!(by_num("2400")["name"], "Due To / Due From");
    assert_eq!(accounts.iter().filter(|a| a["faces_owner"] == true).count(), 1);

    // Ports Rails chart_seeder_spec.rb: idempotent — second seed returns existing chart without creating duplicates.
    let second = TestApp::ok(app.run(&owner, c1, "chart.seed", empty()).await);
    assert_eq!(second["seeded"], false);
    assert_eq!(second["accounts"], seeded["accounts"]);

    let second_other_tpl = TestApp::ok(
        app.run(&owner, c1, "chart.seed", json!({ "template": "property" }))
            .await,
    );
    assert_eq!(second_other_tpl["seeded"], false);
    assert_eq!(second_other_tpl["accounts"], seeded["accounts"]);

    let listed = TestApp::ok(app.run(&owner, c1, "account.list", empty()).await);
    assert_eq!(listed["accounts"].as_array().unwrap().len(), 24);

    // Event log recorded a single chart.seeded event plus the two replays.
    let events = TestApp::ok(app.run(&owner, c1, "event.list", empty()).await);
    let evs = events["events"].as_array().unwrap();
    let seeded_evs: Vec<&Value> = evs.iter().filter(|e| e["kind"] == "chart.seeded").collect();
    assert_eq!(seeded_evs.len(), 1);
    assert_eq!(seeded_evs[0]["payload"]["template"], "standard_accrual");
    assert_eq!(seeded_evs[0]["payload"]["count"], 24);
    let replay_evs: Vec<&Value> = evs.iter().filter(|e| e["kind"] == "chart.seed_replayed").collect();
    assert_eq!(replay_evs.len(), 2);

    // Company 2 is completely isolated and still empty until seeded independently.
    let c2_before = TestApp::ok(app.run(&owner, c2, "account.list", empty()).await);
    assert!(c2_before["accounts"].as_array().unwrap().is_empty());
    let c2_seeded = TestApp::ok(app.run(&owner, c2, "chart.seed", empty()).await);
    assert_eq!(c2_seeded["accounts"].as_array().unwrap().len(), 24);
}

#[tokio::test]
async fn chart_seed_supports_all_templates_and_blank_seeds_nothing() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;

    // cash_basis
    let c_cash = app.company(&owner).await;
    let res = TestApp::ok(
        app.run(&owner, c_cash, "chart.seed", json!({ "template": "cash_basis" }))
            .await,
    );
    let cash_accts = res["accounts"].as_array().unwrap();
    assert_eq!(cash_accts.len(), 18);
    assert!(
        cash_accts
            .iter()
            .any(|a| a["number"] == "1050" && a["name"] == "Undeposited Funds")
    );
    assert!(
        cash_accts
            .iter()
            .any(|a| a["number"] == "6950" && a["name"] == "Owner Distributions")
    );
    assert!(!cash_accts.iter().any(|a| a["sub_type"] == "accounts_receivable"));
    assert!(!cash_accts.iter().any(|a| a["sub_type"] == "accounts_payable"));

    // property
    let c_prop = app.company(&owner).await;
    let res = TestApp::ok(
        app.run(&owner, c_prop, "chart.seed", json!({ "template": "property" }))
            .await,
    );
    let prop_accts = res["accounts"].as_array().unwrap();
    assert_eq!(prop_accts.len(), 22);
    assert!(
        prop_accts
            .iter()
            .any(|a| a["number"] == "1050" && a["name"] == "Cash \u{2014} Security Deposits")
    );
    assert!(
        prop_accts
            .iter()
            .any(|a| a["number"] == "2200" && a["sub_type"] == "long_term_loan")
    );
    assert!(
        prop_accts
            .iter()
            .any(|a| a["number"] == "6000" && a["name"] == "Interest \u{2014} Mortgage")
    );

    // personal
    let c_pers = app.company(&owner).await;
    let res = TestApp::ok(
        app.run(&owner, c_pers, "chart.seed", json!({ "template": "personal" }))
            .await,
    );
    let pers_accts = res["accounts"].as_array().unwrap();
    assert_eq!(pers_accts.len(), 53);
    let other_debt = pers_accts.iter().find(|a| a["number"] == "2400").unwrap();
    assert_eq!(other_debt["name"], "Other Debt");
    assert_eq!(other_debt["faces_owner"], true);

    // fiduciary
    let c_fid = app.company(&owner).await;
    let res = TestApp::ok(
        app.run(&owner, c_fid, "chart.seed", json!({ "template": "fiduciary" }))
            .await,
    );
    let fid_accts = res["accounts"].as_array().unwrap();
    assert_eq!(fid_accts.len(), 27);
    let dist = fid_accts.iter().find(|a| a["number"] == "3200").unwrap();
    assert_eq!(dist["name"], "Distributions to Beneficiaries");
    assert_eq!(dist["normal_balance"], "debit");
    assert!(
        fid_accts
            .iter()
            .any(|a| a["number"] == "5200" && a["name"] == "Fiduciary Fees")
    );
    assert!(
        fid_accts
            .iter()
            .any(|a| a["number"] == "5300" && a["name"] == "Charitable Deduction")
    );
    assert!(
        fid_accts
            .iter()
            .any(|a| a["number"] == "5500" && a["name"] == "Investment & Custodial Fees")
    );

    // blank seeds nothing, leaving the company empty so a subsequent seed still works.
    let c_blank = app.company(&owner).await;
    assert_eq!(
        code(
            app.run(&owner, c_blank, "chart.seed", json!({ "template": "blank" }))
                .await
        ),
        "no_change"
    );
    let listed = TestApp::ok(app.run(&owner, c_blank, "account.list", empty()).await);
    assert!(listed["accounts"].as_array().unwrap().is_empty());

    let after_blank = TestApp::ok(
        app.run(&owner, c_blank, "chart.seed", json!({ "template": "cash_basis" }))
            .await,
    );
    assert_eq!(after_blank["accounts"].as_array().unwrap().len(), 18);

    // Company that already has one manually created account returns that existing chart unchanged.
    let c_manual = app.company(&owner).await;
    TestApp::ok(
        app.run(
            &owner,
            c_manual,
            "account.create",
            json!({ "name": "Custom Cash", "number": "1000", "account_type": "asset" }),
        )
        .await,
    );
    let manual_seed = TestApp::ok(app.run(&owner, c_manual, "chart.seed", empty()).await);
    assert_eq!(manual_seed["seeded"], false);
    assert_eq!(manual_seed["accounts"].as_array().unwrap().len(), 1);
    assert_eq!(manual_seed["accounts"][0]["name"], "Custom Cash");
    let manual_list = TestApp::ok(app.run(&owner, c_manual, "account.list", empty()).await);
    assert_eq!(manual_list["accounts"].as_array().unwrap().len(), 1);
    assert_eq!(manual_list["accounts"][0]["name"], "Custom Cash");
}

#[tokio::test]
async fn account_bulk_import_creates_skips_and_reports_number_collisions() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    // Existing accounts to collide against by name, number, and accounts_payable uniqueness.
    TestApp::ok(
        app.run(
            &owner,
            c,
            "account.create",
            json!({ "name": "Cash", "number": "1000", "account_type": "asset", "sub_type": "cash" }),
        )
        .await,
    );
    TestApp::ok(
        app.run(
            &owner,
            c,
            "account.create",
            json!({
                "name": "Accounts Payable",
                "number": "2000",
                "account_type": "liability",
                "sub_type": "accounts_payable"
            }),
        )
        .await,
    );

    let batch = json!({
        "accounts": [
            // Row 0: blank name is ignored completely
            { "name": "   ", "account_type": "asset" },
            // Row 1: valid with explicit free number
            { "name": "Operating Bank", "account_type": "asset", "sub_type": "bank", "number": "1010" },
            // Row 2: valid without number -> auto-assigned 1020
            { "name": "Prepaid Insurance", "account_type": "asset", "sub_type": "prepaid" },
            // Row 3: valid with empty string number & sub_type -> auto-assigned 1030
            { "name": "Equipment", "account_type": "asset", "sub_type": "", "number": "  " },
            // Row 4: case-insensitive duplicate of existing "Cash"
            { "name": "cash", "account_type": "asset", "number": "1090" },
            // Row 5: case-insensitive duplicate of row 1 within same batch
            { "name": "OPERATING BANK", "account_type": "asset" },
            // Row 6: explicit number collision with existing "1000" (must be reported, not reassigned!)
            { "name": "Petty Cash", "account_type": "asset", "number": "1000" },
            // Row 7: explicit number collision with row 1 ("1010") within same batch
            { "name": "Savings Bank", "account_type": "asset", "number": "1010" },
            // Row 8: invalid account_type
            { "name": "Bad Type", "account_type": "bogus" },
            // Row 9: incompatible sub_type for account_type
            { "name": "Bad Sub", "account_type": "asset", "sub_type": "cogs" },
            // Row 10: second accounts_payable control account (caught via savepoint)
            { "name": "Second AP", "account_type": "liability", "sub_type": "accounts_payable", "number": "2005" },
            // Row 11: valid row after all bad rows must still succeed!
            { "name": "Consulting Expense", "account_type": "expense", "sub_type": "professional_fees" }
        ]
    });

    // Preview reports the exact created & skipped counts without persisting anything.
    let preview = TestApp::ok(app.preview(&owner, c, "account.bulk_import", batch.clone()).await);
    assert_eq!(preview["preview"], true);
    assert_eq!(preview["created_count"], 4);
    assert_eq!(preview["skipped_count"], 7);
    let after_preview = TestApp::ok(app.run(&owner, c, "account.list", empty()).await);
    assert_eq!(after_preview["accounts"].as_array().unwrap().len(), 2);

    // Commit runs the same batch and persists the 4 valid accounts.
    let res = TestApp::ok(app.run(&owner, c, "account.bulk_import", batch).await);
    assert_eq!(res["created_count"], 4);
    assert_eq!(res["skipped_count"], 7);

    let created: Vec<(&str, &str)> = res["created"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| (a["number"].as_str().unwrap(), a["name"].as_str().unwrap()))
        .collect();
    assert_eq!(
        created,
        vec![
            ("1010", "Operating Bank"),
            ("1020", "Prepaid Insurance"),
            ("1030", "Equipment"),
            ("5010", "Consulting Expense"),
        ]
    );

    let skipped: Vec<(u64, &str, &str)> = res["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["row"].as_u64().unwrap(),
                s["name"].as_str().unwrap(),
                s["code"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        skipped,
        vec![
            (4, "cash", "already_exists"),
            (5, "OPERATING BANK", "already_exists"),
            (6, "Petty Cash", "duplicate_account_number"),
            (7, "Savings Bank", "duplicate_account_number"),
            (8, "Bad Type", "invalid_account_type"),
            (9, "Bad Sub", "invalid_sub_type"),
            (10, "Second AP", "duplicate_accounts_payable"),
        ]
    );
    assert_eq!(res["skipped"][0]["reason"], "already exists");
    assert_eq!(res["skipped"][2]["number"], "1000");

    // Verify Petty Cash and Savings Bank were NOT silently created with different numbers.
    let all = TestApp::ok(app.run(&owner, c, "account.list", empty()).await);
    assert_eq!(all["accounts"].as_array().unwrap().len(), 6);

    // Batch where all rows are skipped still returns skip reasons cleanly.
    let all_skipped = TestApp::ok(
        app.run(
            &owner,
            c,
            "account.bulk_import",
            json!({
                "accounts": [
                    { "name": "Cash", "account_type": "asset" },
                    { "name": "Collide", "account_type": "asset", "number": "1000" }
                ]
            }),
        )
        .await,
    );
    assert_eq!(all_skipped["created_count"], 0);
    assert_eq!(all_skipped["skipped_count"], 2);
    assert_eq!(all_skipped["skipped"][0]["code"], "already_exists");
    assert_eq!(all_skipped["skipped"][1]["code"], "duplicate_account_number");

    // Empty or all-blank batch fails with no_change.
    assert_eq!(
        code(
            app.run(&owner, c, "account.bulk_import", json!({ "accounts": [] }))
                .await
        ),
        "no_change"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "account.bulk_import",
                json!({ "accounts": [{ "name": "   ", "account_type": "asset" }] })
            )
            .await
        ),
        "no_change"
    );
}

#[tokio::test]
async fn setup_status_tracks_accounts_members_and_ledger_start() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let accountant = app.person("Accountant").await;
    let c1 = app.company(&owner).await;
    let c2 = app.company(&owner).await;

    let initial = TestApp::ok(app.run(&owner, c1, "setup.status", empty()).await);
    assert_eq!(
        initial,
        json!({
            "has_accounts": false,
            "has_ledger_start_date": false,
            "has_opening_balances": false,
            "has_connections": false,
            "members_count": 1,
        })
    );

    // Granting a second member increments members_count on c1 only.
    app.grant(c1, &accountant, Role::Accountant).await;
    let with_member = TestApp::ok(app.run(&owner, c1, "setup.status", empty()).await);
    assert_eq!(with_member["members_count"], 2);
    assert_eq!(with_member["has_accounts"], false);

    let c2_status = TestApp::ok(app.run(&owner, c2, "setup.status", empty()).await);
    assert_eq!(c2_status["members_count"], 1);
    assert_eq!(c2_status["has_accounts"], false);

    // Seeding accounts flips has_accounts to true on c1 only.
    TestApp::ok(app.run(&owner, c1, "chart.seed", empty()).await);
    let after_seed = TestApp::ok(app.run(&owner, c1, "setup.status", empty()).await);
    assert_eq!(after_seed["has_accounts"], true);
    assert_eq!(after_seed["has_ledger_start_date"], false);

    let mut tx = app.store.begin(c1).await.unwrap();
    visibooks_store::settings::set_ledger_start_date(
        &mut tx,
        c1,
        Some(chrono::NaiveDate::from_ymd_opt(2026, 1, 1).unwrap()),
        app.now(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let with_start = TestApp::ok(app.run(&owner, c1, "setup.status", empty()).await);
    assert_eq!(with_start["has_ledger_start_date"], true);
    assert_eq!(after_seed["has_opening_balances"], false);
    assert_eq!(after_seed["has_connections"], false);
    assert_eq!(after_seed["members_count"], 2);

    let c2_after = TestApp::ok(app.run(&owner, c2, "setup.status", empty()).await);
    assert_eq!(c2_after["has_accounts"], false);

    // Unknown fields rejected.
    assert_eq!(
        code(app.run(&owner, c1, "setup.status", json!({ "extra": true })).await),
        "invalid_input"
    );
}

#[tokio::test]
async fn permissions_and_mcp_boundaries_for_chart_setup_and_bulk_import() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let viewer = app.person("Viewer").await;
    let accountant = app.person("Accountant").await;
    let c = app.company(&owner).await;
    app.grant(c, &viewer, Role::Viewer).await;
    app.grant(c, &accountant, Role::Accountant).await;

    // Viewer can read templates and setup status, cannot seed or bulk import.
    TestApp::ok(app.run(&viewer, c, "chart.templates", empty()).await);
    TestApp::ok(app.run(&viewer, c, "setup.status", empty()).await);
    assert_eq!(code(app.run(&viewer, c, "chart.seed", empty()).await), "forbidden");
    assert_eq!(
        code(
            app.run(
                &viewer,
                c,
                "account.bulk_import",
                json!({ "accounts": [{ "name": "Cash", "account_type": "asset" }] })
            )
            .await
        ),
        "forbidden"
    );

    // Agent with Read + Prepare + Post can read chart.templates and setup.status
    // via MCP, but person-only writes (chart.seed, account.bulk_import) are hidden
    // and refused.
    let (agent, key) = app
        .agent(c, &owner, &[Permission::Read, Permission::Prepare, Permission::Post])
        .await;
    let list = mcp(&app, &key, json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })).await;
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"chart_templates"));
    assert!(names.contains(&"setup_status"));
    assert!(!names.contains(&"chart_seed"));
    assert!(!names.contains(&"account_bulk_import"));

    let call = mcp(
        &app,
        &key,
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": { "name": "setup_status", "arguments": {} } }),
    )
    .await;
    assert_eq!(call["result"]["structuredContent"]["has_accounts"], false);
    assert_eq!(call["result"]["structuredContent"]["members_count"], 3);

    assert_eq!(code(app.run(&agent, c, "chart.seed", empty()).await), "person_only");
    assert_eq!(
        code(
            app.run(
                &agent,
                c,
                "account.bulk_import",
                json!({ "accounts": [{ "name": "Cash", "account_type": "asset" }] })
            )
            .await
        ),
        "person_only"
    );

    // Accountant (Post permission) can seed and bulk import.
    TestApp::ok(
        app.run(&accountant, c, "chart.seed", json!({ "template": "cash_basis" }))
            .await,
    );
    let imported = TestApp::ok(
        app.run(
            &accountant,
            c,
            "account.bulk_import",
            json!({ "accounts": [{ "name": "Travel", "account_type": "expense" }] }),
        )
        .await,
    );
    assert_eq!(imported["created_count"], 1);
}

#[tokio::test]
async fn setup_status_tracks_has_connections_per_company() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c1 = app.company(&owner).await;
    let c2 = app.company(&owner).await;

    let before_c1 = TestApp::ok(app.run(&owner, c1, "setup.status", empty()).await);
    let before_c2 = TestApp::ok(app.run(&owner, c2, "setup.status", empty()).await);
    assert_eq!(before_c1["has_connections"], false);
    assert_eq!(before_c2["has_connections"], false);

    // Create a bank account and a CSV connection in c1.
    let checking = TestApp::ok(
        app.run(
            &owner,
            c1,
            "account.create",
            json!({ "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
        )
        .await,
    )["account"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let created = TestApp::ok(
        app.run(
            &owner,
            c1,
            "connection.create",
            json!({ "provider": "csv", "account_ids": [checking] }),
        )
        .await,
    );
    let conn_id = created["connection"]["id"].as_str().unwrap().to_owned();

    // c1 now reports has_connections == true; c2 remains false under RLS.
    let after_create_c1 = TestApp::ok(app.run(&owner, c1, "setup.status", empty()).await);
    let after_create_c2 = TestApp::ok(app.run(&owner, c2, "setup.status", empty()).await);
    assert_eq!(after_create_c1["has_connections"], true);
    assert_eq!(after_create_c2["has_connections"], false);

    // Deleting the only connection flips has_connections back to false.
    TestApp::ok(
        app.confirm(&owner, c1, "connection.delete", json!({ "id": conn_id }))
            .await,
    );
    let after_delete_c1 = TestApp::ok(app.run(&owner, c1, "setup.status", empty()).await);
    assert_eq!(after_delete_c1["has_connections"], false);
}

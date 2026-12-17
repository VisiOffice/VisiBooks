mod common;

use axum::body::Body;
use axum::http::Request;
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::invariants::CHECK_INVENTORY_TIES_TO_ITS_MOVEMENTS;
use visibooks_domain::permissions::{Permission, Role};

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

fn parse_mcp_json(res: &Value) -> Value {
    assert_ne!(res["result"]["isError"], true, "unexpected MCP tool error: {res}");
    let text = res["result"]["content"][0]["text"].as_str().expect("MCP content text");
    serde_json::from_str(text).expect("MCP JSON payload")
}

#[tokio::test]
async fn item_catalog_defaults_normalization_sku_uniqueness_and_account_validation() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c1 = app.company(&owner).await;
    let c2 = app.company(&owner).await;

    // Default base_unit ("each") and active = true.
    let created = TestApp::ok(
        app.run(
            &owner,
            c1,
            "inventory_item.create",
            json!({ "name": "3-ton condenser", "sku": "CD-3T" }),
        )
        .await,
    );
    assert_eq!(created["created"], true);
    assert_eq!(created["item"]["name"], "3-ton condenser");
    assert_eq!(created["item"]["sku"], "CD-3T");
    assert_eq!(created["item"]["base_unit"], "each");
    assert_eq!(created["item"]["active"], true);

    // Base unit is trimmed and lowercased.
    let ft_item = TestApp::ok(
        app.run(
            &owner,
            c1,
            "inventory_item.create",
            json!({ "name": "Line set", "base_unit": "  FT " }),
        )
        .await,
    );
    assert_eq!(ft_item["item"]["base_unit"], "ft");

    // Blank SKU is stored as null; two items with "" do not collide.
    let blank1 = TestApp::ok(
        app.run(
            &owner,
            c1,
            "inventory_item.create",
            json!({ "name": "Tape One", "sku": "" }),
        )
        .await,
    );
    let blank2 = TestApp::ok(
        app.run(
            &owner,
            c1,
            "inventory_item.create",
            json!({ "name": "Tape Two", "sku": "   " }),
        )
        .await,
    );
    assert!(blank1["item"]["sku"].is_null());
    assert!(blank2["item"]["sku"].is_null());

    // Duplicate SKU within same company is refused.
    let dup = app
        .run(
            &owner,
            c1,
            "inventory_item.create",
            json!({ "name": "Another condenser", "sku": "CD-3T" }),
        )
        .await;
    assert_eq!(code(dup), "duplicate_sku");

    // Same SKU in another company is allowed.
    let other_co = TestApp::ok(
        app.run(
            &owner,
            c2,
            "inventory_item.create",
            json!({ "name": "Condenser", "sku": "CD-3T" }),
        )
        .await,
    );
    assert_eq!(other_co["item"]["sku"], "CD-3T");

    // Account type validation.
    let inv_acct = create_account(
        &app,
        &owner,
        c1,
        json!({ "number": "1200", "name": "Inventory", "account_type": "asset", "sub_type": "inventory" }),
    )
    .await;
    let other_asset = create_account(
        &app,
        &owner,
        c1,
        json!({ "number": "1250", "name": "Supplies Asset", "account_type": "asset", "sub_type": "other_asset" }),
    )
    .await;
    let bank_acct = create_account(
        &app,
        &owner,
        c1,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let cogs_acct = create_account(
        &app,
        &owner,
        c1,
        json!({ "number": "5000", "name": "Materials", "account_type": "expense", "sub_type": "cogs" }),
    )
    .await;
    let stranger_inv = create_account(
        &app,
        &owner,
        c2,
        json!({ "number": "1200", "name": "Other Inventory", "account_type": "asset", "sub_type": "inventory" }),
    )
    .await;

    // Valid inventory + cogs accounts accepted (both inventory and other_asset).
    let with_accts = TestApp::ok(
        app.run(
            &owner,
            c1,
            "inventory_item.create",
            json!({
                "name": "Coil",
                "inventory_account_id": inv_acct,
                "cogs_account_id": cogs_acct,
                "default_cost_cents": 45_000
            }),
        )
        .await,
    );
    assert_eq!(with_accts["item"]["inventory_account_id"], inv_acct.to_string());
    assert_eq!(with_accts["item"]["cogs_account_id"], cogs_acct.to_string());

    TestApp::ok(
        app.run(
            &owner,
            c1,
            "inventory_item.create",
            json!({ "name": "Filter", "inventory_account_id": other_asset }),
        )
        .await,
    );

    // Expense account refused for inventory_account_id.
    let bad_exp = app
        .run(
            &owner,
            c1,
            "inventory_item.create",
            json!({ "name": "Bad1", "inventory_account_id": cogs_acct }),
        )
        .await;
    assert_eq!(code(bad_exp), "invalid_inventory_account");

    // Bank asset account refused for inventory_account_id.
    let bad_bank = app
        .run(
            &owner,
            c1,
            "inventory_item.create",
            json!({ "name": "Bad2", "inventory_account_id": bank_acct }),
        )
        .await;
    assert_eq!(code(bad_bank), "invalid_inventory_account");

    // Asset account refused for cogs_account_id.
    let bad_cogs = app
        .run(
            &owner,
            c1,
            "inventory_item.create",
            json!({ "name": "Bad3", "cogs_account_id": inv_acct }),
        )
        .await;
    assert_eq!(code(bad_cogs), "invalid_cogs_account");

    // Foreign company's account refused.
    let bad_foreign = app
        .run(
            &owner,
            c1,
            "inventory_item.create",
            json!({ "name": "Bad4", "inventory_account_id": stranger_inv }),
        )
        .await;
    assert_eq!(code(bad_foreign), "account_not_found");

    // Blank name and negative default cost refused.
    let bad_name = app
        .run(&owner, c1, "inventory_item.create", json!({ "name": "   " }))
        .await;
    assert_eq!(code(bad_name), "invalid_input");

    let bad_cost = app
        .run(
            &owner,
            c1,
            "inventory_item.create",
            json!({ "name": "Neg", "default_cost_cents": -1 }),
        )
        .await;
    assert_eq!(code(bad_cost), "invalid_input");
}

#[tokio::test]
async fn item_list_search_update_archive_and_company_isolation() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c1 = app.company(&owner).await;
    let c2 = app.company(&owner).await;

    let cond = TestApp::ok(
        app.run(
            &owner,
            c1,
            "inventory_item.create",
            json!({ "name": "Condenser", "sku": "CD-3T" }),
        )
        .await,
    );
    let cond_id = Uuid::parse_str(cond["item"]["id"].as_str().unwrap()).unwrap();

    let retired = TestApp::ok(
        app.run(
            &owner,
            c1,
            "inventory_item.create",
            json!({ "name": "Retired part", "active": false }),
        )
        .await,
    );
    let retired_id = Uuid::parse_str(retired["item"]["id"].as_str().unwrap()).unwrap();

    TestApp::ok(
        app.run(&owner, c2, "inventory_item.create", json!({ "name": "Someone else's" }))
            .await,
    );

    // Default list returns only active items for c1.
    let active_list = TestApp::ok(app.run(&owner, c1, "inventory_item.list", empty()).await);
    let names: Vec<&str> = active_list["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["Condenser"]);

    // include_inactive returns both.
    let all_list = TestApp::ok(
        app.run(&owner, c1, "inventory_item.list", json!({ "include_inactive": true }))
            .await,
    );
    assert_eq!(all_list["items"].as_array().unwrap().len(), 2);

    // Search matches SKU and name case-insensitively.
    let by_sku = TestApp::ok(
        app.run(&owner, c1, "inventory_item.list", json!({ "query": "cd-3" }))
            .await,
    );
    assert_eq!(by_sku["items"].as_array().unwrap().len(), 1);
    assert_eq!(by_sku["items"][0]["sku"], "CD-3T");

    // Update patches fields and refuses no-op.
    let updated = TestApp::ok(
        app.run(
            &owner,
            c1,
            "inventory_item.update",
            json!({ "id": cond_id, "name": "4-ton condenser", "default_cost_cents": 150_000 }),
        )
        .await,
    );
    assert_eq!(updated["item"]["name"], "4-ton condenser");
    assert_eq!(updated["item"]["default_cost_cents"], 150_000);

    let noop = app
        .run(
            &owner,
            c1,
            "inventory_item.update",
            json!({ "id": cond_id, "name": "4-ton condenser" }),
        )
        .await;
    assert_eq!(code(noop), "no_change");

    // Archive and unarchive.
    let arch = TestApp::ok(
        app.run(&owner, c1, "inventory_item.archive", json!({ "id": cond_id }))
            .await,
    );
    assert_eq!(arch["item"]["active"], false);
    assert_eq!(
        code(
            app.run(&owner, c1, "inventory_item.archive", json!({ "id": cond_id }))
                .await
        ),
        "no_change"
    );

    let unarch = TestApp::ok(
        app.run(&owner, c1, "inventory_item.unarchive", json!({ "id": retired_id }))
            .await,
    );
    assert_eq!(unarch["item"]["active"], true);

    // Foreign company item is 404 on get and movements.
    assert_eq!(
        code(
            app.run(&owner, c2, "inventory_item.get", json!({ "id": cond_id }))
                .await
        ),
        "not_found"
    );
    assert_eq!(
        code(
            app.run(&owner, c2, "inventory_item.movements", json!({ "item_id": cond_id }))
                .await
        ),
        "not_found"
    );
}

#[tokio::test]
async fn receive_requires_explicit_accounts_accrual_basis_and_open_books_and_ties_to_gl() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    let bank = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;

    let item = TestApp::ok(
        app.run(
            &owner,
            c,
            "inventory_item.create",
            json!({ "name": "3-ton condenser", "sku": "CD-3T" }),
        )
        .await,
    );
    let item_id = Uuid::parse_str(item["item"]["id"].as_str().unwrap()).unwrap();

    // No implicit account creation during posting!
    let missing_acct = app
        .run(
            &owner,
            c,
            "inventory_item.receive",
            json!({
                "item_id": item_id,
                "quantity": "10",
                "unit_cost_cents": 120_000,
                "offset_account_id": bank,
                "occurred_on": "2026-03-06"
            }),
        )
        .await;
    assert_eq!(code(missing_acct), "inventory_account_missing");

    // Explicit setup creates Inventory, Cost of Goods Sold, Inventory Adjustments.
    let setup = TestApp::ok(app.run(&owner, c, "inventory_item.setup_accounts", empty()).await);
    assert_eq!(setup["created_account_ids"].as_array().unwrap().len(), 3);
    let inv_account_id = Uuid::parse_str(setup["inventory_account"]["id"].as_str().unwrap()).unwrap();
    // Second setup call is no_change.
    assert_eq!(
        code(app.run(&owner, c, "inventory_item.setup_accounts", empty()).await),
        "no_change"
    );

    // Refused before books are opened.
    let unopened = app
        .run(
            &owner,
            c,
            "inventory_item.receive",
            json!({
                "item_id": item_id,
                "quantity": "10",
                "unit_cost_cents": 120_000,
                "offset_account_id": bank,
                "occurred_on": "2026-03-06"
            }),
        )
        .await;
    assert_eq!(code(unopened), "ledger_start_date_missing");

    app.open_books(&owner, c, "2026-01-01").await;

    // Offset cannot be an inventory stock account.
    let self_offset = app
        .run(
            &owner,
            c,
            "inventory_item.receive",
            json!({
                "item_id": item_id,
                "quantity": "10",
                "unit_cost_cents": 120_000,
                "offset_account_id": inv_account_id,
                "occurred_on": "2026-03-06"
            }),
        )
        .await;
    assert_eq!(code(self_offset), "offset_is_stock_account");

    // Preview rolls back without creating movements or journal entries.
    let prev = TestApp::ok(
        app.preview(
            &owner,
            c,
            "inventory_item.receive",
            json!({
                "item_id": item_id,
                "quantity": "5",
                "unit_cost_cents": 100_000,
                "offset_account_id": bank,
                "occurred_on": "2026-03-02"
            }),
        )
        .await,
    );
    assert_eq!(prev["on_hand"]["quantity"], "5");
    let after_prev = TestApp::ok(app.run(&owner, c, "inventory_item.get", json!({ "id": item_id })).await);
    assert_eq!(after_prev["on_hand"]["quantity"], "0");

    // Receive 5 @ 100_000 on Mar 2, then 5 @ 140_000 on Mar 20 -> blended avg = 120_000.
    let r1 = TestApp::ok(
        app.run(
            &owner,
            c,
            "inventory_item.receive",
            json!({
                "item_id": item_id,
                "quantity": "5",
                "unit_cost_cents": 100_000,
                "offset_account_id": bank,
                "occurred_on": "2026-03-02"
            }),
        )
        .await,
    );
    let je1_id = Uuid::parse_str(r1["journal_entry_id"].as_str().unwrap()).unwrap();
    assert_eq!(r1["on_hand"]["quantity"], "5");
    assert_eq!(r1["on_hand"]["value_cents"], 500_000);
    assert_eq!(r1["on_hand"]["unit_cost_cents"], 100_000);

    let r2 = TestApp::ok(
        app.run(
            &owner,
            c,
            "inventory_item.receive",
            json!({
                "item_id": item_id,
                "quantity": "5",
                "total_cost_cents": 700_000,
                "offset_account_id": bank,
                "occurred_on": "2026-03-20"
            }),
        )
        .await,
    );
    assert_eq!(r2["on_hand"]["quantity"], "10");
    assert_eq!(r2["on_hand"]["value_cents"], 1_200_000);
    assert_eq!(r2["on_hand"]["unit_cost_cents"], 120_000);

    // as_of cutoff reports earlier shelf state.
    let as_of_mar10 = TestApp::ok(
        app.run(&owner, c, "inventory_item.on_hand", json!({ "as_of": "2026-03-10" }))
            .await,
    );
    assert_eq!(as_of_mar10["items"][0]["quantity"], "5");
    assert_eq!(as_of_mar10["items"][0]["value_cents"], 500_000);
    assert_eq!(as_of_mar10["items"][0]["unit_cost_cents"], 100_000);
    assert_eq!(as_of_mar10["total_value_cents"], 500_000);

    // Invariants pass: stock account ties to movement ledger.
    let inv_check = TestApp::ok(app.run(&owner, c, "ledger.check_invariants", empty()).await);
    assert_eq!(inv_check["ok"], true);
    assert!(
        inv_check["passed"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == CHECK_INVENTORY_TIES_TO_ITS_MOVEMENTS)
    );

    // Reversing je1 automatically writes an inverse movement and keeps GL and on-hand tied!
    TestApp::ok(app.confirm(&owner, c, "journal.reverse", json!({ "id": je1_id })).await);

    let after_rev = TestApp::ok(app.run(&owner, c, "inventory_item.get", json!({ "id": item_id })).await);
    assert_eq!(after_rev["on_hand"]["quantity"], "5");
    assert_eq!(after_rev["on_hand"]["value_cents"], 700_000);
    assert_eq!(after_rev["on_hand"]["unit_cost_cents"], 140_000);

    let mvs = TestApp::ok(
        app.run(&owner, c, "inventory_item.movements", json!({ "item_id": item_id }))
            .await,
    );
    let mv_rows = mvs["movements"].as_array().unwrap();
    assert_eq!(mv_rows.len(), 3);
    assert!(mv_rows.iter().any(|m| m["reversal"] == true && m["quantity"] == "-5"));

    // Still passes invariants after reversal!
    let inv_after_rev = TestApp::ok(app.run(&owner, c, "ledger.check_invariants", empty()).await);
    assert_eq!(inv_after_rev["ok"], true);

    // Posting directly to Inventory without a movement trips `inventory_ties_to_its_movements`!
    let rogue = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create",
            json!({
                "entry_date": "2026-03-22",
                "memo": "Direct rogue debit to Inventory",
                "lines": [
                    { "account_id": inv_account_id, "side": "debit", "amount": 50_000 },
                    { "account_id": bank, "side": "credit", "amount": 50_000 }
                ]
            }),
        )
        .await,
    );
    let rogue_id = Uuid::parse_str(rogue["journal_entry"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(app.run(&owner, c, "journal.post", json!({ "id": rogue_id })).await);

    let broken = TestApp::ok(app.run(&owner, c, "ledger.check_invariants", empty()).await);
    assert_eq!(broken["ok"], false);
    let failure = broken["failures"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["check"] == CHECK_INVENTORY_TIES_TO_ITS_MOVEMENTS)
        .expect("expected inventory_ties_to_its_movements failure");
    assert_eq!(failure["severity"], "critical");
    assert_eq!(failure["evidence"]["difference_minor"], 50_000);
    assert_eq!(failure["evidence"]["ledger_minor"], 750_000);
    assert_eq!(failure["evidence"]["movements_minor"], 700_000);

    // Cash-basis company refuses stock receipts.
    let cash_co = app.company(&owner).await;
    app.open_books(&owner, cash_co, "2026-01-01").await;
    TestApp::ok(
        app.run(&owner, cash_co, "settings.update", json!({ "default_basis": "cash" }))
            .await,
    );
    let cash_bank = create_account(
        &app,
        &owner,
        cash_co,
        json!({ "number": "1010", "name": "Bank", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let cash_item = TestApp::ok(
        app.run(&owner, cash_co, "inventory_item.create", json!({ "name": "Part" }))
            .await,
    );
    let cash_item_id = Uuid::parse_str(cash_item["item"]["id"].as_str().unwrap()).unwrap();
    let cash_refused = app
        .run(
            &owner,
            cash_co,
            "inventory_item.receive",
            json!({
                "item_id": cash_item_id,
                "quantity": "1",
                "unit_cost_cents": 1_000,
                "offset_account_id": cash_bank,
                "occurred_on": "2026-03-01"
            }),
        )
        .await;
    assert_eq!(code(cash_refused), "inventory_requires_accrual");
}

#[tokio::test]
async fn movements_are_append_only_at_database_level_and_closed_period_refuses_receipt() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;
    TestApp::ok(app.run(&owner, c, "inventory_item.setup_accounts", empty()).await);

    let bank = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1110", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let item = TestApp::ok(
        app.run(&owner, c, "inventory_item.create", json!({ "name": "Valve" }))
            .await,
    );
    let item_id = Uuid::parse_str(item["item"]["id"].as_str().unwrap()).unwrap();

    let rec = TestApp::ok(
        app.run(
            &owner,
            c,
            "inventory_item.receive",
            json!({
                "item_id": item_id,
                "quantity": "2.5",
                "unit_cost_cents": 10_000,
                "offset_account_id": bank,
                "occurred_on": "2026-02-10"
            }),
        )
        .await,
    );
    let mv_id = Uuid::parse_str(rec["movement"]["id"].as_str().unwrap()).unwrap();
    assert_eq!(rec["movement"]["value_cents"], 25_000);

    // Direct SQL UPDATE and DELETE on inventory_movements must fail.
    let mut tx = app.store.begin(c).await.unwrap();
    let upd_err = sqlx::query("UPDATE inventory_movements SET value_cents = 1 WHERE id = $1")
        .bind(mv_id)
        .execute(&mut *tx)
        .await;
    assert!(
        upd_err.is_err(),
        "inventory_movements UPDATE must be blocked by trigger"
    );
    tx.rollback().await.unwrap();

    let mut tx = app.store.begin(c).await.unwrap();
    let del_err = sqlx::query("DELETE FROM inventory_movements WHERE id = $1")
        .bind(mv_id)
        .execute(&mut *tx)
        .await;
    assert!(
        del_err.is_err(),
        "inventory_movements DELETE must be blocked by trigger"
    );
    tx.rollback().await.unwrap();

    // Close Feb 2026 and verify receiving into Feb 2026 is refused with period_locked.
    let periods = TestApp::ok(app.run(&owner, c, "period.list", empty()).await);
    let feb_id = periods["periods"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["start_date"] == "2026-02-01")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": feb_id })).await);

    let locked = app
        .run(
            &owner,
            c,
            "inventory_item.receive",
            json!({
                "item_id": item_id,
                "quantity": "1",
                "unit_cost_cents": 10_000,
                "offset_account_id": bank,
                "occurred_on": "2026-02-15"
            }),
        )
        .await;
    assert_eq!(code(locked), "period_locked");
}

#[tokio::test]
async fn mcp_create_item_is_idempotent_and_get_inventory_on_hand_reports_valuation() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let viewer = app.person("Viewer").await;
    let c = app.company(&owner).await;
    let c_other = app.company(&owner).await;
    app.grant(c, &viewer, Role::Viewer).await;
    app.open_books(&owner, c, "2026-01-01").await;
    TestApp::ok(app.run(&owner, c, "inventory_item.setup_accounts", empty()).await);

    let bank = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1110", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let other_cogs = create_account(
        &app,
        &owner,
        c_other,
        json!({ "number": "5000", "name": "COGS", "account_type": "expense", "sub_type": "cogs" }),
    )
    .await;

    let (_, read_key) = app.agent(c, &owner, &[Permission::Read]).await;
    let (_, prep_key) = app.agent(c, &owner, &[Permission::Read, Permission::Prepare]).await;

    // tools/list exposes get_inventory_on_hand to read key and create_item only to prepare key.
    let read_tools = mcp(
        &app,
        &read_key,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
    )
    .await;
    let read_names: Vec<&str> = read_tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(read_names.contains(&"get_inventory_on_hand"));
    assert!(!read_names.contains(&"create_item"));
    assert!(!read_names.contains(&"inventory_item_receive"));
    // Read-only key must not see posting verbs.
    for v120 in ["issue_to_job", "count_inventory", "adjust_inventory"] {
        assert!(!read_names.contains(&v120));
    }

    let prep_tools = mcp(
        &app,
        &prep_key,
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
    )
    .await;
    let prep_names: Vec<&str> = prep_tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(prep_names.contains(&"create_item"));
    assert!(prep_names.contains(&"get_inventory_on_hand"));
    assert!(!prep_names.contains(&"inventory_item_receive"));

    // Read-only agent cannot call create_item.
    let denied = mcp(
        &app,
        &read_key,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "create_item", "arguments": { "name": "4-ton condenser" } }
        }),
    )
    .await;
    assert_eq!(denied["result"]["isError"], true);

    // Viewer cannot create or receive items.
    assert_eq!(
        code(
            app.run(&viewer, c, "inventory_item.create", json!({ "name": "Nope" }))
                .await
        ),
        "forbidden"
    );

    // create_item creates with default_cost_minor and defaults base_unit to "each".
    let first = parse_mcp_json(
        &mcp(
            &app,
            &prep_key,
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "create_item",
                    "arguments": {
                        "name": "4-ton condenser",
                        "sku": "CD-4T",
                        "default_cost_minor": 140_000
                    }
                }
            }),
        )
        .await,
    );
    assert_eq!(first["created"], true);
    assert_eq!(first["item"]["sku"], "CD-4T");
    assert_eq!(first["item"]["base_unit"], "each");
    assert_eq!(first["item"]["default_cost_cents"], 140_000);
    let first_id = first["item"]["id"].as_str().unwrap().to_owned();

    // Idempotent retry by SKU returns created: false with existing item.
    let retry_sku = parse_mcp_json(
        &mcp(
            &app,
            &prep_key,
            json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "create_item",
                    "arguments": { "name": "4 ton condenser", "sku": "CD-4T" }
                }
            }),
        )
        .await,
    );
    assert_eq!(retry_sku["created"], false);
    assert_eq!(retry_sku["item"]["id"], first_id);

    // Idempotent retry by case/whitespace-insensitive name when no SKU.
    let no_sku_1 = parse_mcp_json(
        &mcp(
            &app,
            &prep_key,
            json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": { "name": "create_item", "arguments": { "name": "Refrigerant R-410A" } }
            }),
        )
        .await,
    );
    assert_eq!(no_sku_1["created"], true);
    let no_sku_2 = parse_mcp_json(
        &mcp(
            &app,
            &prep_key,
            json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "tools/call",
                "params": { "name": "create_item", "arguments": { "name": "  refrigerant r-410a  " } }
            }),
        )
        .await,
    );
    assert_eq!(no_sku_2["created"], false);
    assert_eq!(no_sku_2["item"]["id"], no_sku_1["item"]["id"]);

    // create_item refuses another company's account cleanly.
    let foreign_acct = mcp(
        &app,
        &prep_key,
        json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": {
                "name": "create_item",
                "arguments": { "name": "Foreign Acct Item", "cogs_account_id": other_cogs }
            }
        }),
    )
    .await;
    assert_eq!(foreign_acct["result"]["isError"], true);

    // Receive stock as owner, then query via MCP get_inventory_on_hand as read agent.
    TestApp::ok(
        app.run(
            &owner,
            c,
            "inventory_item.receive",
            json!({
                "item_id": first_id,
                "quantity": "10",
                "unit_cost_cents": 120_000,
                "offset_account_id": bank,
                "occurred_on": "2026-03-06"
            }),
        )
        .await,
    );

    let held = parse_mcp_json(
        &mcp(
            &app,
            &read_key,
            json!({
                "jsonrpc": "2.0",
                "id": 9,
                "method": "tools/call",
                "params": { "name": "get_inventory_on_hand", "arguments": { "item_id": first_id } }
            }),
        )
        .await,
    );
    assert_eq!(held["items"].as_array().unwrap().len(), 1);
    assert_eq!(held["items"][0]["name"], "4-ton condenser");
    assert_eq!(held["items"][0]["quantity"], "10");
    assert_eq!(held["items"][0]["value_cents"], 1_200_000);
    assert_eq!(held["items"][0]["unit_cost_cents"], 120_000);
}

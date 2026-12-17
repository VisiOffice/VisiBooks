//! Integration tests for issue #120: inventory issue to job, adjust, count,
//! `nothing_is_issued_from_an_empty_shelf` invariant, and MCP agent verbs with
//! dry-run defaults.
//!
//! Ports all specs listed in issue #120:
//! - `spec/services/books/inventory/issue_spec.rb`
//! - `spec/services/books/inventory/adjust_spec.rb`
//! - `spec/services/books/inventory/count_spec.rb`
//! - `spec/requests/api/v1/books/agent_inventory_spec.rb`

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
use visibooks_domain::invariants::{
    CHECK_INVENTORY_TIES_TO_ITS_MOVEMENTS, CHECK_NOTHING_IS_ISSUED_FROM_AN_EMPTY_SHELF,
};
use visibooks_domain::inventory::{MovementSourceType, StockQuantity};
use visibooks_domain::permissions::{Permission, Role};
use visibooks_store::inventory::{self, NewInventoryMovement};

async fn create_account(app: &TestApp, actor: &visibooks_server::Actor, company: Uuid, input: Value) -> Uuid {
    let v = TestApp::ok(app.run(actor, company, "account.create", input).await);
    Uuid::parse_str(v["account"]["id"].as_str().unwrap()).unwrap()
}

async fn create_segment_type(
    app: &TestApp,
    actor: &visibooks_server::Actor,
    company: Uuid,
    code_str: &str,
    name: &str,
) -> Uuid {
    let _ = app
        .run(
            actor,
            company,
            "settings.update",
            json!({ "segmentation_enabled": true }),
        )
        .await;
    let v = TestApp::ok(
        app.run(
            actor,
            company,
            "segment_type.create",
            json!({ "code": code_str, "name": name }),
        )
        .await,
    );
    Uuid::parse_str(v["segment_type"]["id"].as_str().unwrap()).unwrap()
}

async fn create_segment(
    app: &TestApp,
    actor: &visibooks_server::Actor,
    company: Uuid,
    segment_type_id: Uuid,
    seg_code: &str,
    name: &str,
) -> Uuid {
    let v = TestApp::ok(
        app.run(
            actor,
            company,
            "segment.create",
            json!({ "segment_type_id": segment_type_id, "code": seg_code, "name": name }),
        )
        .await,
    );
    Uuid::parse_str(v["segment"]["id"].as_str().unwrap()).unwrap()
}

async fn account_net_debit(app: &TestApp, actor: &visibooks_server::Actor, company: Uuid, account_id: Uuid) -> i64 {
    let tb = TestApp::ok(
        app.run(actor, company, "report.trial_balance", json!({ "as_of": "2099-12-31" }))
            .await,
    );
    for row in tb["accounts"].as_array().unwrap() {
        if row["account_id"] == account_id.to_string() {
            let debit = row["debit_total"].as_i64().unwrap();
            let credit = row["credit_total"].as_i64().unwrap();
            return debit - credit;
        }
    }
    0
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

fn parse_mcp_error(res: &Value) -> Value {
    assert_eq!(res["result"]["isError"], true, "expected MCP tool error: {res}");
    let text = res["result"]["content"][0]["text"].as_str().expect("MCP error text");
    serde_json::from_str(text).expect("MCP error JSON")
}

struct InventoryFixture {
    company: Uuid,
    bank: Uuid,
    inv_acct: Uuid,
    cogs_acct: Uuid,
    adj_acct: Uuid,
    item_id: Uuid,
    job_id: Uuid,
}

async fn setup_fixture(app: &TestApp, owner: &visibooks_server::Actor) -> InventoryFixture {
    let company = app.company(owner).await;
    app.open_books(owner, company, "2026-01-01").await;
    let setup = TestApp::ok(app.run(owner, company, "inventory_item.setup_accounts", empty()).await);
    let inv_acct = Uuid::parse_str(setup["inventory_account"]["id"].as_str().unwrap()).unwrap();
    let cogs_acct = Uuid::parse_str(setup["cogs_account"]["id"].as_str().unwrap()).unwrap();
    let adj_acct = Uuid::parse_str(setup["adjustment_account"]["id"].as_str().unwrap()).unwrap();
    let bank = create_account(
        app,
        owner,
        company,
        json!({ "number": "1110", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let item = TestApp::ok(
        app.run(
            owner,
            company,
            "inventory_item.create",
            json!({ "name": "3-ton condenser", "sku": "CD-3T" }),
        )
        .await,
    );
    let item_id = Uuid::parse_str(item["item"]["id"].as_str().unwrap()).unwrap();
    let job_type_id = create_segment_type(app, owner, company, "job", "Job").await;
    let job_id = create_segment(app, owner, company, job_type_id, "J-1", "Baker Street").await;

    InventoryFixture {
        company,
        bank,
        inv_acct,
        cogs_acct,
        adj_acct,
        item_id,
        job_id,
    }
}

async fn receive(
    app: &TestApp,
    owner: &visibooks_server::Actor,
    f: &InventoryFixture,
    quantity: &str,
    unit_cost_cents: i64,
    on: &str,
) -> Value {
    TestApp::ok(
        app.run(
            owner,
            f.company,
            "inventory_item.receive",
            json!({
                "item_id": f.item_id,
                "quantity": quantity,
                "unit_cost_cents": unit_cost_cents,
                "offset_account_id": f.bank,
                "occurred_on": on
            }),
        )
        .await,
    )
}

// ── issue_spec.rb ports ───────────────────────────────────────────────────────

#[tokio::test]
async fn issue_to_job_costs_april_job_blends_weighted_average_and_clears_without_residue() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let f = setup_fixture(&app, &owner).await;

    // March purchase fitted in April: 10 @ $1,200, issue 4 on Apr 8.
    receive(&app, &owner, &f, "10", 120_000, "2026-03-06").await;

    let issued = TestApp::ok(
        app.run(
            &owner,
            f.company,
            "inventory_item.issue",
            json!({
                "item_id": f.item_id,
                "segment_id": f.job_id,
                "quantity": "4",
                "occurred_on": "2026-04-08"
            }),
        )
        .await,
    );
    assert_eq!(issued["issued"], true);
    assert_eq!(issued["cost_cents"], 480_000);
    assert_eq!(issued["provisionally_costed"], false);
    assert_eq!(issued["on_hand"]["quantity"], "6");
    assert_eq!(issued["on_hand"]["value_cents"], 720_000);
    assert_eq!(issued["movement"]["quantity"], "-4");
    assert_eq!(issued["movement"]["value_cents"], -480_000);

    // GL balances match: COGS = 480_000, Inventory = 720_000.
    assert_eq!(account_net_debit(&app, &owner, f.company, f.cogs_acct).await, 480_000);
    assert_eq!(account_net_debit(&app, &owner, f.company, f.inv_acct).await, 720_000);

    // Journal entry date is 2026-04-08, COGS line is tagged with the job segment,
    // Inventory line is untagged.
    let je_id = Uuid::parse_str(issued["journal_entry_id"].as_str().unwrap()).unwrap();
    let je = TestApp::ok(app.run(&owner, f.company, "journal.get", json!({ "id": je_id })).await);
    assert_eq!(je["journal_entry"]["entry_date"], "2026-04-08");
    let lines = je["journal_entry"]["lines"].as_array().unwrap();
    let cogs_line = lines
        .iter()
        .find(|l| l["account_id"] == f.cogs_acct.to_string())
        .expect("cogs line");
    let cogs_segs = cogs_line["segments"].as_array().unwrap();
    assert_eq!(cogs_segs.len(), 1);
    assert_eq!(cogs_segs[0]["segment_id"], f.job_id.to_string());
    let inv_line = lines
        .iter()
        .find(|l| l["account_id"] == f.inv_acct.to_string())
        .expect("inventory line");
    assert!(inv_line["segments"].as_array().unwrap().is_empty());

    // Invariants pass (inventory ties to movements AND nothing issued from empty shelf).
    let inv = TestApp::ok(app.run(&owner, f.company, "ledger.check_invariants", empty()).await);
    assert_eq!(inv["ok"], true);
    let passed = inv["passed"].as_array().unwrap();
    assert!(passed.iter().any(|c| c == CHECK_INVENTORY_TIES_TO_ITS_MOVEMENTS));
    assert!(passed.iter().any(|c| c == CHECK_NOTHING_IS_ISSUED_FROM_AN_EMPTY_SHELF));

    // Reversing the issue puts the stock back on the shelf and preserves invariants.
    TestApp::ok(
        app.confirm(&owner, f.company, "journal.reverse", json!({ "id": je_id }))
            .await,
    );
    let after_rev = TestApp::ok(
        app.run(&owner, f.company, "inventory_item.get", json!({ "id": f.item_id }))
            .await,
    );
    assert_eq!(after_rev["on_hand"]["quantity"], "10");
    assert_eq!(after_rev["on_hand"]["value_cents"], 1_200_000);
    let inv_after_rev = TestApp::ok(app.run(&owner, f.company, "ledger.check_invariants", empty()).await);
    assert_eq!(inv_after_rev["ok"], true);

    // Weighted average blending (fresh company): 5 @ 100_000 + 5 @ 140_000 -> issue 1 @ 120_000.
    let f2 = setup_fixture(&app, &owner).await;
    receive(&app, &owner, &f2, "5", 100_000, "2026-03-02").await;
    receive(&app, &owner, &f2, "5", 140_000, "2026-03-20").await;
    let blended = TestApp::ok(
        app.run(
            &owner,
            f2.company,
            "inventory_item.issue",
            json!({
                "item_id": f2.item_id,
                "segment_id": f2.job_id,
                "quantity": "1",
                "occurred_on": "2026-04-08"
            }),
        )
        .await,
    );
    assert_eq!(blended["unit_cost_cents"], 120_000);
    assert_eq!(blended["cost_cents"], 120_000);
    assert_eq!(account_net_debit(&app, &owner, f2.company, f2.cogs_acct).await, 120_000);

    // Exact clear leaves zero rounding residue (3 @ 100_001 -> issue 3 -> 0 qty, 0 value).
    let f3 = setup_fixture(&app, &owner).await;
    receive(&app, &owner, &f3, "3", 100_001, "2026-03-06").await;
    let cleared = TestApp::ok(
        app.run(
            &owner,
            f3.company,
            "inventory_item.issue",
            json!({
                "item_id": f3.item_id,
                "segment_id": f3.job_id,
                "quantity": "3",
                "occurred_on": "2026-04-08"
            }),
        )
        .await,
    );
    assert_eq!(cleared["on_hand"]["quantity"], "0");
    assert_eq!(cleared["on_hand"]["value_cents"], 0);
    assert_eq!(account_net_debit(&app, &owner, f3.company, f3.inv_acct).await, 0);
}

#[tokio::test]
async fn issue_from_empty_shelf_overshoot_as_of_chronology_and_invariants() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    app.set_now(Utc.with_ymd_and_hms(2026, 4, 22, 12, 0, 0).unwrap());

    // 1. Empty shelf with prior receipt uses last known unit cost and marks provisional.
    let f1 = setup_fixture(&app, &owner).await;
    receive(&app, &owner, &f1, "2", 120_000, "2026-03-06").await;
    TestApp::ok(
        app.run(
            &owner,
            f1.company,
            "inventory_item.issue",
            json!({ "item_id": f1.item_id, "segment_id": f1.job_id, "quantity": "2", "occurred_on": "2026-04-08" }),
        )
        .await,
    );
    let empty_issue = TestApp::ok(
        app.run(
            &owner,
            f1.company,
            "inventory_item.issue",
            json!({ "item_id": f1.item_id, "segment_id": f1.job_id, "quantity": "1", "occurred_on": "2026-04-20" }),
        )
        .await,
    );
    assert_eq!(empty_issue["provisionally_costed"], true);
    assert_eq!(empty_issue["movement"]["value_cents"], -120_000);
    assert_eq!(empty_issue["on_hand"]["quantity"], "-1");

    // Invariant reports warning (2 days old <= 7 days).
    let inv_warn = TestApp::ok(app.run(&owner, f1.company, "ledger.check_invariants", empty()).await);
    let fail_warn = inv_warn["failures"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["check"] == CHECK_NOTHING_IS_ISSUED_FROM_AN_EMPTY_SHELF)
        .expect("expected nothing_is_issued_from_an_empty_shelf warning");
    assert_eq!(fail_warn["severity"], "warning");
    assert_eq!(fail_warn["evidence"]["items"][0]["short_by"], "1");
    assert_eq!(fail_warn["evidence"]["provisionally_costed"], 1);

    // Move clock > 7 days forward -> escalates to critical!
    app.set_now(Utc.with_ymd_and_hms(2026, 4, 29, 12, 0, 0).unwrap());
    let inv_crit = TestApp::ok(app.run(&owner, f1.company, "ledger.check_invariants", empty()).await);
    let fail_crit = inv_crit["failures"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["check"] == CHECK_NOTHING_IS_ISSUED_FROM_AN_EMPTY_SHELF)
        .expect("expected critical escalation");
    assert_eq!(fail_crit["severity"], "critical");

    // Reversing the provisional issue clears the invariant!
    let prov_je_id = Uuid::parse_str(empty_issue["journal_entry_id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.confirm(&owner, f1.company, "journal.reverse", json!({ "id": prov_je_id }))
            .await,
    );
    let inv_cleared = TestApp::ok(app.run(&owner, f1.company, "ledger.check_invariants", empty()).await);
    assert_eq!(inv_cleared["ok"], true);
    assert!(
        inv_cleared["passed"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c == CHECK_NOTHING_IS_ISSUED_FROM_AN_EMPTY_SHELF)
    );

    // 2. Never received + default_cost_cents fallback -> provisional; without basis -> refused.
    let f2 = setup_fixture(&app, &owner).await;
    let no_basis = app
        .run(
            &owner,
            f2.company,
            "inventory_item.issue",
            json!({ "item_id": f2.item_id, "segment_id": f2.job_id, "quantity": "1", "occurred_on": "2026-04-08" }),
        )
        .await;
    assert_eq!(code(no_basis), "no_cost_basis");

    TestApp::ok(
        app.run(
            &owner,
            f2.company,
            "inventory_item.update",
            json!({ "id": f2.item_id, "default_cost_cents": 99_000 }),
        )
        .await,
    );
    let from_default = TestApp::ok(
        app.run(
            &owner,
            f2.company,
            "inventory_item.issue",
            json!({ "item_id": f2.item_id, "segment_id": f2.job_id, "quantity": "2", "occurred_on": "2026-04-08" }),
        )
        .await,
    );
    assert_eq!(from_default["movement"]["value_cents"], -198_000);
    assert_eq!(from_default["provisionally_costed"], true);

    // 3. Overshoot: held 3 @ 100_000, issue 5 -> 500_000 provisional (never gives away overshoot).
    let f3 = setup_fixture(&app, &owner).await;
    receive(&app, &owner, &f3, "3", 100_000, "2026-03-06").await;
    let overshoot = TestApp::ok(
        app.run(
            &owner,
            f3.company,
            "inventory_item.issue",
            json!({ "item_id": f3.item_id, "segment_id": f3.job_id, "quantity": "5", "occurred_on": "2026-04-08" }),
        )
        .await,
    );
    assert_eq!(overshoot["movement"]["value_cents"], -500_000);
    assert_eq!(overshoot["provisionally_costed"], true);
    assert_eq!(account_net_debit(&app, &owner, f3.company, f3.cogs_acct).await, 500_000);

    // 4. Overshoot with no unit_cost_snapshot and no default_cost refuses cleanly.
    let f4 = setup_fixture(&app, &owner).await;
    let dummy_je = TestApp::ok(
        app.run(
            &owner,
            f4.company,
            "journal.create",
            json!({
                "entry_date": "2026-03-06",
                "memo": "Seed",
                "lines": [
                    { "account_id": f4.inv_acct, "side": "debit", "amount": 300_000 },
                    { "account_id": f4.bank, "side": "credit", "amount": 300_000 }
                ]
            }),
        )
        .await,
    );
    let dummy_je_id = Uuid::parse_str(dummy_je["journal_entry"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.run(&owner, f4.company, "journal.post", json!({ "id": dummy_je_id }))
            .await,
    );
    let mut tx = app.store.begin(f4.company).await.unwrap();
    inventory::insert_movement(
        &mut tx,
        f4.company,
        NewInventoryMovement {
            item_id: f4.item_id,
            occurred_on: NaiveDate::from_ymd_opt(2026, 3, 6).unwrap(),
            quantity: "3".parse::<StockQuantity>().unwrap(),
            value_cents: Cents(300_000),
            unit_cost_snapshot: None,
            source_type: MovementSourceType::JournalEntry,
            source_id: Some(dummy_je_id),
            journal_entry_id: Some(dummy_je_id),
            segment_id: None,
            provisional: false,
            reversal_of_id: None,
        },
        app.now(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let no_overshoot_basis = app
        .run(
            &owner,
            f4.company,
            "inventory_item.issue",
            json!({ "item_id": f4.item_id, "segment_id": f4.job_id, "quantity": "5", "occurred_on": "2026-04-08" }),
        )
        .await;
    assert_eq!(code(no_overshoot_basis), "no_cost_basis");

    // 5. Costs from shelf as of issue date (ignores May receipt when issuing in April),
    // and refuses backdating behind an already-costed outbound movement.
    let f5 = setup_fixture(&app, &owner).await;
    receive(&app, &owner, &f5, "5", 100_000, "2026-03-02").await;
    receive(&app, &owner, &f5, "5", 300_000, "2026-05-02").await;
    let apr_issue = TestApp::ok(
        app.run(
            &owner,
            f5.company,
            "inventory_item.issue",
            json!({ "item_id": f5.item_id, "segment_id": f5.job_id, "quantity": "1", "occurred_on": "2026-04-08" }),
        )
        .await,
    );
    assert_eq!(apr_issue["unit_cost_cents"], 100_000);

    // Issue on May 4 succeeds (after Apr 8), then trying to backdate another issue to Apr 15 refuses.
    TestApp::ok(
        app.run(
            &owner,
            f5.company,
            "inventory_item.issue",
            json!({ "item_id": f5.item_id, "segment_id": f5.job_id, "quantity": "2", "occurred_on": "2026-05-04" }),
        )
        .await,
    );
    let backdated = app
        .run(
            &owner,
            f5.company,
            "inventory_item.issue",
            json!({ "item_id": f5.item_id, "segment_id": f5.job_id, "quantity": "2", "occurred_on": "2026-04-15" }),
        )
        .await;
    assert_eq!(code(backdated), "backdated_outbound");
}

#[tokio::test]
async fn issue_refusals_non_positive_non_job_segment_foreign_closed_period_and_cash_basis() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let f = setup_fixture(&app, &owner).await;
    receive(&app, &owner, &f, "5", 100_000, "2026-03-06").await;

    // Zero or negative quantity refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                f.company,
                "inventory_item.issue",
                json!({ "item_id": f.item_id, "segment_id": f.job_id, "quantity": "0", "occurred_on": "2026-04-08" }),
            )
            .await
        ),
        "non_positive_quantity"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                f.company,
                "inventory_item.issue",
                json!({ "item_id": f.item_id, "segment_id": f.job_id, "quantity": "-1", "occurred_on": "2026-04-08" }),
            )
            .await
        ),
        "non_positive_quantity"
    );

    // Non-job segment type MUST be refused (issue #120 "Don't carry over").
    let dept_type = create_segment_type(&app, &owner, f.company, "department", "Department").await;
    let dept_seg = create_segment(&app, &owner, f.company, dept_type, "OPS", "Operations").await;
    let non_job = app
        .run(
            &owner,
            f.company,
            "inventory_item.issue",
            json!({ "item_id": f.item_id, "segment_id": dept_seg, "quantity": "1", "occurred_on": "2026-04-08" }),
        )
        .await;
    assert_eq!(code(non_job), "segment_not_job");

    // Foreign company's job segment refused as not_found.
    let other_co = app.company(&owner).await;
    let other_job_type = create_segment_type(&app, &owner, other_co, "job", "Job").await;
    let other_job = create_segment(&app, &owner, other_co, other_job_type, "X", "Theirs").await;
    let foreign = app
        .run(
            &owner,
            f.company,
            "inventory_item.issue",
            json!({ "item_id": f.item_id, "segment_id": other_job, "quantity": "1", "occurred_on": "2026-04-08" }),
        )
        .await;
    assert_eq!(code(foreign), "not_found");

    // Closed period refused.
    let apr = TestApp::ok(
        app.run(
            &owner,
            f.company,
            "period.create",
            json!({ "name": "April 2026", "start_date": "2026-04-01", "end_date": "2026-04-30" }),
        )
        .await,
    );
    let apr_id = apr["period"]["id"].as_str().unwrap();
    TestApp::ok(
        app.run(&owner, f.company, "period.close", json!({ "id": apr_id }))
            .await,
    );
    let closed = app
        .run(
            &owner,
            f.company,
            "inventory_item.issue",
            json!({ "item_id": f.item_id, "segment_id": f.job_id, "quantity": "1", "occurred_on": "2026-04-08" }),
        )
        .await;
    assert_eq!(code(closed), "period_locked");

    // Cash-basis books refused.
    TestApp::ok(
        app.run(&owner, f.company, "settings.update", json!({ "default_basis": "cash" }))
            .await,
    );
    let cash = app
        .run(
            &owner,
            f.company,
            "inventory_item.issue",
            json!({ "item_id": f.item_id, "segment_id": f.job_id, "quantity": "1", "occurred_on": "2026-05-08" }),
        )
        .await;
    assert_eq!(code(cash), "inventory_requires_accrual");
}

// ── adjust_spec.rb ports ──────────────────────────────────────────────────────

#[tokio::test]
async fn adjust_write_offs_arrivals_custom_offset_and_refusals() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;

    // 1. Write-off uses shelf average, lands in Inventory Adjustments (not COGS),
    // and keeps ledger + movements tied.
    let f = setup_fixture(&app, &owner).await;
    receive(&app, &owner, &f, "10", 120_000, "2026-03-06").await;

    let write_off = TestApp::ok(
        app.run(
            &owner,
            f.company,
            "inventory_item.adjust",
            json!({
                "item_id": f.item_id,
                "quantity_delta": "-2",
                "reason": "Damaged in the van",
                "occurred_on": "2026-04-08"
            }),
        )
        .await,
    );
    assert_eq!(write_off["adjusted"], true);
    assert_eq!(write_off["value_cents"], -240_000);
    assert_eq!(write_off["provisionally_costed"], false);
    assert_eq!(write_off["on_hand"]["quantity"], "8");
    assert_eq!(write_off["on_hand"]["value_cents"], 960_000);
    assert_eq!(account_net_debit(&app, &owner, f.company, f.inv_acct).await, 960_000);
    assert_eq!(account_net_debit(&app, &owner, f.company, f.adj_acct).await, 240_000);
    assert_eq!(account_net_debit(&app, &owner, f.company, f.cogs_acct).await, 0);

    // Positive arrival values from shelf average and is NOT provisional!
    let found = TestApp::ok(
        app.run(
            &owner,
            f.company,
            "inventory_item.adjust",
            json!({
                "item_id": f.item_id,
                "quantity_delta": "2",
                "reason": "Found behind the racking",
                "occurred_on": "2026-04-09"
            }),
        )
        .await,
    );
    assert_eq!(found["value_cents"], 240_000);
    assert_eq!(found["provisionally_costed"], false);
    assert_eq!(found["on_hand"]["quantity"], "10");
    assert_eq!(found["on_hand"]["value_cents"], 1_200_000);
    assert_eq!(account_net_debit(&app, &owner, f.company, f.adj_acct).await, 0);

    // Explicit unit_cost_cents on positive arrival overrides average and is certain.
    let explicit_cost = TestApp::ok(
        app.run(
            &owner,
            f.company,
            "inventory_item.adjust",
            json!({
                "item_id": f.item_id,
                "quantity_delta": "2",
                "reason": "Rebuilt return",
                "unit_cost_cents": 90_000,
                "occurred_on": "2026-04-10"
            }),
        )
        .await,
    );
    assert_eq!(explicit_cost["value_cents"], 180_000);
    assert_eq!(explicit_cost["provisionally_costed"], false);

    // Both invariants pass!
    let inv = TestApp::ok(app.run(&owner, f.company, "ledger.check_invariants", empty()).await);
    assert_eq!(inv["ok"], true);

    // 2. Caller-named offset_account_id works even without Inventory Adjustments account.
    let co_custom = app.company(&owner).await;
    app.open_books(&owner, co_custom, "2026-01-01").await;
    let custom_inv = create_account(
        &app,
        &owner,
        co_custom,
        json!({ "number": "1200", "name": "Inventory", "account_type": "asset", "sub_type": "inventory" }),
    )
    .await;
    let custom_bank = create_account(
        &app,
        &owner,
        co_custom,
        json!({ "number": "1010", "name": "Bank", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let cutover = create_account(
        &app,
        &owner,
        co_custom,
        json!({ "number": "3900", "name": "Cutover Equity", "account_type": "equity", "sub_type": "owners_equity" }),
    )
    .await;
    let custom_item = TestApp::ok(
        app.run(&owner, co_custom, "inventory_item.create", json!({ "name": "Pump" }))
            .await,
    );
    let custom_item_id = Uuid::parse_str(custom_item["item"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.run(
            &owner,
            co_custom,
            "inventory_item.receive",
            json!({
                "item_id": custom_item_id,
                "quantity": "10",
                "unit_cost_cents": 120_000,
                "offset_account_id": custom_bank,
                "occurred_on": "2026-03-06"
            }),
        )
        .await,
    );
    TestApp::ok(
        app.run(
            &owner,
            co_custom,
            "inventory_item.adjust",
            json!({
                "item_id": custom_item_id,
                "quantity_delta": "-2",
                "reason": "Cutover correction",
                "offset_account_id": cutover,
                "occurred_on": "2026-04-08"
            }),
        )
        .await,
    );
    assert_eq!(account_net_debit(&app, &owner, co_custom, cutover).await, 240_000);
    assert_eq!(account_net_debit(&app, &owner, co_custom, custom_inv).await, 960_000);

    // 3. Exact-clear write-off leaves zero residue; overshoot write-off marks provisional.
    let f_clear = setup_fixture(&app, &owner).await;
    receive(&app, &owner, &f_clear, "3", 100_001, "2026-03-06").await;
    let cleared = TestApp::ok(
        app.run(
            &owner,
            f_clear.company,
            "inventory_item.adjust",
            json!({ "item_id": f_clear.item_id, "quantity_delta": "-3", "reason": "Scrapped", "occurred_on": "2026-04-08" }),
        )
        .await,
    );
    assert_eq!(cleared["on_hand"]["quantity"], "0");
    assert_eq!(cleared["on_hand"]["value_cents"], 0);
    assert_eq!(
        account_net_debit(&app, &owner, f_clear.company, f_clear.inv_acct).await,
        0
    );

    let f_over = setup_fixture(&app, &owner).await;
    receive(&app, &owner, &f_over, "2", 120_000, "2026-03-06").await;
    let over = TestApp::ok(
        app.run(
            &owner,
            f_over.company,
            "inventory_item.adjust",
            json!({ "item_id": f_over.item_id, "quantity_delta": "-3", "reason": "Missing", "occurred_on": "2026-04-08" }),
        )
        .await,
    );
    assert_eq!(over["provisionally_costed"], true);
    assert_eq!(over["value_cents"], -360_000);

    // 4. Positive arrival on empty shelf: refuses without basis, provisional with default_cost_cents.
    let f_empty = setup_fixture(&app, &owner).await;
    let no_basis = app
        .run(
            &owner,
            f_empty.company,
            "inventory_item.adjust",
            json!({ "item_id": f_empty.item_id, "quantity_delta": "2", "reason": "Opening stock", "occurred_on": "2026-04-08" }),
        )
        .await;
    assert_eq!(code(no_basis), "no_cost_basis");
    TestApp::ok(
        app.run(
            &owner,
            f_empty.company,
            "inventory_item.update",
            json!({ "id": f_empty.item_id, "default_cost_cents": 99_000 }),
        )
        .await,
    );
    let est = TestApp::ok(
        app.run(
            &owner,
            f_empty.company,
            "inventory_item.adjust",
            json!({ "item_id": f_empty.item_id, "quantity_delta": "2", "reason": "Opening stock", "occurred_on": "2026-04-08" }),
        )
        .await,
    );
    assert_eq!(est["provisionally_costed"], true);
    assert_eq!(est["value_cents"], 198_000);

    // 5. Refusals: zero delta, blank reason, stock offset, foreign offset, backdated, closed period, cash basis.
    assert_eq!(
        code(
            app.run(
                &owner,
                f.company,
                "inventory_item.adjust",
                json!({ "item_id": f.item_id, "quantity_delta": "0", "reason": "None", "occurred_on": "2026-04-12" }),
            )
            .await
        ),
        "zero_adjustment"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                f.company,
                "inventory_item.adjust",
                json!({ "item_id": f.item_id, "quantity_delta": "-1", "reason": "   ", "occurred_on": "2026-04-12" }),
            )
            .await
        ),
        "missing_reason"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                f.company,
                "inventory_item.adjust",
                json!({
                    "item_id": f.item_id,
                    "quantity_delta": "-1",
                    "reason": "Self offset",
                    "offset_account_id": f.inv_acct,
                    "occurred_on": "2026-04-12"
                }),
            )
            .await
        ),
        "offset_is_stock_account"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                f.company,
                "inventory_item.adjust",
                json!({
                    "item_id": f.item_id,
                    "quantity_delta": "-1",
                    "reason": "Foreign offset",
                    "offset_account_id": cutover,
                    "occurred_on": "2026-04-12"
                }),
            )
            .await
        ),
        "not_found"
    );

    // Backdated behind an already-costed issue.
    TestApp::ok(
        app.run(
            &owner,
            f.company,
            "inventory_item.issue",
            json!({ "item_id": f.item_id, "segment_id": f.job_id, "quantity": "1", "occurred_on": "2026-05-04" }),
        )
        .await,
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                f.company,
                "inventory_item.adjust",
                json!({ "item_id": f.item_id, "quantity_delta": "-1", "reason": "Late", "occurred_on": "2026-04-20" }),
            )
            .await
        ),
        "backdated_outbound"
    );

    // Closed period refused.
    let jun = TestApp::ok(
        app.run(
            &owner,
            f.company,
            "period.create",
            json!({ "name": "June 2026", "start_date": "2026-06-01", "end_date": "2026-06-30" }),
        )
        .await,
    );
    TestApp::ok(
        app.run(
            &owner,
            f.company,
            "period.close",
            json!({ "id": jun["period"]["id"].as_str().unwrap() }),
        )
        .await,
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                f.company,
                "inventory_item.adjust",
                json!({ "item_id": f.item_id, "quantity_delta": "-1", "reason": "Closed", "occurred_on": "2026-06-15" }),
            )
            .await
        ),
        "period_locked"
    );

    // Cash-basis refused.
    TestApp::ok(
        app.run(&owner, f.company, "settings.update", json!({ "default_basis": "cash" }))
            .await,
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                f.company,
                "inventory_item.adjust",
                json!({ "item_id": f.item_id, "quantity_delta": "-1", "reason": "Cash", "occurred_on": "2026-07-01" }),
            )
            .await
        ),
        "inventory_requires_accrual"
    );
}

// ── count_spec.rb ports ───────────────────────────────────────────────────────

#[tokio::test]
async fn count_agreeing_variance_as_of_rollback_and_event_recording() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let f = setup_fixture(&app, &owner).await;
    receive(&app, &owner, &f, "10", 120_000, "2026-03-02").await;

    // 1. Agreeing count posts nothing, omits journal_entry_id, and records `inventory_counted` event!
    let matched = TestApp::ok(
        app.run(
            &owner,
            f.company,
            "inventory_item.count",
            json!({ "item_id": f.item_id, "counted_quantity": "10", "occurred_on": "2026-04-08" }),
        )
        .await,
    );
    assert_eq!(matched["counted"], true);
    assert_eq!(matched["matched"], true);
    assert_eq!(matched["variance"], "0");
    assert!(matched.get("journal_entry_id").is_none());

    let mvs = TestApp::ok(
        app.run(
            &owner,
            f.company,
            "inventory_item.movements",
            json!({ "item_id": f.item_id }),
        )
        .await,
    );
    assert_eq!(mvs["movements"].as_array().unwrap().len(), 1);

    let events = TestApp::ok(
        app.run(&owner, f.company, "event.list", json!({ "kind": "inventory_counted" }))
            .await,
    );
    let evs = events["events"].as_array().unwrap();
    assert_eq!(evs.len(), 1);
    assert_eq!(evs[0]["payload"]["item_id"], f.item_id.to_string());
    assert_eq!(evs[0]["payload"]["counted_on"], "2026-04-08");
    assert_eq!(evs[0]["payload"]["counted_quantity"], "10");
    assert_eq!(evs[0]["payload"]["variance"], "0");
    assert!(evs[0]["payload"]["journal_entry_id"].is_null());

    // 2. Count against shelf as of count date (future May receipt ignored on Apr 8).
    receive(&app, &owner, &f, "5", 120_000, "2026-05-02").await;
    let as_of_count = TestApp::ok(
        app.run(
            &owner,
            f.company,
            "inventory_item.count",
            json!({ "item_id": f.item_id, "counted_quantity": "10", "occurred_on": "2026-04-08" }),
        )
        .await,
    );
    assert_eq!(as_of_count["matched"], true);

    // 3. Shortage writes off the missing units with "Physical count" memo.
    let f2 = setup_fixture(&app, &owner).await;
    receive(&app, &owner, &f2, "10", 120_000, "2026-03-06").await;
    let short = TestApp::ok(
        app.run(
            &owner,
            f2.company,
            "inventory_item.count",
            json!({ "item_id": f2.item_id, "counted_quantity": "8", "occurred_on": "2026-04-08" }),
        )
        .await,
    );
    assert_eq!(short["matched"], false);
    assert_eq!(short["variance"], "-2");
    assert_eq!(short["on_hand"]["quantity"], "8");
    assert_eq!(short["on_hand"]["value_cents"], 960_000);
    let short_je_id = Uuid::parse_str(short["journal_entry_id"].as_str().unwrap()).unwrap();
    let short_je = TestApp::ok(
        app.run(&owner, f2.company, "journal.get", json!({ "id": short_je_id }))
            .await,
    );
    assert!(
        short_je["journal_entry"]["memo"]
            .as_str()
            .unwrap()
            .contains("Physical count")
    );

    // 4. Surplus brings in what turned up.
    let surplus = TestApp::ok(
        app.run(
            &owner,
            f2.company,
            "inventory_item.count",
            json!({ "item_id": f2.item_id, "counted_quantity": "9", "occurred_on": "2026-04-09" }),
        )
        .await,
    );
    assert_eq!(surplus["matched"], false);
    assert_eq!(surplus["variance"], "1");
    assert_eq!(surplus["on_hand"]["quantity"], "9");
    assert_eq!(surplus["on_hand"]["value_cents"], 1_080_000);

    // 5. Refused adjustment leaves NOTHING behind (no movement, no `inventory_counted` event).
    let f3 = setup_fixture(&app, &owner).await;
    receive(&app, &owner, &f3, "10", 120_000, "2026-03-06").await;
    let apr = TestApp::ok(
        app.run(
            &owner,
            f3.company,
            "period.create",
            json!({ "name": "April 2026", "start_date": "2026-04-01", "end_date": "2026-04-30" }),
        )
        .await,
    );
    TestApp::ok(
        app.run(
            &owner,
            f3.company,
            "period.close",
            json!({ "id": apr["period"]["id"].as_str().unwrap() }),
        )
        .await,
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                f3.company,
                "inventory_item.count",
                json!({ "item_id": f3.item_id, "counted_quantity": "8", "occurred_on": "2026-04-08" }),
            )
            .await
        ),
        "period_locked"
    );
    let f3_events = TestApp::ok(
        app.run(&owner, f3.company, "event.list", json!({ "kind": "inventory_counted" }))
            .await,
    );
    assert!(f3_events["events"].as_array().unwrap().is_empty());
    let f3_item = TestApp::ok(
        app.run(&owner, f3.company, "inventory_item.get", json!({ "id": f3.item_id }))
            .await,
    );
    assert_eq!(f3_item["on_hand"]["quantity"], "10");

    // 6. Negative count refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                f3.company,
                "inventory_item.count",
                json!({ "item_id": f3.item_id, "counted_quantity": "-1", "occurred_on": "2026-05-08" }),
            )
            .await
        ),
        "negative_count"
    );

    // 7. Cash-basis books refuses count with variance and explains why.
    TestApp::ok(
        app.run(
            &owner,
            f3.company,
            "settings.update",
            json!({ "default_basis": "cash" }),
        )
        .await,
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                f3.company,
                "inventory_item.count",
                json!({ "item_id": f3.item_id, "counted_quantity": "8", "occurred_on": "2026-05-08" }),
            )
            .await
        ),
        "inventory_requires_accrual"
    );
}

// ── agent_inventory_spec.rb ports + dry-run default ("Don't carry over") ─────

#[tokio::test]
async fn mcp_inventory_verbs_default_to_dry_run_enforce_scopes_and_execute_when_opted_in() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let viewer = app.person("Viewer").await;
    let f = setup_fixture(&app, &owner).await;
    app.grant(f.company, &viewer, Role::Viewer).await;
    receive(&app, &owner, &f, "10", 120_000, "2026-03-06").await;

    let (_, prep_key) = app
        .agent(f.company, &owner, &[Permission::Read, Permission::Prepare])
        .await;
    let (_, post_key) = app
        .agent(
            f.company,
            &owner,
            &[Permission::Read, Permission::Prepare, Permission::Post],
        )
        .await;

    // 1. tools/list advertises the 3 verbs ONLY to Post-scoped keys, with dry_run default true.
    let prep_tools = mcp(
        &app,
        &prep_key,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
    )
    .await;
    let prep_names: Vec<&str> = prep_tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    for v in ["issue_to_job", "adjust_inventory", "count_inventory"] {
        assert!(!prep_names.contains(&v), "prepare key must not see {v}");
    }

    let post_tools = mcp(
        &app,
        &post_key,
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
    )
    .await;
    let tools = post_tools["result"]["tools"].as_array().unwrap();
    for v in ["issue_to_job", "adjust_inventory", "count_inventory"] {
        let tool = tools
            .iter()
            .find(|t| t["name"] == v)
            .unwrap_or_else(|| panic!("post key missing {v}"));
        assert_eq!(
            tool["inputSchema"]["properties"]["dry_run"]["default"], true,
            "{v} must default to dry_run=true"
        );
    }

    // 2. Scope & role enforcement: prepare-only agent key and Viewer person are refused.
    let unauth_issue = parse_mcp_error(
        &mcp(
            &app,
            &prep_key,
            json!({
                "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": {
                    "name": "issue_to_job",
                    "arguments": { "item_id": f.item_id, "segment_id": f.job_id, "quantity": 1, "dry_run": false }
                }
            }),
        )
        .await,
    );
    assert_eq!(unauth_issue["code"], "mutation_not_authorized");
    assert_eq!(unauth_issue["decision"]["reason"], "scope_missing");

    let unauth_adjust = parse_mcp_error(
        &mcp(
            &app,
            &prep_key,
            json!({
                "jsonrpc": "2.0", "id": 4, "method": "tools/call",
                "params": {
                    "name": "adjust_inventory",
                    "arguments": { "item_id": f.item_id, "quantity_delta": -1, "reason": "Damaged", "dry_run": false }
                }
            }),
        )
        .await,
    );
    assert_eq!(unauth_adjust["code"], "mutation_not_authorized");
    assert_eq!(unauth_adjust["decision"]["reason"], "scope_missing");

    assert_eq!(
        code(
            app.run(
                &viewer,
                f.company,
                "inventory_item.issue",
                json!({ "item_id": f.item_id, "segment_id": f.job_id, "quantity": "1" }),
            )
            .await
        ),
        "forbidden"
    );

    // 3. Dry-run DEFAULT on issue_to_job: returns preview result but leaves shelf at 10!
    let preview_issue = parse_mcp_json(
        &mcp(
            &app,
            &post_key,
            json!({
                "jsonrpc": "2.0", "id": 5, "method": "tools/call",
                "params": {
                    "name": "issue_to_job",
                    "arguments": {
                        "item_id": f.item_id,
                        "segment_id": f.job_id,
                        "quantity": 4,
                        "occurred_on": "2026-04-08"
                    }
                }
            }),
        )
        .await,
    );
    assert_eq!(preview_issue["preview"], true);
    assert_eq!(preview_issue["issued"], true);
    assert_eq!(preview_issue["cost_cents"], 480_000);
    assert_eq!(preview_issue["on_hand"]["quantity"], "6");
    assert!(preview_issue.get("event_ids").is_none());
    // Shelf is STILL 10 in DB because dry_run defaulted to true!
    let still_ten = TestApp::ok(
        app.run(&owner, f.company, "inventory_item.get", json!({ "id": f.item_id }))
            .await,
    );
    assert_eq!(still_ten["on_hand"]["quantity"], "10");

    // Passing dry_run: false executes and commits!
    let committed_issue = parse_mcp_json(
        &mcp(
            &app,
            &post_key,
            json!({
                "jsonrpc": "2.0", "id": 6, "method": "tools/call",
                "params": {
                    "name": "issue_to_job",
                    "arguments": {
                        "item_id": f.item_id,
                        "segment_id": f.job_id,
                        "quantity": 4,
                        "occurred_on": "2026-04-08",
                        "dry_run": false
                    }
                }
            }),
        )
        .await,
    );
    assert_eq!(committed_issue["issued"], true);
    assert_eq!(committed_issue["cost_cents"], 480_000);
    assert_eq!(committed_issue["provisionally_costed"], false);
    assert_eq!(committed_issue["on_hand"]["quantity"], "6");

    // 4. count_inventory defaults to dry_run (leaves no event), then executes with dry_run: false.
    let preview_count = parse_mcp_json(
        &mcp(
            &app,
            &post_key,
            json!({
                "jsonrpc": "2.0", "id": 7, "method": "tools/call",
                "params": {
                    "name": "count_inventory",
                    "arguments": {
                        "item_id": f.item_id,
                        "counted_quantity": 5,
                        "occurred_on": "2026-04-09"
                    }
                }
            }),
        )
        .await,
    );
    assert_eq!(preview_count["preview"], true);
    assert_eq!(preview_count["variance"], "-1");
    assert!(preview_count.get("event_ids").is_none());
    let no_ev = TestApp::ok(
        app.run(&owner, f.company, "event.list", json!({ "kind": "inventory_counted" }))
            .await,
    );
    assert!(no_ev["events"].as_array().unwrap().is_empty());

    let committed_count = parse_mcp_json(
        &mcp(
            &app,
            &post_key,
            json!({
                "jsonrpc": "2.0", "id": 8, "method": "tools/call",
                "params": {
                    "name": "count_inventory",
                    "arguments": {
                        "item_id": f.item_id,
                        "counted_quantity": 5,
                        "occurred_on": "2026-04-09",
                        "dry_run": false
                    }
                }
            }),
        )
        .await,
    );
    assert_eq!(committed_count["counted"], true);
    assert_eq!(committed_count["matched"], false);
    assert_eq!(committed_count["variance"], "-1");
    assert_eq!(committed_count["on_hand"]["quantity"], "5");

    // Agreeing count via MCP omits journal_entry_id.
    let matched_count = parse_mcp_json(
        &mcp(
            &app,
            &post_key,
            json!({
                "jsonrpc": "2.0", "id": 9, "method": "tools/call",
                "params": {
                    "name": "count_inventory",
                    "arguments": {
                        "item_id": f.item_id,
                        "counted_quantity": 5,
                        "occurred_on": "2026-04-09",
                        "dry_run": false
                    }
                }
            }),
        )
        .await,
    );
    assert_eq!(matched_count["matched"], true);
    assert_eq!(matched_count["variance"], "0");
    assert!(matched_count.get("journal_entry_id").is_none());

    // 5. adjust_inventory defaults to dry_run, accepts unit_cost_minor and offset_account_id.
    let cutover = create_account(
        &app,
        &owner,
        f.company,
        json!({ "number": "3900", "name": "Cutover Equity", "account_type": "equity", "sub_type": "owners_equity" }),
    )
    .await;
    let preview_adj = parse_mcp_json(
        &mcp(
            &app,
            &post_key,
            json!({
                "jsonrpc": "2.0", "id": 10, "method": "tools/call",
                "params": {
                    "name": "adjust_inventory",
                    "arguments": {
                        "item_id": f.item_id,
                        "quantity_delta": 2,
                        "reason": "Found box",
                        "unit_cost_minor": 95_000,
                        "offset_account_id": cutover,
                        "occurred_on": "2026-04-10"
                    }
                }
            }),
        )
        .await,
    );
    assert_eq!(preview_adj["preview"], true);
    assert_eq!(preview_adj["value_cents"], 190_000);
    assert!(preview_adj.get("event_ids").is_none());
    // Still 5 in DB.
    let still_five = TestApp::ok(
        app.run(&owner, f.company, "inventory_item.get", json!({ "id": f.item_id }))
            .await,
    );
    assert_eq!(still_five["on_hand"]["quantity"], "5");

    let committed_adj = parse_mcp_json(
        &mcp(
            &app,
            &post_key,
            json!({
                "jsonrpc": "2.0", "id": 11, "method": "tools/call",
                "params": {
                    "name": "adjust_inventory",
                    "arguments": {
                        "item_id": f.item_id,
                        "quantity_delta": 2,
                        "reason": "Found box",
                        "unit_cost_minor": 95_000,
                        "offset_account_id": cutover,
                        "occurred_on": "2026-04-10",
                        "dry_run": false
                    }
                }
            }),
        )
        .await,
    );
    assert_eq!(committed_adj["adjusted"], true);
    assert_eq!(committed_adj["value_cents"], 190_000);
    assert_eq!(committed_adj["on_hand"]["quantity"], "7");

    // Foreign offset account and foreign job return not_found via MCP.
    let other_co = app.company(&owner).await;
    let their_acct = create_account(
        &app,
        &owner,
        other_co,
        json!({ "number": "6000", "name": "Other Exp", "account_type": "expense" }),
    )
    .await;
    let foreign_adj = parse_mcp_error(
        &mcp(
            &app,
            &post_key,
            json!({
                "jsonrpc": "2.0", "id": 12, "method": "tools/call",
                "params": {
                    "name": "adjust_inventory",
                    "arguments": {
                        "item_id": f.item_id,
                        "quantity_delta": -1,
                        "reason": "Damaged",
                        "offset_account_id": their_acct,
                        "dry_run": false
                    }
                }
            }),
        )
        .await,
    );
    assert_eq!(foreign_adj["code"], "not_found");

    let other_job_type = create_segment_type(&app, &owner, other_co, "job", "Job").await;
    let other_job = create_segment(&app, &owner, other_co, other_job_type, "X", "Theirs").await;
    let foreign_job = parse_mcp_error(
        &mcp(
            &app,
            &post_key,
            json!({
                "jsonrpc": "2.0", "id": 13, "method": "tools/call",
                "params": {
                    "name": "issue_to_job",
                    "arguments": {
                        "item_id": f.item_id,
                        "segment_id": other_job,
                        "quantity": 1,
                        "dry_run": false
                    }
                }
            }),
        )
        .await,
    );
    assert_eq!(foreign_job["code"], "not_found");

    // Non-job segment type refused via MCP.
    let dept_type = create_segment_type(&app, &owner, f.company, "department", "Department").await;
    let dept = create_segment(&app, &owner, f.company, dept_type, "D1", "Ops").await;
    let non_job = parse_mcp_error(
        &mcp(
            &app,
            &post_key,
            json!({
                "jsonrpc": "2.0", "id": 14, "method": "tools/call",
                "params": {
                    "name": "issue_to_job",
                    "arguments": {
                        "item_id": f.item_id,
                        "segment_id": dept,
                        "quantity": 1,
                        "dry_run": false
                    }
                }
            }),
        )
        .await,
    );
    assert_eq!(non_job["code"], "segment_not_job");
}

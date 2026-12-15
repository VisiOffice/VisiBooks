mod common;

use axum::body::Body;
use axum::http::Request;
use chrono::{TimeZone, Utc};
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::Row;
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::permissions::{Permission, Role};

async fn create_account(app: &TestApp, actor: &visibooks_server::Actor, company: Uuid, input: Value) -> Value {
    TestApp::ok(app.run(actor, company, "account.create", input).await)["account"].clone()
}

#[tokio::test]
async fn list_returns_company_accounts_ordered_by_number_and_enforces_rls() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let alice = app.person("Alice").await;
    let a = app.company(&alice).await;
    let b = app.company(&alice).await;

    // Create out of numeric order in company A, plus one in company B.
    let exp = create_account(
        &app,
        &alice,
        a,
        json!({ "name": "Software", "number": "6200", "account_type": "expense", "sub_type": "software" }),
    )
    .await;
    create_account(
        &app,
        &alice,
        a,
        json!({ "name": "Cash", "number": "1000", "account_type": "asset", "sub_type": "cash" }),
    )
    .await;
    create_account(
        &app,
        &alice,
        a,
        json!({ "name": "Revenue", "number": "4000", "account_type": "revenue", "sub_type": "income" }),
    )
    .await;
    create_account(
        &app,
        &alice,
        b,
        json!({ "name": "Other Cash", "number": "1000", "account_type": "asset" }),
    )
    .await;

    // Deactivate one to test active filtering.
    TestApp::ok(
        app.run(&alice, a, "account.deactivate", json!({ "id": exp["id"] }))
            .await,
    );

    let all_a = TestApp::ok(app.run(&alice, a, "account.list", empty()).await);
    let numbers: Vec<&str> = all_a["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["number"].as_str().unwrap())
        .collect();
    assert_eq!(numbers, vec!["1000", "4000", "6200"]);

    let active_only = TestApp::ok(app.run(&alice, a, "account.list", json!({ "active": true })).await);
    assert_eq!(active_only["accounts"].as_array().unwrap().len(), 2);

    let inactive_only = TestApp::ok(app.run(&alice, a, "account.list", json!({ "active": false })).await);
    assert_eq!(inactive_only["accounts"].as_array().unwrap().len(), 1);
    assert_eq!(inactive_only["accounts"][0]["number"], "6200");

    let assets_only = TestApp::ok(
        app.run(&alice, a, "account.list", json!({ "account_type": "asset" }))
            .await,
    );
    assert_eq!(assets_only["accounts"].as_array().unwrap().len(), 1);
    assert_eq!(assets_only["accounts"][0]["name"], "Cash");

    // Company B only sees its own account.
    let all_b = TestApp::ok(app.run(&alice, b, "account.list", empty()).await);
    assert_eq!(all_b["accounts"].as_array().unwrap().len(), 1);
    assert_eq!(all_b["accounts"][0]["name"], "Other Cash");

    // Unscoped query sees zero rows due to forced RLS.
    let mut tx = app.store.begin_unscoped().await.unwrap();
    let count: i64 = sqlx::query("SELECT count(*) AS n FROM accounts")
        .fetch_one(&mut *tx)
        .await
        .unwrap()
        .get("n");
    assert_eq!(count, 0);
}

#[tokio::test]
async fn create_defaults_normal_balance_allows_override_and_rejects_duplicate_number() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    // Ports Rails accounts_spec.rb: creates asset -> normal_balance = debit.
    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Cash", "number": "1000", "account_type": "asset", "sub_type": "cash" }),
    )
    .await;
    assert_eq!(cash["name"], "Cash");
    assert_eq!(cash["number"], "1000");
    assert_eq!(cash["account_type"], "asset");
    assert_eq!(cash["normal_balance"], "debit");
    assert_eq!(cash["active"], true);

    // Ports Rails accounts_spec.rb: auto-sets normal_balance from account_type.
    let rev = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Revenue", "number": "4000", "account_type": "revenue" }),
    )
    .await;
    assert_eq!(rev["normal_balance"], "credit");

    // Explicit overrides for contra asset (credit) and owner draws (debit).
    let accum = create_account(
        &app,
        &owner,
        c,
        json!({
            "name": "Accumulated Depreciation",
            "number": "1400",
            "account_type": "asset",
            "sub_type": "contra_asset",
            "normal_balance": "credit",
            "cash_flow_category": "investing"
        }),
    )
    .await;
    assert_eq!(accum["normal_balance"], "credit");
    assert_eq!(accum["cash_flow_category"], "investing");

    let draws = create_account(
        &app,
        &owner,
        c,
        json!({
            "name": "Owner Draw",
            "number": "3200",
            "account_type": "equity",
            "sub_type": "draws",
            "normal_balance": "debit"
        }),
    )
    .await;
    assert_eq!(draws["normal_balance"], "debit");

    // Ports Rails accounts_spec.rb: rejects duplicate account numbers per company.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "account.create",
                json!({ "name": "Duplicate", "number": "1000", "account_type": "asset" })
            )
            .await
        ),
        "duplicate_account_number"
    );

    // Blank name, blank number, or unknown field rejected as invalid_input.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "account.create",
                json!({ "name": "   ", "number": "1050", "account_type": "asset" })
            )
            .await
        ),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "account.create",
                json!({ "name": "Empty Num", "number": "  ", "account_type": "asset" })
            )
            .await
        ),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "account.create",
                json!({ "name": "Extra", "account_type": "asset", "unknown_field": true })
            )
            .await
        ),
        "invalid_input"
    );
}

#[tokio::test]
async fn create_auto_assigns_numbers_with_step_10_and_gap_fallback() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    // Non-numeric number must not break auto-numbering.
    create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Custom", "number": "1000-A", "account_type": "asset" }),
    )
    .await;

    let a1 = create_account(&app, &owner, c, json!({ "name": "Cash 1", "account_type": "asset" })).await;
    assert_eq!(a1["number"], "1010");

    let a2 = create_account(&app, &owner, c, json!({ "name": "Cash 2", "account_type": "asset" })).await;
    assert_eq!(a2["number"], "1020");

    let liab = create_account(&app, &owner, c, json!({ "name": "Loan", "account_type": "liability" })).await;
    assert_eq!(liab["number"], "2010");

    let eq = create_account(&app, &owner, c, json!({ "name": "Equity", "account_type": "equity" })).await;
    assert_eq!(eq["number"], "3010");

    let rev = create_account(&app, &owner, c, json!({ "name": "Sales", "account_type": "revenue" })).await;
    assert_eq!(rev["number"], "4010");

    let exp = create_account(&app, &owner, c, json!({ "name": "Rent", "account_type": "expense" })).await;
    assert_eq!(exp["number"], "5010");

    // Near ceiling: max+10 > 1999 falls back to first gap in 1001..=1999.
    create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Top Asset", "number": "1995", "account_type": "asset" }),
    )
    .await;
    let gap = create_account(&app, &owner, c, json!({ "name": "Gap Asset", "account_type": "asset" })).await;
    assert_eq!(gap["number"], "1001");
}

#[tokio::test]
async fn sub_type_validation_and_unique_accounts_payable_per_company() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c1 = app.company(&owner).await;
    let c2 = app.company(&owner).await;

    // Payroll is valid for both liability and expense, invalid for asset.
    create_account(
        &app,
        &owner,
        c1,
        json!({ "name": "Payroll Liabilities", "account_type": "liability", "sub_type": "payroll" }),
    )
    .await;
    create_account(
        &app,
        &owner,
        c1,
        json!({ "name": "Payroll Expense", "account_type": "expense", "sub_type": "payroll" }),
    )
    .await;
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "account.create",
                json!({ "name": "Bad Sub", "account_type": "asset", "sub_type": "payroll" })
            )
            .await
        ),
        "invalid_sub_type"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "account.create",
                json!({ "name": "Bad Sub 2", "account_type": "revenue", "sub_type": "cogs" })
            )
            .await
        ),
        "invalid_sub_type"
    );

    // At most one accounts_payable control account per company.
    create_account(
        &app,
        &owner,
        c1,
        json!({ "name": "Accounts Payable", "number": "2000", "account_type": "liability", "sub_type": "accounts_payable" }),
    )
    .await;
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "account.create",
                json!({ "name": "Second AP", "number": "2005", "account_type": "liability", "sub_type": "accounts_payable" })
            )
            .await
        ),
        "duplicate_accounts_payable"
    );

    // Another company can have its own accounts_payable account.
    create_account(
        &app,
        &owner,
        c2,
        json!({ "name": "Accounts Payable", "number": "2000", "account_type": "liability", "sub_type": "accounts_payable" }),
    )
    .await;
}

#[tokio::test]
async fn get_resolves_by_id_or_number_and_enforces_tenancy() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c1 = app.company(&owner).await;
    let c2 = app.company(&owner).await;

    let acct = create_account(
        &app,
        &owner,
        c1,
        json!({ "name": "Operating Bank", "number": "1010", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;

    let by_id = TestApp::ok(app.run(&owner, c1, "account.get", json!({ "id": acct["id"] })).await);
    assert_eq!(by_id["account"]["name"], "Operating Bank");

    let by_num = TestApp::ok(app.run(&owner, c1, "account.get", json!({ "number": "1010" })).await);
    assert_eq!(by_num["account"]["id"], acct["id"]);

    // Cross-company lookup returns not_found.
    assert_eq!(
        code(app.run(&owner, c2, "account.get", json!({ "id": acct["id"] })).await),
        "not_found"
    );
    assert_eq!(
        code(app.run(&owner, c2, "account.get", json!({ "number": "1010" })).await),
        "not_found"
    );

    // Neither or both id & number is invalid_input.
    assert_eq!(code(app.run(&owner, c1, "account.get", empty()).await), "invalid_input");
    assert_eq!(
        code(
            app.run(&owner, c1, "account.get", json!({ "id": acct["id"], "number": "1010" }))
                .await
        ),
        "invalid_input"
    );
}

#[tokio::test]
async fn update_patches_clears_nullables_recomputes_normal_balance_and_refuses_noop() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    let acct = create_account(
        &app,
        &owner,
        c,
        json!({
            "name": "Old Name",
            "number": "1000",
            "account_type": "asset",
            "sub_type": "cash",
            "cash_flow_category": "operating",
            "is_1099_reportable": false
        }),
    )
    .await;
    let id = acct["id"].as_str().unwrap();

    // Ports Rails accounts_spec.rb: updates an account name.
    let updated = TestApp::ok(
        app.run(&owner, c, "account.update", json!({ "id": id, "name": "New Name" }))
            .await,
    );
    assert_eq!(updated["account"]["name"], "New Name");
    assert_eq!(updated["account"]["sub_type"], "cash");
    assert_eq!(updated["account"]["cash_flow_category"], "operating");

    // No-op update is refused.
    assert_eq!(
        code(
            app.run(&owner, c, "account.update", json!({ "id": id, "name": "New Name" }))
                .await
        ),
        "no_change"
    );

    // Changing account_type with incompatible existing sub_type is refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "account.update",
                json!({ "id": id, "account_type": "liability" })
            )
            .await
        ),
        "invalid_sub_type"
    );

    // Changing account_type while clearing/updating sub_type recomputes normal_balance
    // automatically so account_type and normal_balance never silently disagree.
    let changed = TestApp::ok(
        app.run(
            &owner,
            c,
            "account.update",
            json!({
                "id": id,
                "account_type": "liability",
                "sub_type": "other_liability",
                "cash_flow_category": null,
                "is_1099_reportable": true
            }),
        )
        .await,
    );
    assert_eq!(changed["account"]["account_type"], "liability");
    assert_eq!(changed["account"]["normal_balance"], "credit");
    assert_eq!(changed["account"]["sub_type"], "other_liability");
    assert!(changed["account"]["cash_flow_category"].is_null());
    assert_eq!(changed["account"]["is_1099_reportable"], true);

    // Event log captured the update diff.
    let events = TestApp::ok(app.run(&owner, c, "event.list", json!({ "entity_id": id })).await);
    assert_eq!(events["events"][0]["kind"], "account.updated");
    assert_eq!(
        events["events"][0]["payload"]["changes"]["account_type"]["from"],
        "asset"
    );
    assert_eq!(
        events["events"][0]["payload"]["changes"]["account_type"]["to"],
        "liability"
    );
    assert_eq!(
        events["events"][0]["payload"]["changes"]["normal_balance"]["from"],
        "debit"
    );
    assert_eq!(
        events["events"][0]["payload"]["changes"]["normal_balance"]["to"],
        "credit"
    );
}

#[tokio::test]
async fn parent_child_hierarchy_prevents_cycles_and_delete_nullifies_children() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let other = app.company(&owner).await;

    let other_acct = create_account(
        &app,
        &owner,
        other,
        json!({ "name": "Foreign", "account_type": "asset" }),
    )
    .await;
    let parent = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Operating Expenses", "number": "6000", "account_type": "expense" }),
    )
    .await;
    let child = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Software", "number": "6100", "account_type": "expense", "parent_id": parent["id"] }),
    )
    .await;
    let grandchild = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Cloud Hosting", "number": "6110", "account_type": "expense", "parent_id": child["id"] }),
    )
    .await;

    // Cross-company parent refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "account.create",
                json!({ "name": "Bad Parent", "account_type": "asset", "parent_id": other_acct["id"] })
            )
            .await
        ),
        "parent_not_found"
    );

    // Self-parenting and indirect cycles refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "account.update",
                json!({ "id": parent["id"], "parent_id": parent["id"] })
            )
            .await
        ),
        "parent_cycle"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "account.update",
                json!({ "id": parent["id"], "parent_id": grandchild["id"] })
            )
            .await
        ),
        "parent_cycle"
    );

    // account.delete is Confirmed: direct run without token refused.
    assert_eq!(
        code(
            app.run(&owner, c, "account.delete", json!({ "id": parent["id"] }))
                .await
        ),
        "needs_confirmation"
    );

    // Preview reports unlinked_children without changing the database.
    let preview = TestApp::ok(
        app.preview(&owner, c, "account.delete", json!({ "id": parent["id"] }))
            .await,
    );
    assert_eq!(preview["preview"], true);
    assert_eq!(preview["unlinked_children"], 1);
    let still_child = TestApp::ok(app.run(&owner, c, "account.get", json!({ "id": child["id"] })).await);
    assert_eq!(still_child["account"]["parent_id"], parent["id"]);

    // Confirm deletes parent and nullifies child's parent_id while keeping grandchild linked to child.
    let deleted = TestApp::ok(
        app.confirm(&owner, c, "account.delete", json!({ "id": parent["id"] }))
            .await,
    );
    assert_eq!(deleted["unlinked_children"], 1);
    assert_eq!(
        code(app.run(&owner, c, "account.get", json!({ "id": parent["id"] })).await),
        "not_found"
    );
    let child_after = TestApp::ok(app.run(&owner, c, "account.get", json!({ "id": child["id"] })).await);
    assert!(child_after["account"]["parent_id"].is_null());
    let grandchild_after = TestApp::ok(
        app.run(&owner, c, "account.get", json!({ "id": grandchild["id"] }))
            .await,
    );
    assert_eq!(grandchild_after["account"]["parent_id"], child["id"]);
}

#[tokio::test]
async fn intercompany_tag_rules() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let alice = app.person("Alice").await;
    let bob = app.person("Bob").await;
    let co_a = app.company(&alice).await;
    let co_b = app.company(&alice).await;
    let co_bob = app.company(&bob).await;

    // Faces owner is valid.
    let owner_due = create_account(
        &app,
        &alice,
        co_a,
        json!({ "name": "Due to Owner", "number": "2400", "account_type": "liability", "faces_owner": true }),
    )
    .await;
    assert_eq!(owner_due["faces_owner"], true);
    assert!(owner_due["counterparty_company_id"].is_null());

    // Faces another accessible company is valid.
    let ic = create_account(
        &app,
        &alice,
        co_a,
        json!({
            "name": "Due from Co B",
            "number": "1500",
            "account_type": "asset",
            "counterparty_company_id": co_b
        }),
    )
    .await;
    assert_eq!(ic["counterparty_company_id"], co_b.to_string());
    assert_eq!(ic["faces_owner"], false);

    // Cannot face both owner and another company.
    assert_eq!(
        code(
            app.run(
                &alice,
                co_a,
                "account.create",
                json!({
                    "name": "Both",
                    "account_type": "asset",
                    "faces_owner": true,
                    "counterparty_company_id": co_b
                })
            )
            .await
        ),
        "intercompany_conflict"
    );

    // Cannot face its own company.
    assert_eq!(
        code(
            app.run(
                &alice,
                co_a,
                "account.create",
                json!({
                    "name": "Self",
                    "account_type": "asset",
                    "counterparty_company_id": co_a
                })
            )
            .await
        ),
        "intercompany_self"
    );

    // Cannot reference a company the caller cannot access.
    assert_eq!(
        code(
            app.run(
                &alice,
                co_a,
                "account.create",
                json!({
                    "name": "Stranger Co",
                    "account_type": "asset",
                    "counterparty_company_id": co_bob
                })
            )
            .await
        ),
        "counterparty_not_found"
    );

    // Switching from faces_owner to counterparty_company_id in one update works.
    let switched = TestApp::ok(
        app.run(
            &alice,
            co_a,
            "account.update",
            json!({
                "id": owner_due["id"],
                "faces_owner": false,
                "counterparty_company_id": co_b
            }),
        )
        .await,
    );
    assert_eq!(switched["account"]["faces_owner"], false);
    assert_eq!(switched["account"]["counterparty_company_id"], co_b.to_string());
}

#[tokio::test]
async fn deactivate_and_reactivate_lifecycle_uses_clock_and_refuses_noops() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    let t1 = Utc.with_ymd_and_hms(2026, 2, 1, 9, 0, 0).unwrap();
    let t2 = Utc.with_ymd_and_hms(2026, 2, 2, 10, 0, 0).unwrap();
    let t3 = Utc.with_ymd_and_hms(2026, 2, 3, 11, 0, 0).unwrap();

    app.set_now(t1);
    let acct = create_account(&app, &owner, c, json!({ "name": "Temp", "account_type": "expense" })).await;
    let id = acct["id"].as_str().unwrap();

    // Reactivating an already-active account is a no-op.
    assert_eq!(
        code(app.run(&owner, c, "account.reactivate", json!({ "id": id })).await),
        "no_change"
    );

    app.set_now(t2);
    let deact = TestApp::ok(app.run(&owner, c, "account.deactivate", json!({ "id": id })).await);
    assert_eq!(deact["account"]["active"], false);
    assert_eq!(deact["account"]["updated_at"], json!(t2));

    // Deactivating again is a no-op.
    assert_eq!(
        code(app.run(&owner, c, "account.deactivate", json!({ "id": id })).await),
        "no_change"
    );

    app.set_now(t3);
    let react = TestApp::ok(app.run(&owner, c, "account.reactivate", json!({ "id": id })).await);
    assert_eq!(react["account"]["active"], true);
    assert_eq!(react["account"]["updated_at"], json!(t3));

    let events = TestApp::ok(app.run(&owner, c, "event.list", json!({ "entity_id": id })).await);
    let kinds: Vec<&str> = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        vec!["account.reactivated", "account.deactivated", "account.created"]
    );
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
async fn permissions_and_agent_mcp_boundaries() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let viewer = app.person("Viewer").await;
    let accountant = app.person("Accountant").await;
    let c = app.company(&owner).await;
    app.grant(c, &viewer, Role::Viewer).await;
    app.grant(c, &accountant, Role::Accountant).await;

    // Accountant (bookkeeper+) can create, update, deactivate, reactivate, delete.
    let acct = create_account(
        &app,
        &accountant,
        c,
        json!({ "name": "Bank", "number": "1010", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;

    // Viewer can read, cannot write.
    TestApp::ok(app.run(&viewer, c, "account.list", empty()).await);
    TestApp::ok(app.run(&viewer, c, "account.get", json!({ "number": "1010" })).await);
    assert_eq!(
        code(
            app.run(
                &viewer,
                c,
                "account.create",
                json!({ "name": "Nope", "account_type": "asset" })
            )
            .await
        ),
        "forbidden"
    );
    assert_eq!(
        code(
            app.run(
                &viewer,
                c,
                "account.update",
                json!({ "id": acct["id"], "name": "Nope" })
            )
            .await
        ),
        "forbidden"
    );
    assert_eq!(
        code(
            app.run(&viewer, c, "account.deactivate", json!({ "id": acct["id"] }))
                .await
        ),
        "forbidden"
    );

    // Agent with Read + Post can read via MCP, cannot run person-only CoA writes.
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
    assert!(names.contains(&"account_list"));
    assert!(names.contains(&"account_get"));
    assert!(!names.contains(&"account_create"));
    assert!(!names.contains(&"account_delete"));

    let call = mcp(
        &app,
        &key,
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": { "name": "account_get", "arguments": { "number": "1010" } } }),
    )
    .await;
    assert_eq!(call["result"]["structuredContent"]["account"]["name"], "Bank");

    assert_eq!(
        code(
            app.run(
                &agent,
                c,
                "account.create",
                json!({ "name": "Agent Acct", "account_type": "asset" })
            )
            .await
        ),
        "person_only"
    );
}

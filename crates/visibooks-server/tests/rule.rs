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
use visibooks_domain::permissions::{Permission, Role};
use visibooks_server::Actor;
use visibooks_store::bank_transactions::{self, NewImportedTransaction};

async fn create_account(app: &TestApp, actor: &Actor, company: Uuid, input: Value) -> Uuid {
    let v = TestApp::ok(app.run(actor, company, "account.create", input).await);
    Uuid::parse_str(v["account"]["id"].as_str().unwrap()).unwrap()
}

async fn setup_csv_feed(app: &TestApp, owner: &Actor, company: Uuid, gl_account: Uuid, name: &str) -> (Uuid, Uuid) {
    let created = TestApp::ok(
        app.run(
            owner,
            company,
            "connection.create",
            json!({
                "provider": "csv",
                "name": name,
                "account_ids": [gl_account]
            }),
        )
        .await,
    );
    let conn_id = Uuid::parse_str(created["connection"]["id"].as_str().unwrap()).unwrap();
    let feed_id = Uuid::parse_str(
        created["connection"]["feed_accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|fa| fa["account_id"] == gl_account.to_string())
            .unwrap()["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    (conn_id, feed_id)
}

#[allow(clippy::too_many_arguments)]
async fn insert_txn(
    app: &TestApp,
    company: Uuid,
    conn_id: Uuid,
    feed_id: Uuid,
    external_id: &str,
    posted_on: &str,
    amount_cents: i64,
    description: Option<&str>,
    at: chrono::DateTime<Utc>,
) -> Uuid {
    let mut tx = app.store.begin(company).await.unwrap();
    let outcome = bank_transactions::insert_imported(
        &mut tx,
        company,
        &NewImportedTransaction {
            connection_id: conn_id,
            feed_account_id: feed_id,
            external_id,
            posted_on: NaiveDate::parse_from_str(posted_on, "%Y-%m-%d").unwrap(),
            description,
            amount: Cents(amount_cents),
            currency: "USD",
            raw_payload: &json!({ "source_id": external_id }),
            memo: None,
            contact_id: None,
            batch_ref: None,
        },
        at,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    outcome.into_transaction().id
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

fn parse_tool_result(res: &Value) -> Value {
    assert_ne!(res["result"]["isError"], true, "expected MCP tool success, got: {res}");
    let text = res["result"]["content"][0]["text"]
        .as_str()
        .expect("result content text");
    serde_json::from_str(text).expect("tool result JSON")
}

fn parse_tool_error(res: &Value) -> Value {
    assert_eq!(res["result"]["isError"], true, "expected MCP tool error, got: {res}");
    let text = res["result"]["content"][0]["text"]
        .as_str()
        .expect("error content text");
    serde_json::from_str(text).expect("tool error JSON")
}

#[tokio::test]
async fn rule_crud_versioning_immutability_and_deactivate() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    let software = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "5010", "name": "Software", "account_type": "expense" }),
    )
    .await;
    let hosting = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "5020", "name": "Hosting", "account_type": "expense" }),
    )
    .await;
    let vendor = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                c,
                "contact.create",
                json!({ "name": "Cloud Vendor", "contact_type": "vendor" }),
            )
            .await,
        )["contact"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();

    // Create rule -> v1 captured with books_api source.
    let created = TestApp::ok(
        app.run(
            &owner,
            c,
            "rule.create",
            json!({
                "name": "AWS software",
                "description_pattern": "AWS",
                "rule_action": "categorize",
                "category_account_id": software,
                "contact_id": vendor,
                "auto_apply": true
            }),
        )
        .await,
    );
    let rule_id = Uuid::parse_str(created["rule"]["id"].as_str().unwrap()).unwrap();
    let v1_id = Uuid::parse_str(created["version"]["id"].as_str().unwrap()).unwrap();
    let v1_sha = created["version"]["definition_sha256"].as_str().unwrap().to_owned();
    assert_eq!(created["rule"]["rule_version"], 1);
    assert_eq!(created["rule"]["active"], true);
    assert_eq!(created["rule"]["auto_apply"], true);
    assert_eq!(created["rule"]["applied_count"], 0);
    assert_eq!(created["version"]["source"], "books_api");
    assert_eq!(created["version"]["version_number"], 1);
    assert_eq!(v1_sha.len(), 64);

    // Identical update -> no_change (does not create a version).
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "rule.update",
                json!({ "id": rule_id, "name": "AWS software" })
            )
            .await
        ),
        "no_change"
    );

    // Changing name -> v2 with new digest.
    let updated_v2 = TestApp::ok(
        app.run(
            &owner,
            c,
            "rule.update",
            json!({ "id": rule_id, "name": "AWS hosting", "category_account_id": hosting }),
        )
        .await,
    );
    assert_eq!(updated_v2["version_created"], true);
    assert_eq!(updated_v2["version"]["version_number"], 2);
    assert_eq!(updated_v2["rule"]["rule_version"], 2);
    assert_ne!(updated_v2["version"]["definition_sha256"], v1_sha);

    // Reverting back to v1 definition -> content-addressed reuse of v1 (version_created: false).
    let reverted = TestApp::ok(
        app.run(
            &owner,
            c,
            "rule.update",
            json!({ "id": rule_id, "name": "AWS software", "category_account_id": software }),
        )
        .await,
    );
    assert_eq!(reverted["version_created"], false);
    assert_eq!(reverted["version"]["id"], v1_id.to_string());
    assert_eq!(reverted["version"]["version_number"], 1);
    assert_eq!(reverted["rule"]["rule_version"], 1);

    // Deactivate sets active=false, auto_apply=false and captures a new version.
    let deactivated = TestApp::ok(app.run(&owner, c, "rule.deactivate", json!({ "id": rule_id })).await);
    assert_eq!(deactivated["rule"]["active"], false);
    assert_eq!(deactivated["rule"]["auto_apply"], false);
    assert_eq!(deactivated["version"]["version_number"], 3);

    // Deactivating again -> no_change.
    assert_eq!(
        code(app.run(&owner, c, "rule.deactivate", json!({ "id": rule_id })).await),
        "no_change"
    );

    // rule.get returns rule and all 3 immutable versions newest-first.
    let fetched = TestApp::ok(app.run(&owner, c, "rule.get", json!({ "id": rule_id })).await);
    let versions = fetched["versions"].as_array().unwrap();
    assert_eq!(versions.len(), 3);
    assert_eq!(versions[0]["version_number"], 3);
    assert_eq!(versions[1]["version_number"], 2);
    assert_eq!(versions[2]["version_number"], 1);

    // DB triggers enforce immutability of rule_versions and no-delete on categorization_rules.
    let mut tx = app.store.begin(c).await.unwrap();
    let upd_ver = sqlx::query("UPDATE rule_versions SET source = 'tampered' WHERE id = $1")
        .bind(v1_id)
        .execute(&mut *tx)
        .await;
    assert!(upd_ver.is_err(), "rule_versions UPDATE must be rejected by trigger");
    tx.rollback().await.unwrap();

    let mut tx = app.store.begin(c).await.unwrap();
    let del_rule = sqlx::query("DELETE FROM categorization_rules WHERE id = $1")
        .bind(rule_id)
        .execute(&mut *tx)
        .await;
    assert!(
        del_rule.is_err(),
        "categorization_rules DELETE must be rejected by trigger"
    );
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn rule_validation_permissions_and_rls_isolation() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let viewer = app.person("Viewer").await;
    let c1 = app.company(&owner).await;
    let c2 = app.company(&owner).await;
    app.grant(c1, &viewer, Role::Viewer).await;
    let (agent, _key) = app
        .agent(c1, &owner, &[Permission::Read, Permission::Prepare, Permission::Post])
        .await;

    let expense = create_account(
        &app,
        &owner,
        c1,
        json!({ "number": "5010", "name": "Supplies", "account_type": "expense" }),
    )
    .await;

    // Validation checks
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "rule.create",
                json!({ "name": "Missing acct", "description_pattern": "FOO", "rule_action": "categorize" })
            )
            .await
        ),
        "category_account_required"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "rule.create",
                json!({
                    "name": "Ignore with acct",
                    "description_pattern": "FOO",
                    "rule_action": "ignore",
                    "category_account_id": expense
                })
            )
            .await
        ),
        "category_account_not_allowed"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "rule.create",
                json!({
                    "name": "Bad assign",
                    "description_pattern": "FOO",
                    "rule_action": "assign"
                })
            )
            .await
        ),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "rule.create",
                json!({
                    "name": "Equals missing value",
                    "description_pattern": "FOO",
                    "rule_action": "ignore",
                    "amount_match": "equals"
                })
            )
            .await
        ),
        "amount_value_required"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "rule.create",
                json!({
                    "name": "Between missing bounds",
                    "description_pattern": "FOO",
                    "rule_action": "ignore",
                    "amount_match": "between"
                })
            )
            .await
        ),
        "amount_bound_required"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "rule.create",
                json!({
                    "name": "Between inverted",
                    "description_pattern": "FOO",
                    "rule_action": "ignore",
                    "amount_match": "between",
                    "amount_value_cents": 5000,
                    "amount_max_cents": 1000
                })
            )
            .await
        ),
        "amount_range_inverted"
    );

    let created = TestApp::ok(
        app.run(
            &owner,
            c1,
            "rule.create",
            json!({
                "name": "Ignore fees",
                "description_pattern": "FEE",
                "rule_action": "ignore"
            }),
        )
        .await,
    );
    let rule_id = Uuid::parse_str(created["rule"]["id"].as_str().unwrap()).unwrap();

    // Viewer can read & preview, cannot write.
    TestApp::ok(app.run(&viewer, c1, "rule.list", empty()).await);
    TestApp::ok(app.run(&viewer, c1, "rule.get", json!({ "id": rule_id })).await);
    TestApp::ok(app.run(&viewer, c1, "rule.preview", json!({ "id": rule_id })).await);
    assert_eq!(
        code(
            app.run(
                &viewer,
                c1,
                "rule.create",
                json!({ "name": "Nope", "description_pattern": "X", "rule_action": "ignore" })
            )
            .await
        ),
        "forbidden"
    );
    assert_eq!(
        code(app.run(&viewer, c1, "rule.deactivate", json!({ "id": rule_id })).await),
        "forbidden"
    );

    // Agent can read & preview, cannot directly create/update/deactivate/apply (person_only).
    TestApp::ok(app.run(&agent, c1, "rule.list", empty()).await);
    TestApp::ok(app.run(&agent, c1, "rule.get", json!({ "id": rule_id })).await);
    TestApp::ok(app.run(&agent, c1, "rule.preview", json!({ "id": rule_id })).await);
    assert_eq!(
        code(
            app.run(
                &agent,
                c1,
                "rule.create",
                json!({ "name": "Agent rule", "description_pattern": "X", "rule_action": "ignore" })
            )
            .await
        ),
        "person_only"
    );
    assert_eq!(
        code(app.run(&agent, c1, "rule.deactivate", json!({ "id": rule_id })).await),
        "person_only"
    );
    assert_eq!(
        code(app.run(&agent, c1, "rule.apply", json!({ "id": rule_id })).await),
        "person_only"
    );

    // RLS isolation: c2 cannot see c1's rule.
    let c2_list = TestApp::ok(app.run(&owner, c2, "rule.list", empty()).await);
    assert_eq!(c2_list["rules"].as_array().unwrap().len(), 0);
    assert_eq!(
        code(app.run(&owner, c2, "rule.get", json!({ "id": rule_id })).await),
        "not_found"
    );
}

#[tokio::test]
async fn rule_preview_caps_at_50_newest_and_matches_filters() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let now = Utc.with_ymd_and_hms(2026, 3, 1, 12, 0, 0).unwrap();

    let bank1 = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let bank2 = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1020", "name": "Savings", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let (conn1, feed1) = setup_csv_feed(&app, &owner, c, bank1, "Checking CSV").await;
    let (conn2, feed2) = setup_csv_feed(&app, &owner, c, bank2, "Savings CSV").await;

    // Insert 55 matching rows on feed1 across different dates, plus non-matching rows.
    for i in 0..55i64 {
        let date = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap() + chrono::Duration::days(i);
        let date_str = date.format("%Y-%m-%d").to_string();
        insert_txn(
            &app,
            c,
            conn1,
            feed1,
            &format!("coffee-{i}"),
            &date_str,
            -500,
            Some(&format!("Blue Bottle Coffee 100% #{i}")),
            now,
        )
        .await;
    }
    // Non-matching feed2 row
    insert_txn(
        &app,
        c,
        conn2,
        feed2,
        "other-feed",
        "2026-03-01",
        -500,
        Some("Blue Bottle Coffee 100% other"),
        now,
    )
    .await;
    // Non-matching amount row
    insert_txn(
        &app,
        c,
        conn1,
        feed1,
        "other-amt",
        "2026-03-01",
        -9999,
        Some("Blue Bottle Coffee 100% big"),
        now,
    )
    .await;
    // Row without literal '%' to verify LIKE wildcard escaping
    insert_txn(
        &app,
        c,
        conn1,
        feed1,
        "no-percent",
        "2026-03-01",
        -500,
        Some("Blue Bottle Coffee 100X"),
        now,
    )
    .await;

    let created = TestApp::ok(
        app.run(
            &owner,
            c,
            "rule.create",
            json!({
                "name": "Coffee exact",
                "description_pattern": "coffee 100%",
                "rule_action": "ignore",
                "feed_account_id": feed1,
                "amount_match": "equals",
                "amount_value_cents": 500
            }),
        )
        .await,
    );
    let rule_id = Uuid::parse_str(created["rule"]["id"].as_str().unwrap()).unwrap();

    let preview = TestApp::ok(app.run(&owner, c, "rule.preview", json!({ "id": rule_id })).await);
    assert_eq!(preview["count"], 55);
    let txns = preview["transactions"].as_array().unwrap();
    assert_eq!(txns.len(), 50);
    // Newest first: day 54 (2026-02-24) comes before day 5 (2026-01-06).
    assert_eq!(txns[0]["posted_on"], "2026-02-24");
    assert_eq!(txns[49]["posted_on"], "2026-01-06");
}

#[tokio::test]
async fn rule_apply_ignore_writes_versioned_lineage_and_respects_exclude_ids() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let now = Utc.with_ymd_and_hms(2026, 3, 1, 12, 0, 0).unwrap();

    let bank = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let (conn, feed) = setup_csv_feed(&app, &owner, c, bank, "Checking CSV").await;

    let t_old = insert_txn(
        &app,
        c,
        conn,
        feed,
        "noise-1",
        "2026-02-01",
        -1500,
        Some("PENDING HOLD TEST"),
        now,
    )
    .await;
    let t_new = insert_txn(
        &app,
        c,
        conn,
        feed,
        "noise-2",
        "2026-02-15",
        -2500,
        Some("pending hold test 2"),
        now,
    )
    .await;
    let t_excluded = insert_txn(
        &app,
        c,
        conn,
        feed,
        "noise-held",
        "2026-02-10",
        -2000,
        Some("PENDING HOLD TRANSFER"),
        now,
    )
    .await;

    let created = TestApp::ok(
        app.run(
            &owner,
            c,
            "rule.create",
            json!({
                "name": "Ignore holds",
                "description_pattern": "pending hold",
                "rule_action": "ignore",
                "amount_match": "between",
                "amount_value_cents": 1000,
                "amount_max_cents": 3000,
                "auto_apply": true
            }),
        )
        .await,
    );
    let rule_id = Uuid::parse_str(created["rule"]["id"].as_str().unwrap()).unwrap();
    let v1_id = Uuid::parse_str(created["version"]["id"].as_str().unwrap()).unwrap();
    let v1_sha = created["version"]["definition_sha256"].as_str().unwrap().to_owned();

    // Apply while excluding t_excluded (simulating transfer-held row skip from post_import_processor_spec).
    let applied = TestApp::ok(
        app.run(
            &owner,
            c,
            "rule.apply",
            json!({ "id": rule_id, "exclude_ids": [t_excluded] }),
        )
        .await,
    );
    let successes: Vec<String> = applied["successes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect();
    // Oldest-first order.
    assert_eq!(successes, vec![t_old.to_string(), t_new.to_string()]);
    assert_eq!(applied["failures"].as_array().unwrap().len(), 0);
    assert_eq!(applied["rule"]["applied_count"], 2);
    // Applying did NOT create a new version.
    assert_eq!(applied["rule"]["rule_version"], 1);
    assert_eq!(applied["version"]["id"], v1_id.to_string());

    // Excluded row remained pending; matched rows are ignored.
    let excl_get = TestApp::ok(
        app.run(&owner, c, "bank_transaction.get", json!({ "id": t_excluded }))
            .await,
    );
    assert_eq!(excl_get["transaction"]["status"], "pending");

    // Edit rule to v2 AFTER apply to verify historical lineage still points at v1 snapshot!
    let updated = TestApp::ok(
        app.run(
            &owner,
            c,
            "rule.update",
            json!({ "id": rule_id, "name": "Ignore holds renamed" }),
        )
        .await,
    );
    assert_eq!(updated["version"]["version_number"], 2);

    // Lineage for t_old shows v1 with exact digest and original v1 snapshot.
    let lineage = TestApp::ok(
        app.run(&owner, c, "ledger.lineage", json!({ "bank_transaction_id": t_old }))
            .await,
    );
    assert_eq!(lineage["rule"]["status"], "known");
    let rule_records = lineage["rule"]["records"].as_array().unwrap();
    assert_eq!(rule_records.len(), 1);
    assert_eq!(rule_records[0]["relationship"], "ignored_by_rule");
    assert_eq!(rule_records[0]["version"], 1);
    assert_eq!(rule_records[0]["definition_sha256"], v1_sha);
    assert_eq!(rule_records[0]["version_record"]["id"], v1_id.to_string());
    assert_eq!(rule_records[0]["snapshot"]["name"], "Ignore holds");
    assert!(
        !lineage["missing"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "rule.version")
    );

    // Re-running apply with same exclusion -> 0 matches -> no_change.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "rule.apply",
                json!({ "id": rule_id, "exclude_ids": [t_excluded] }),
            )
            .await
        ),
        "no_change"
    );
}

#[tokio::test]
async fn rule_apply_categorize_posts_through_categorize_row_and_lineage_resolves_rule_version() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;
    let now = Utc.with_ymd_and_hms(2026, 9, 10, 12, 0, 0).unwrap();

    let bank = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let software = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "5010", "name": "Software", "account_type": "expense" }),
    )
    .await;
    let hosting = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "5020", "name": "Hosting", "account_type": "expense" }),
    )
    .await;
    let (conn, feed) = setup_csv_feed(&app, &owner, c, bank, "Checking CSV").await;
    let txn_id = insert_txn(
        &app,
        c,
        conn,
        feed,
        "aws-sep",
        "2026-09-10",
        -12_500,
        Some("AWS monthly charge"),
        now,
    )
    .await;

    // Create v1, update to v2 (matching rule_versioning_spec.rb).
    let created = TestApp::ok(
        app.run(
            &owner,
            c,
            "rule.create",
            json!({
                "name": "AWS software",
                "description_pattern": "AWS",
                "rule_action": "categorize",
                "category_account_id": software,
                "auto_apply": true
            }),
        )
        .await,
    );
    let rule_id = Uuid::parse_str(created["rule"]["id"].as_str().unwrap()).unwrap();
    let v2 = TestApp::ok(
        app.run(
            &owner,
            c,
            "rule.update",
            json!({ "id": rule_id, "name": "AWS hosting" }),
        )
        .await,
    );
    let v2_sha = v2["version"]["definition_sha256"].as_str().unwrap().to_owned();
    assert_eq!(v2["version"]["version_number"], 2);

    // rule.apply posts through #51's categorize_row, with lineage naming v2.
    let applied = TestApp::ok(app.run(&owner, c, "rule.apply", json!({ "id": rule_id })).await);
    assert_eq!(applied["successes"], json!([txn_id]));
    assert_eq!(applied["failures"], json!([]));
    let txn = TestApp::ok(
        app.run(&owner, c, "bank_transaction.get", json!({ "id": txn_id }))
            .await,
    );
    assert_eq!(txn["transaction"]["status"], "categorized");
    assert_eq!(
        code(app.run(&owner, c, "rule.apply", json!({ "id": rule_id })).await),
        "no_change"
    );

    // Update rule to v3 with different category account.
    let v3 = TestApp::ok(
        app.run(
            &owner,
            c,
            "rule.update",
            json!({ "id": rule_id, "category_account_id": hosting }),
        )
        .await,
    );
    assert_eq!(v3["version"]["version_number"], 3);

    // Lineage on the bank transaction resolves v2 with software account.
    let lineage = TestApp::ok(
        app.run(&owner, c, "ledger.lineage", json!({ "bank_transaction_id": txn_id }))
            .await,
    );
    let rule_rec = &lineage["rule"]["records"].as_array().unwrap()[0];
    assert_eq!(rule_rec["version"], 2);
    assert_eq!(rule_rec["definition_sha256"], v2_sha);
    assert_eq!(rule_rec["snapshot"]["category_account_id"], software.to_string());
    assert!(
        !lineage["missing"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "rule.version")
    );
}

#[tokio::test]
async fn agent_propose_automation_via_mcp_and_approval_flow() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let now = Utc.with_ymd_and_hms(2026, 2, 20, 12, 0, 0).unwrap();

    let (_, read_key) = app.agent(c, &owner, &[Permission::Read]).await;
    let (_, prep_key) = app.agent(c, &owner, &[Permission::Read, Permission::Prepare]).await;

    // MCP tools/list exposes propose_automation to prepare-scoped agents only.
    let read_tools = mcp(
        &app,
        &read_key,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
    )
    .await;
    assert!(
        !read_tools["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "propose_automation")
    );
    let prep_tools = mcp(
        &app,
        &prep_key,
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
    )
    .await;
    assert!(
        prep_tools["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "propose_automation")
    );

    let card = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "2010", "name": "Card", "account_type": "liability", "sub_type": "credit_card" }),
    )
    .await;
    let expense = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "5010", "name": "Supplies", "account_type": "expense" }),
    )
    .await;
    let (conn, card_feed) = setup_csv_feed(&app, &owner, c, card, "Card CSV").await;

    insert_txn(
        &app,
        c,
        conn,
        card_feed,
        "st-1",
        "2026-02-18",
        -4200,
        Some("STAPLES STORE 104"),
        now,
    )
    .await;
    insert_txn(
        &app,
        c,
        conn,
        card_feed,
        "st-2",
        "2026-02-19",
        -1850,
        Some("STAPLES ONLINE"),
        now,
    )
    .await;

    // Rejects unknown account, invalid assign action, and short name/pattern.
    let bad_acct = parse_tool_error(
        &mcp(
            &app,
            &prep_key,
            json!({
                "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": {
                    "name": "propose_automation",
                    "arguments": {
                        "name": "Staples is office supplies",
                        "description_pattern": "STAPLES",
                        "automation_action": "categorize",
                        "category_account_number": "9999",
                        "rationale": "Confirmed Staples office supplies charges."
                    }
                }
            }),
        )
        .await,
    );
    assert_eq!(bad_acct["code"], "account_not_found");

    let bad_assign = parse_tool_error(
        &mcp(
            &app,
            &prep_key,
            json!({
                "jsonrpc": "2.0", "id": 4, "method": "tools/call",
                "params": {
                    "name": "propose_automation",
                    "arguments": {
                        "name": "Assign nope",
                        "description_pattern": "STAPLES",
                        "automation_action": "assign",
                        "rationale": "Company ledgers do not support assign."
                    }
                }
            }),
        )
        .await,
    );
    assert_eq!(bad_assign["code"], "invalid_rule_action");

    // Valid propose_automation via MCP (using Rails param names + entity ignored).
    let queued = parse_tool_result(
        &mcp(
            &app,
            &prep_key,
            json!({
                "jsonrpc": "2.0", "id": 5, "method": "tools/call",
                "params": {
                    "name": "propose_automation",
                    "arguments": {
                        "entity": "ignored-legacy",
                        "name": "Staples is office supplies",
                        "description_pattern": "STAPLES",
                        "automation_action": "categorize",
                        "category_account_number": "5010",
                        "amount_match": "any",
                        "rationale": "The last three Staples charges were confirmed as office supplies; make that repeated decision deterministic."
                    }
                }
            }),
        )
        .await,
    );
    assert_eq!(queued["matching_count"], 2);
    assert_eq!(queued["proposal"]["kind"], "automation");
    assert_eq!(queued["proposal"]["status"], "pending");
    assert_eq!(queued["proposal"]["preview"]["action"], "Categorize to 5010 Supplies");
    assert_eq!(
        queued["proposal"]["preview"]["sample_transactions"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let proposal_id = Uuid::parse_str(queued["proposal"]["id"].as_str().unwrap()).unwrap();

    // Rule is NOT live before person approval.
    let rules_before = TestApp::ok(app.run(&owner, c, "rule.list", empty()).await);
    assert_eq!(rules_before["rules"].as_array().unwrap().len(), 0);

    // Owner approves proposal -> exact rule is created active + auto_apply, version 1 source agent_approval.
    let approved = TestApp::ok(
        app.run(&owner, c, "proposal.approve", json!({ "id": proposal_id }))
            .await,
    );
    assert_eq!(approved["proposal"]["status"], "approved");
    let rule_id = Uuid::parse_str(approved["proposal"]["result"]["automation_id"].as_str().unwrap()).unwrap();
    let decision_id = approved["proposal"]["result"]["mutation_decision_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let fetched = TestApp::ok(app.run(&owner, c, "rule.get", json!({ "id": rule_id })).await);
    assert_eq!(fetched["rule"]["name"], "Staples is office supplies");
    assert_eq!(fetched["rule"]["description_pattern"], "STAPLES");
    assert_eq!(fetched["rule"]["category_account_id"], expense.to_string());
    assert_eq!(fetched["rule"]["active"], true);
    assert_eq!(fetched["rule"]["auto_apply"], true);

    let v1 = &fetched["versions"].as_array().unwrap()[0];
    assert_eq!(v1["version_number"], 1);
    assert_eq!(v1["source"], "agent_approval");
    assert_eq!(v1["evidence"]["proposal_id"], proposal_id.to_string());
    assert_eq!(v1["evidence"]["mutation_decision_id"], decision_id);

    // Proposing an equivalent automation now fails with automation_exists.
    let dup = parse_tool_error(
        &mcp(
            &app,
            &prep_key,
            json!({
                "jsonrpc": "2.0", "id": 6, "method": "tools/call",
                "params": {
                    "name": "propose_automation",
                    "arguments": {
                        "name": "Duplicate Staples rule",
                        "description_pattern": "staples",
                        "automation_action": "categorize",
                        "category_account_number": "5010",
                        "amount_match": "any",
                        "rationale": "Attempting to propose a duplicate automation for the same pattern."
                    }
                }
            }),
        )
        .await,
    );
    assert_eq!(dup["code"], "automation_exists");

    // Stale-duplicate check on approval: queue an ignore automation, create an equivalent
    // rule directly before approval, then verify proposal.approve fails cleanly with automation_exists.
    let ign_prop = parse_tool_result(
        &mcp(
            &app,
            &prep_key,
            json!({
                "jsonrpc": "2.0", "id": 7, "method": "tools/call",
                "params": {
                    "name": "propose_automation",
                    "arguments": {
                        "name": "Ignore pending holds",
                        "description_pattern": "HOLD FEE",
                        "automation_action": "ignore",
                        "amount_match": "equals",
                        "amount_value_minor": 100,
                        "rationale": "All $1.00 hold fee rows are temporary authorization holds."
                    }
                }
            }),
        )
        .await,
    );
    assert_eq!(
        ign_prop["proposal"]["preview"]["action"],
        "Ignore matching transactions"
    );
    let ign_prop_id = Uuid::parse_str(ign_prop["proposal"]["id"].as_str().unwrap()).unwrap();

    TestApp::ok(
        app.run(
            &owner,
            c,
            "rule.create",
            json!({
                "name": "Manual hold fee ignore",
                "description_pattern": "hold fee",
                "rule_action": "ignore",
                "amount_match": "equals",
                "amount_value_cents": 100
            }),
        )
        .await,
    );

    let failed_approve = TestApp::ok(
        app.run(&owner, c, "proposal.approve", json!({ "id": ign_prop_id }))
            .await,
    );
    assert_eq!(failed_approve["proposal"]["status"], "failed");
    assert_eq!(
        failed_approve["proposal"]["result"]["error"]["code"],
        "automation_exists"
    );

    // Rejecting an automation proposal creates no rule.
    let rej_prop = parse_tool_result(
        &mcp(
            &app,
            &prep_key,
            json!({
                "jsonrpc": "2.0", "id": 8, "method": "tools/call",
                "params": {
                    "name": "propose_automation",
                    "arguments": {
                        "name": "Ignore random noise",
                        "description_pattern": "NOISE_XYZ",
                        "rule_action": "ignore",
                        "rationale": "Repeated noise transactions that do not affect the ledger."
                    }
                }
            }),
        )
        .await,
    );
    let rej_prop_id = Uuid::parse_str(rej_prop["proposal"]["id"].as_str().unwrap()).unwrap();
    let rejected = TestApp::ok(
        app.run(
            &owner,
            c,
            "proposal.reject",
            json!({ "id": rej_prop_id, "reason": "too broad" }),
        )
        .await,
    );
    assert_eq!(rejected["proposal"]["status"], "rejected");
    let rules_after = TestApp::ok(app.run(&owner, c, "rule.list", empty()).await);
    assert!(
        !rules_after["rules"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["description_pattern"] == "NOISE_XYZ")
    );
}

#[tokio::test]
async fn contact_merge_reassigns_categorization_rules_contact_id() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    let survivor = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                c,
                "contact.create",
                json!({ "name": "Acme Corp", "contact_type": "vendor" }),
            )
            .await,
        )["contact"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let merged = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                c,
                "contact.create",
                json!({ "name": "Acme Corporation", "contact_type": "vendor" }),
            )
            .await,
        )["contact"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let expense = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "5010", "name": "Supplies", "account_type": "expense" }),
    )
    .await;

    let created = TestApp::ok(
        app.run(
            &owner,
            c,
            "rule.create",
            json!({
                "name": "Acme supplies",
                "description_pattern": "ACME",
                "rule_action": "categorize",
                "category_account_id": expense,
                "contact_id": merged
            }),
        )
        .await,
    );
    let rule_id = Uuid::parse_str(created["rule"]["id"].as_str().unwrap()).unwrap();

    let merge_input = json!({ "survivor_contact_id": survivor, "merged_contact_id": merged });
    TestApp::ok(app.confirm(&owner, c, "contact.merge", merge_input).await);

    let after = TestApp::ok(app.run(&owner, c, "rule.get", json!({ "id": rule_id })).await);
    assert_eq!(after["rule"]["contact_id"], survivor.to_string());
}

#[tokio::test]
async fn automation_proposal_preview_cap_409_conflict_and_approval_event() {
    use axum::http::StatusCode;

    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let other_owner = app.person("Other").await;
    let c = app.company(&owner).await;
    let other_c = app.company(&other_owner).await;
    let now = Utc.with_ymd_and_hms(2026, 3, 1, 12, 0, 0).unwrap();

    let (_, prep_key) = app.agent(c, &owner, &[Permission::Read, Permission::Prepare]).await;
    let card = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "2010", "name": "Card", "account_type": "liability", "sub_type": "credit_card" }),
    )
    .await;
    let expense = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "5010", "name": "Supplies", "account_type": "expense" }),
    )
    .await;
    let other_card = create_account(
        &app,
        &other_owner,
        other_c,
        json!({ "number": "2010", "name": "Other Card", "account_type": "liability", "sub_type": "credit_card" }),
    )
    .await;

    let (conn, card_feed) = setup_csv_feed(&app, &owner, c, card, "Card CSV").await;
    let (_other_conn, other_feed) = setup_csv_feed(&app, &other_owner, other_c, other_card, "Other CSV").await;

    // Seed 12 matching pending transactions to verify preview caps sample_transactions at 10 newest.
    for day in 1..=12u32 {
        insert_txn(
            &app,
            c,
            conn,
            card_feed,
            &format!("st-{day:02}"),
            &format!("2026-02-{day:02}"),
            -1_500,
            Some(&format!("STAPLES ORDER #{day}")),
            now,
        )
        .await;
    }

    // Cross-company feed_account_id is refused.
    let bad_feed_req = Request::post(format!("/api/companies/{c}/commands/proposal.create"))
        .header("authorization", format!("Bearer {prep_key}"))
        .header("content-type", "application/json")
        .body(Body::from(
            json!({
                "input": {
                    "kind": "automation",
                    "rationale": "Cross-company feed account must be refused before queuing.",
                    "payload": {
                        "name": "Staples cross-feed",
                        "description_pattern": "STAPLES",
                        "rule_action": "categorize",
                        "category_account_id": expense,
                        "feed_account_id": other_feed
                    }
                }
            })
            .to_string(),
        ))
        .unwrap();
    let bad_feed_res = visibooks_server::router(app.state.clone())
        .oneshot(bad_feed_req)
        .await
        .unwrap();
    assert_eq!(bad_feed_res.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let bad_feed_body: Value =
        serde_json::from_slice(&bad_feed_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(bad_feed_body["error"]["code"], "feed_account_not_found");

    // Create valid automation proposal -> matching_count = 12, sample_transactions capped at 10 newest.
    let create_req = Request::post(format!("/api/companies/{c}/commands/proposal.create"))
        .header("authorization", format!("Bearer {prep_key}"))
        .header("content-type", "application/json")
        .body(Body::from(
            json!({
                "input": {
                    "kind": "automation",
                    "rationale": "All 12 Staples charges are confirmed office supplies.",
                    "payload": {
                        "name": "Staples is office supplies",
                        "description_pattern": "STAPLES",
                        "rule_action": "categorize",
                        "category_account_number": "5010",
                        "feed_account_id": card_feed
                    }
                }
            })
            .to_string(),
        ))
        .unwrap();
    let create_res = visibooks_server::router(app.state.clone())
        .oneshot(create_req)
        .await
        .unwrap();
    assert_eq!(create_res.status(), StatusCode::OK);
    let created: Value = serde_json::from_slice(&create_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(created["matching_count"], 12);
    let samples = created["proposal"]["preview"]["sample_transactions"]
        .as_array()
        .unwrap();
    assert_eq!(samples.len(), 10);
    assert_eq!(samples[0]["posted_on"], "2026-02-12");
    assert_eq!(samples[9]["posted_on"], "2026-02-03");
    let proposal_id: Uuid = created["proposal"]["id"].as_str().unwrap().parse().unwrap();

    // Approve -> creates rule + emits proposal.approved with automation metadata and matching_count_at_proposal.
    let approved = TestApp::ok(
        app.run(&owner, c, "proposal.approve", json!({ "id": proposal_id }))
            .await,
    );
    let rule_id: Uuid = approved["proposal"]["result"]["automation_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(
        approved["proposal"]["result"]["automation_name"],
        "Staples is office supplies"
    );
    assert_eq!(approved["proposal"]["result"]["matching_count_at_proposal"], 12);

    let ev_list = TestApp::ok(
        app.run(
            &owner,
            c,
            "event.list",
            json!({ "kind": "proposal.approved", "entity_id": proposal_id }),
        )
        .await,
    );
    let ev = &ev_list["events"][0];
    assert_eq!(ev["payload"]["kind"], "automation");
    assert_eq!(ev["payload"]["automation_id"], rule_id.to_string());
    assert_eq!(ev["payload"]["automation_name"], "Staples is office supplies");
    assert_eq!(ev["payload"]["matching_count_at_proposal"], 12);

    // Proposing an equivalent automation over REST returns HTTP 409 Conflict with `automation_exists`.
    let dup_req = Request::post(format!("/api/companies/{c}/commands/proposal.create"))
        .header("authorization", format!("Bearer {prep_key}"))
        .header("content-type", "application/json")
        .body(Body::from(
            json!({
                "input": {
                    "kind": "automation",
                    "rationale": "Duplicate Staples automation must return HTTP 409 conflict.",
                    "payload": {
                        "name": "Duplicate Staples",
                        "description_pattern": "staples",
                        "rule_action": "categorize",
                        "category_account_id": expense,
                        "feed_account_id": card_feed
                    }
                }
            })
            .to_string(),
        ))
        .unwrap();
    let dup_res = visibooks_server::router(app.state.clone())
        .oneshot(dup_req)
        .await
        .unwrap();
    assert_eq!(dup_res.status(), StatusCode::CONFLICT);
    let dup_body: Value = serde_json::from_slice(&dup_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(dup_body["error"]["code"], "automation_exists");
    assert_eq!(dup_body["error"]["existing_rule_id"], rule_id.to_string());
}

// ── Issue #286 Part 4b: Rule attribution on bank_transaction reads & activity feed, plus undo ──

#[tokio::test]
async fn rule_categorization_records_attribution_on_reads_and_activity_feed_and_undoes_cleanly() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Pat Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;

    let bank = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1000", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let software = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "5100", "name": "Software", "account_type": "expense" }),
    )
    .await;
    let hosting = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "5200", "name": "Cloud Hosting", "account_type": "expense" }),
    )
    .await;
    let (conn_id, feed_id) = setup_csv_feed(&app, &owner, c, bank, "Checking CSV").await;
    let t0 = Utc.with_ymd_and_hms(2026, 3, 1, 12, 0, 0).unwrap();
    app.set_now(t0);

    // Create rule v1 with auto_apply = true.
    let created = TestApp::ok(
        app.run(
            &owner,
            c,
            "rule.create",
            json!({
                "name": "River Cloud Software",
                "description_pattern": "RIVER CLOUD",
                "rule_action": "categorize",
                "category_account_id": software,
                "auto_apply": true
            }),
        )
        .await,
    );
    let rule_id: Uuid = created["rule"]["id"].as_str().unwrap().parse().unwrap();
    let v1_id: Uuid = created["version"]["id"].as_str().unwrap().parse().unwrap();

    // Seed one row for rule v1 (applied via automation.run) and one manual row.
    let txn_v1 = insert_txn(
        &app,
        c,
        conn_id,
        feed_id,
        "rc-v1",
        "2026-02-10",
        -9_900,
        Some("RIVER CLOUD #1001"),
        t0,
    )
    .await;
    let txn_manual = insert_txn(
        &app,
        c,
        conn_id,
        feed_id,
        "manual-1",
        "2026-02-11",
        -2_500,
        Some("LOCAL BAKERY"),
        t0,
    )
    .await;

    // Apply via post-import automation (system run) so we also verify agent_run.get!
    let auto_run = TestApp::ok(app.run(&owner, c, "automation.run", empty()).await);
    assert_eq!(auto_run["auto_applied"], 1);
    let auto_run_id: Uuid = auto_run["run_id"].as_str().unwrap().parse().unwrap();

    // Manually categorize the second row (no rule attribution).
    TestApp::ok(
        app.run(
            &owner,
            c,
            "bank_transaction.categorize",
            json!({ "id": txn_manual, "account_id": software }),
        )
        .await,
    );

    // Update rule to v2 with a new name & category account, then apply to a second matching row.
    let updated_rule = TestApp::ok(
        app.run(
            &owner,
            c,
            "rule.update",
            json!({
                "id": rule_id,
                "name": "River Cloud Hosting",
                "category_account_id": hosting
            }),
        )
        .await,
    );
    assert_eq!(updated_rule["rule"]["rule_version"], 2);
    let v2_id: Uuid = updated_rule["version"]["id"].as_str().unwrap().parse().unwrap();

    let txn_v2 = insert_txn(
        &app,
        c,
        conn_id,
        feed_id,
        "rc-v2",
        "2026-02-20",
        -12_500,
        Some("RIVER CLOUD #1002"),
        t0,
    )
    .await;
    let applied_v2 = TestApp::ok(app.run(&owner, c, "rule.apply", json!({ "id": rule_id })).await);
    assert_eq!(applied_v2["successes"], json!([txn_v2]));

    // 1. bank_transaction.get shows rule id, version, and "categorized by rule <name> v<n>"
    //    (and v1 keeps its v1 snapshot name even after the rule was renamed in v2!).
    let get_v1 = TestApp::ok(
        app.run(&owner, c, "bank_transaction.get", json!({ "id": txn_v1 }))
            .await,
    );
    assert_eq!(get_v1["transaction"]["applied_rule_id"], rule_id.to_string());
    assert_eq!(get_v1["transaction"]["applied_rule_name"], "River Cloud Software");
    assert_eq!(get_v1["transaction"]["applied_rule_version"], 1);
    assert_eq!(get_v1["transaction"]["applied_rule_version_id"], v1_id.to_string());
    assert_eq!(
        get_v1["transaction"]["categorization_attribution"],
        "categorized by rule River Cloud Software v1"
    );
    assert_eq!(get_v1["postings"][0]["rule_id"], rule_id.to_string());
    assert_eq!(get_v1["postings"][0]["rule_name"], "River Cloud Software");
    assert_eq!(get_v1["postings"][0]["rule_version"], 1);
    assert_eq!(
        get_v1["postings"][0]["attribution"],
        "categorized by rule River Cloud Software v1"
    );

    let get_v2 = TestApp::ok(
        app.run(&owner, c, "bank_transaction.get", json!({ "id": txn_v2 }))
            .await,
    );
    assert_eq!(get_v2["transaction"]["applied_rule_id"], rule_id.to_string());
    assert_eq!(get_v2["transaction"]["applied_rule_name"], "River Cloud Hosting");
    assert_eq!(get_v2["transaction"]["applied_rule_version"], 2);
    assert_eq!(get_v2["transaction"]["applied_rule_version_id"], v2_id.to_string());
    assert_eq!(
        get_v2["transaction"]["categorization_attribution"],
        "categorized by rule River Cloud Hosting v2"
    );
    let je_v2_id: Uuid = get_v2["transaction"]["journal_entry_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    // 2. bank_transaction.list shows attribution on rule-categorized rows and null on manual rows.
    let listed = TestApp::ok(app.run(&owner, c, "bank_transaction.list", empty()).await);
    let rows = listed["transactions"].as_array().unwrap();
    let row_v1 = rows.iter().find(|r| r["id"] == txn_v1.to_string()).unwrap();
    let row_v2 = rows.iter().find(|r| r["id"] == txn_v2.to_string()).unwrap();
    let row_manual = rows.iter().find(|r| r["id"] == txn_manual.to_string()).unwrap();
    assert_eq!(
        row_v1["categorization_attribution"],
        "categorized by rule River Cloud Software v1"
    );
    assert_eq!(
        row_v2["categorization_attribution"],
        "categorized by rule River Cloud Hosting v2"
    );
    assert!(row_manual["categorization_attribution"].is_null());
    assert!(row_manual["applied_rule_id"].is_null());

    // 3. Activity feed (event.list and agent_run.get) shows "categorized by rule <name> v<n>".
    let events_res = TestApp::ok(
        app.run(
            &owner,
            c,
            "event.list",
            json!({ "kind": "bank_transaction.categorized" }),
        )
        .await,
    );
    let cat_evs = events_res["events"].as_array().unwrap();
    let ev_v1 = cat_evs.iter().find(|e| e["entity_id"] == txn_v1.to_string()).unwrap();
    assert_eq!(ev_v1["summary"], "categorized by rule River Cloud Software v1");
    assert_eq!(
        ev_v1["payload"]["attribution"],
        "categorized by rule River Cloud Software v1"
    );
    assert_eq!(ev_v1["payload"]["rule_id"], rule_id.to_string());
    assert_eq!(ev_v1["payload"]["rule_version"], 1);

    let ev_v2 = cat_evs.iter().find(|e| e["entity_id"] == txn_v2.to_string()).unwrap();
    assert_eq!(ev_v2["summary"], "categorized by rule River Cloud Hosting v2");
    assert_eq!(ev_v2["payload"]["rule_id"], rule_id.to_string());
    assert_eq!(ev_v2["payload"]["rule_version"], 2);

    let run_detail = TestApp::ok(
        app.run(&owner, c, "agent_run.get", json!({ "id": auto_run_id }))
            .await,
    );
    assert_eq!(
        run_detail["run"]["changes"]["categorizations"][0]["attribution"],
        "categorized by rule River Cloud Software v1"
    );

    // 4. Undoing a rule-categorized row through the existing undo path (`bank_transaction.unlink`)
    //    works identically to any other categorization: row returns to pending, journal entry is
    //    reversed, active attribution clears, and historical posting preserves the rule lineage.
    let unlinked = TestApp::ok(
        app.confirm(&owner, c, "bank_transaction.unlink", json!({ "id": txn_v2 }))
            .await,
    );
    assert_eq!(unlinked["transaction"]["status"], "pending");
    assert!(unlinked["transaction"]["journal_entry_id"].is_null());
    assert!(unlinked["transaction"]["applied_rule_id"].is_null());
    assert!(unlinked["transaction"]["categorization_attribution"].is_null());
    assert_eq!(unlinked["journal_entry_action"], "reversed");
    assert!(unlinked["reversal_entry_id"].is_string());

    let je_after = TestApp::ok(app.run(&owner, c, "journal.get", json!({ "id": je_v2_id })).await);
    assert_eq!(je_after["journal_entry"]["status"], "reversed");

    let after_undo = TestApp::ok(
        app.run(&owner, c, "bank_transaction.get", json!({ "id": txn_v2 }))
            .await,
    );
    assert_eq!(after_undo["transaction"]["status"], "pending");
    assert!(after_undo["transaction"]["categorization_attribution"].is_null());
    assert_eq!(after_undo["postings"][0]["lifecycle_status"], "reversed");
    assert_eq!(after_undo["postings"][0]["end_reason"], "transaction_unlinked");
    assert_eq!(
        after_undo["postings"][0]["attribution"],
        "categorized by rule River Cloud Hosting v2"
    );
}

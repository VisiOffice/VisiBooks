mod common;

use chrono::{Duration, NaiveDate, TimeZone, Utc};
use common::{TestApp, code, empty};
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::permissions::{Permission, Role};
use visibooks_server::Actor;
use visibooks_server::commands::CommandError;
use visibooks_store::bank_transactions::{self, NewImportedTransaction};

fn conflict_error(res: Result<Value, CommandError>) -> (axum::http::StatusCode, Value) {
    let err = res.expect_err("expected command error");
    let status = err.status();
    let body = match err {
        CommandError::ConflictWith { code, detail, extra } => {
            let mut m = extra;
            m.insert("code".into(), json!(code));
            m.insert("message".into(), json!(detail));
            json!({ "error": Value::Object(m) })
        }
        other => panic!("expected ConflictWith, got {other:?}"),
    };
    (status, body)
}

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

async fn create_segment_type(app: &TestApp, owner: &Actor, company: Uuid, name: &str, seg_code: &str) -> Uuid {
    let v = TestApp::ok(
        app.run(
            owner,
            company,
            "segment_type.create",
            json!({ "name": name, "code": seg_code }),
        )
        .await,
    );
    Uuid::parse_str(v["segment_type"]["id"].as_str().unwrap()).unwrap()
}

async fn create_segment(
    app: &TestApp,
    owner: &Actor,
    company: Uuid,
    segment_type_id: Uuid,
    name: &str,
    seg_code: &str,
) -> Uuid {
    let v = TestApp::ok(
        app.run(
            owner,
            company,
            "segment.create",
            json!({
                "segment_type_id": segment_type_id,
                "name": name,
                "code": seg_code,
            }),
        )
        .await,
    );
    Uuid::parse_str(v["segment"]["id"].as_str().unwrap()).unwrap()
}

// ── 1. Approve and always do this (categorization proposals) ──────────────────

#[tokio::test]
async fn approve_categorization_always_do_this_creates_versioned_rule_with_segments_amount_range_and_provenance() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Alice Owner").await;
    let owner_id = match owner {
        Actor::Person { person_id } => person_id,
        _ => unreachable!(),
    };
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2025-01-01").await;

    TestApp::ok(
        app.run(&owner, c, "settings.update", json!({ "segmentation_enabled": true }))
            .await,
    );

    let bank = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1000", "name": "Operating Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let repairs = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "5200", "name": "Repairs", "account_type": "expense" }),
    )
    .await;
    let prop_type = create_segment_type(&app, &owner, c, "Property", "property").await;
    let oak_st = create_segment(&app, &owner, c, prop_type, "Oak St", "oak_st").await;
    let vendor = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                c,
                "contact.create",
                json!({ "name": "Northwind Hardware", "contact_type": "vendor" }),
            )
            .await,
        )["contact"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();

    let (conn_id, feed_id) = setup_csv_feed(&app, &owner, c, bank, "Checking CSV").await;
    let t0 = Utc.with_ymd_and_hms(2026, 3, 1, 10, 0, 0).unwrap();
    app.set_now(t0);

    let tx1 = insert_txn(
        &app,
        c,
        conn_id,
        feed_id,
        "nw-1",
        "2026-02-01",
        -4500,
        Some("NORTHWIND HARDWARE #101"),
        t0,
    )
    .await;
    let tx2 = insert_txn(
        &app,
        c,
        conn_id,
        feed_id,
        "nw-2",
        "2026-02-10",
        -6000,
        Some("NORTHWIND HARDWARE #102"),
        t0,
    )
    .await;
    let tx3 = insert_txn(
        &app,
        c,
        conn_id,
        feed_id,
        "nw-3",
        "2026-02-15",
        -5250,
        Some("NORTHWIND HARDWARE #103"),
        t0,
    )
    .await;

    let (agent, _) = app.agent(c, &owner, &[Permission::Read, Permission::Prepare]).await;
    let seg_arg = json!([{ "segment_type_id": prop_type, "segment_id": oak_st }]);

    let proposed = TestApp::ok(
        app.run(
            &agent,
            c,
            "proposal.create",
            json!({
                "kind": "categorization",
                "title": "Categorize Northwind Hardware repairs",
                "rationale": "Three Northwind Hardware repair purchases for Oak St.",
                "payload": {
                    "items": [
                        { "transaction_id": tx1, "account_id": repairs, "contact_id": vendor, "segments": seg_arg },
                        { "transaction_id": tx2, "account_id": repairs, "contact_id": vendor, "segments": seg_arg },
                        { "transaction_id": tx3, "account_id": repairs, "contact_id": vendor, "segments": seg_arg }
                    ]
                }
            }),
        )
        .await,
    );
    let proposal_id = Uuid::parse_str(proposed["proposal"]["id"].as_str().unwrap()).unwrap();

    // Agents can never approve proposals (person-only).
    assert_eq!(
        code(
            app.run(
                &agent,
                c,
                "proposal.approve",
                json!({ "id": proposal_id, "always_do_this": true })
            )
            .await
        ),
        "person_only"
    );

    // Owner approves with always_do_this: true.
    let approved = TestApp::ok(
        app.run(
            &owner,
            c,
            "proposal.approve",
            json!({ "id": proposal_id, "always_do_this": true }),
        )
        .await,
    );
    assert_eq!(approved["proposal"]["status"], "approved");
    assert_eq!(approved["rule_action_taken"], "created");

    let rule = &approved["rule"];
    let rule_id = Uuid::parse_str(rule["id"].as_str().unwrap()).unwrap();
    assert_eq!(rule["description_pattern"], "NORTHWIND HARDWARE");
    assert_eq!(rule["rule_action"], "categorize");
    assert_eq!(rule["category_account_id"], repairs.to_string());
    assert_eq!(rule["contact_id"], vendor.to_string());
    assert_eq!(rule["amount_match"], "between");
    assert_eq!(rule["amount_value_cents"], 4500);
    assert_eq!(rule["amount_max_cents"], 6000);
    assert_eq!(rule["active"], true);
    assert_eq!(rule["auto_apply"], true);
    assert_eq!(rule["rule_version"], 1);
    assert_eq!(rule["segments"].as_array().unwrap().len(), 1);
    assert_eq!(rule["segments"][0]["segment_type_name"], "Property");
    assert_eq!(rule["segments"][0]["segment_name"], "Oak St");

    // Provenance records both the proposal and the approving person.
    assert_eq!(rule["source"], "approval_always");
    assert_eq!(rule["created_by"], owner_id.to_string());
    assert_eq!(rule["created_by_name"], "Alice Owner");
    assert_eq!(rule["provenance"]["proposal_id"], proposal_id.to_string());
    assert_eq!(rule["provenance"]["approved_by"], owner_id.to_string());
    assert_eq!(rule["provenance"]["approved_by_name"], "Alice Owner");

    let fetched = TestApp::ok(app.run(&owner, c, "rule.get", json!({ "id": rule_id })).await);
    assert_eq!(fetched["versions"].as_array().unwrap().len(), 1);
    assert_eq!(fetched["versions"][0]["source"], "approval_always");
    assert_eq!(fetched["versions"][0]["created_by"], owner_id.to_string());
    assert_eq!(
        fetched["versions"][0]["evidence"]["proposal_id"],
        proposal_id.to_string()
    );

    // Future matching transaction inside $45..$60 is auto-categorized WITH segment Oak St;
    // transaction outside the range ($200) stays pending.
    let tx_in_range = insert_txn(
        &app,
        c,
        conn_id,
        feed_id,
        "nw-4",
        "2026-02-20",
        -5000,
        Some("NORTHWIND HARDWARE #104"),
        t0,
    )
    .await;
    let tx_out_of_range = insert_txn(
        &app,
        c,
        conn_id,
        feed_id,
        "nw-5",
        "2026-02-21",
        -20000,
        Some("NORTHWIND HARDWARE #105"),
        t0,
    )
    .await;

    let applied = TestApp::ok(app.run(&owner, c, "rule.apply", json!({ "id": rule_id })).await);
    assert_eq!(applied["successes"].as_array().unwrap().len(), 1);
    assert_eq!(applied["successes"][0], tx_in_range.to_string());

    let in_row = TestApp::ok(
        app.run(&owner, c, "bank_transaction.get", json!({ "id": tx_in_range }))
            .await,
    );
    assert_eq!(in_row["transaction"]["status"], "categorized");
    let je_id = Uuid::parse_str(in_row["transaction"]["journal_entry_id"].as_str().unwrap()).unwrap();
    let je = TestApp::ok(app.run(&owner, c, "journal.get", json!({ "id": je_id })).await);
    let expense_line = je["journal_entry"]["lines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["account_id"] == repairs.to_string())
        .expect("expense line");
    assert_eq!(expense_line["segments"].as_array().unwrap().len(), 1);
    assert_eq!(expense_line["segments"][0]["segment_id"], oak_st.to_string());

    let out_row = TestApp::ok(
        app.run(&owner, c, "bank_transaction.get", json!({ "id": tx_out_of_range }))
            .await,
    );
    assert_eq!(out_row["transaction"]["status"], "pending");
}

#[tokio::test]
async fn approve_always_do_this_derives_any_equals_and_updates_compatible_existing_rule() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Alice Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2025-01-01").await;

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
        json!({ "number": "5010", "name": "Software", "account_type": "expense" }),
    )
    .await;
    let (conn_id, feed_id) = setup_csv_feed(&app, &owner, c, bank, "Checking CSV").await;
    let t0 = Utc.with_ymd_and_hms(2026, 3, 1, 10, 0, 0).unwrap();
    app.set_now(t0);

    let (agent, _) = app.agent(c, &owner, &[Permission::Read, Permission::Prepare]).await;

    // 1) Single row -> amount_match = "any".
    let single_tx = insert_txn(
        &app,
        c,
        conn_id,
        feed_id,
        "cs-1",
        "2026-02-01",
        -4900,
        Some("CLOUDSTACK #100"),
        t0,
    )
    .await;
    let p_single = TestApp::ok(
        app.run(
            &agent,
            c,
            "proposal.create",
            json!({
                "kind": "categorization",
                "rationale": "Single CloudStack software subscription charge.",
                "payload": { "items": [{ "transaction_id": single_tx, "account_id": software }] }
            }),
        )
        .await,
    );
    let res_single = TestApp::ok(
        app.run(
            &owner,
            c,
            "proposal.approve",
            json!({ "id": p_single["proposal"]["id"], "always_do_this": true }),
        )
        .await,
    );
    assert_eq!(res_single["rule_action_taken"], "created");
    assert_eq!(res_single["rule"]["amount_match"], "any");
    assert!(res_single["rule"]["amount_value_cents"].is_null());

    // 2) Two identical rows -> amount_match = "equals".
    let eq1 = insert_txn(
        &app,
        c,
        conn_id,
        feed_id,
        "fs-1",
        "2026-02-02",
        -1500,
        Some("FIGMA STUDIO #1"),
        t0,
    )
    .await;
    let eq2 = insert_txn(
        &app,
        c,
        conn_id,
        feed_id,
        "fs-2",
        "2026-02-03",
        -1500,
        Some("FIGMA STUDIO #2"),
        t0,
    )
    .await;
    let p_eq = TestApp::ok(
        app.run(
            &agent,
            c,
            "proposal.create",
            json!({
                "kind": "categorization",
                "rationale": "Monthly Figma Studio subscriptions at $15 each.",
                "payload": {
                    "items": [
                        { "transaction_id": eq1, "account_id": software },
                        { "transaction_id": eq2, "account_id": software }
                    ]
                }
            }),
        )
        .await,
    );
    let res_eq = TestApp::ok(
        app.run(
            &owner,
            c,
            "proposal.approve",
            json!({ "id": p_eq["proposal"]["id"], "always_do_this": true }),
        )
        .await,
    );
    let figma_rule_id = Uuid::parse_str(res_eq["rule"]["id"].as_str().unwrap()).unwrap();
    assert_eq!(res_eq["rule_action_taken"], "created");
    assert_eq!(res_eq["rule"]["amount_match"], "equals");
    assert_eq!(res_eq["rule"]["amount_value_cents"], 1500);
    assert_eq!(res_eq["rule"]["rule_version"], 1);

    // 3) Approving higher Figma Studio amounts updates the SAME rule to v2 with widened between range.
    app.set_now(t0 + Duration::hours(1));
    let eq3 = insert_txn(
        &app,
        c,
        conn_id,
        feed_id,
        "fs-3",
        "2026-02-04",
        -2000,
        Some("FIGMA STUDIO #3"),
        t0,
    )
    .await;
    let eq4 = insert_txn(
        &app,
        c,
        conn_id,
        feed_id,
        "fs-4",
        "2026-02-05",
        -2000,
        Some("FIGMA STUDIO #4"),
        t0,
    )
    .await;
    let p_eq2 = TestApp::ok(
        app.run(
            &agent,
            c,
            "proposal.create",
            json!({
                "kind": "categorization",
                "rationale": "Updated Figma Studio seat price at $20 each.",
                "payload": {
                    "items": [
                        { "transaction_id": eq3, "account_id": software },
                        { "transaction_id": eq4, "account_id": software }
                    ]
                }
            }),
        )
        .await,
    );
    let p_eq2_id = p_eq2["proposal"]["id"].as_str().unwrap().to_owned();
    let res_upd = TestApp::ok(
        app.run(
            &owner,
            c,
            "proposal.approve",
            json!({ "id": p_eq2_id, "always_do_this": true }),
        )
        .await,
    );
    assert_eq!(res_upd["rule_action_taken"], "updated");
    assert_eq!(res_upd["rule"]["id"], figma_rule_id.to_string());
    assert_eq!(res_upd["rule"]["rule_version"], 2);
    assert_eq!(res_upd["rule"]["amount_match"], "between");
    assert_eq!(res_upd["rule"]["amount_value_cents"], 1500);
    assert_eq!(res_upd["rule"]["amount_max_cents"], 2000);
    assert_eq!(res_upd["rule"]["provenance"]["proposal_id"], p_eq2_id);

    let fetched = TestApp::ok(app.run(&owner, c, "rule.get", json!({ "id": figma_rule_id })).await);
    assert_eq!(fetched["versions"].as_array().unwrap().len(), 2);
    assert_eq!(fetched["versions"][0]["version_number"], 2);
    assert_eq!(fetched["versions"][1]["version_number"], 1);

    // 4) A single approved row widens the amount-limited rule only as far as
    //    that row's amount, never to "any".
    app.set_now(t0 + Duration::hours(2));
    let eq5 = insert_txn(
        &app,
        c,
        conn_id,
        feed_id,
        "fs-5",
        "2026-02-06",
        -2500,
        Some("FIGMA STUDIO #5"),
        t0,
    )
    .await;
    let p_single2 = TestApp::ok(
        app.run(
            &agent,
            c,
            "proposal.create",
            json!({
                "kind": "categorization",
                "rationale": "One Figma Studio charge at the new $25 seat price.",
                "payload": { "items": [{ "transaction_id": eq5, "account_id": software }] }
            }),
        )
        .await,
    );
    let res_single2 = TestApp::ok(
        app.run(
            &owner,
            c,
            "proposal.approve",
            json!({ "id": p_single2["proposal"]["id"], "always_do_this": true }),
        )
        .await,
    );
    assert_eq!(res_single2["rule_action_taken"], "updated");
    assert_eq!(res_single2["rule"]["id"], figma_rule_id.to_string());
    assert_eq!(res_single2["rule"]["amount_match"], "between");
    assert_eq!(res_single2["rule"]["amount_value_cents"], 1500);
    assert_eq!(res_single2["rule"]["amount_max_cents"], 2500);
}

#[tokio::test]
async fn approve_always_do_this_refuses_conflicting_active_rule_and_allows_disjoint_or_inactive() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Alice Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2025-01-01").await;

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
        json!({ "number": "5010", "name": "Software", "account_type": "expense" }),
    )
    .await;
    let repairs = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "5200", "name": "Repairs", "account_type": "expense" }),
    )
    .await;
    let (conn_id, feed_id) = setup_csv_feed(&app, &owner, c, bank, "Checking CSV").await;
    let t0 = Utc.with_ymd_and_hms(2026, 3, 1, 10, 0, 0).unwrap();
    app.set_now(t0);

    // Existing active rule: METRO SUPPLY ($10..$100) -> Software.
    let existing = TestApp::ok(
        app.run(
            &owner,
            c,
            "rule.create",
            json!({
                "name": "Metro Supply software",
                "description_pattern": "METRO SUPPLY",
                "rule_action": "categorize",
                "category_account_id": software,
                "amount_match": "between",
                "amount_value_cents": 1000,
                "amount_max_cents": 10000,
                "auto_apply": true
            }),
        )
        .await,
    );
    let existing_rule_id = Uuid::parse_str(existing["rule"]["id"].as_str().unwrap()).unwrap();

    let (agent, _) = app.agent(c, &owner, &[Permission::Read, Permission::Prepare]).await;

    // Overlapping transaction ($50 -> Repairs): conflicts with existing active rule!
    let tx_conflict = insert_txn(
        &app,
        c,
        conn_id,
        feed_id,
        "ms-1",
        "2026-02-01",
        -5000,
        Some("METRO SUPPLY WEST #99"),
        t0,
    )
    .await;
    let prop_conflict = TestApp::ok(
        app.run(
            &agent,
            c,
            "proposal.create",
            json!({
                "kind": "categorization",
                "rationale": "Categorize Metro Supply West charge to Repairs.",
                "payload": { "items": [{ "transaction_id": tx_conflict, "account_id": repairs }] }
            }),
        )
        .await,
    );
    let prop_conflict_id = Uuid::parse_str(prop_conflict["proposal"]["id"].as_str().unwrap()).unwrap();

    let (status, err_body) = conflict_error(
        app.run(
            &owner,
            c,
            "proposal.approve",
            json!({ "id": prop_conflict_id, "always_do_this": true }),
        )
        .await,
    );
    assert_eq!(status, axum::http::StatusCode::CONFLICT);
    assert_eq!(err_body["error"]["code"], "rule_conflict");
    let conflicts = err_body["error"]["conflicts"].as_array().expect("conflicts list");
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0]["rule_id"], existing_rule_id.to_string());
    assert_eq!(conflicts[0]["rule_name"], "Metro Supply software");
    assert_eq!(conflicts[0]["rule_version"], 1);
    assert_eq!(conflicts[0]["category_account_name"], "Software");
    assert_eq!(conflicts[0]["reason"], "different_account");

    // Proposal and transaction both remain pending (nothing partially committed).
    let prop_after = TestApp::ok(
        app.run(&owner, c, "proposal.get", json!({ "id": prop_conflict_id }))
            .await,
    );
    assert_eq!(prop_after["proposal"]["status"], "pending");
    let txn_after = TestApp::ok(
        app.run(&owner, c, "bank_transaction.get", json!({ "id": tx_conflict }))
            .await,
    );
    assert_eq!(txn_after["transaction"]["status"], "pending");

    // Disjoint amount range ($500..$600 -> Repairs) does NOT conflict and succeeds!
    let tx_high1 = insert_txn(
        &app,
        c,
        conn_id,
        feed_id,
        "ms-2",
        "2026-02-05",
        -50000,
        Some("METRO SUPPLY #201"),
        t0,
    )
    .await;
    let tx_high2 = insert_txn(
        &app,
        c,
        conn_id,
        feed_id,
        "ms-3",
        "2026-02-06",
        -60000,
        Some("METRO SUPPLY #202"),
        t0,
    )
    .await;
    let prop_disjoint = TestApp::ok(
        app.run(
            &agent,
            c,
            "proposal.create",
            json!({
                "kind": "categorization",
                "rationale": "Large Metro Supply purchases are Repairs ($500-$600).",
                "payload": {
                    "items": [
                        { "transaction_id": tx_high1, "account_id": repairs },
                        { "transaction_id": tx_high2, "account_id": repairs }
                    ]
                }
            }),
        )
        .await,
    );
    let res_disjoint = TestApp::ok(
        app.run(
            &owner,
            c,
            "proposal.approve",
            json!({ "id": prop_disjoint["proposal"]["id"], "always_do_this": true }),
        )
        .await,
    );
    assert_eq!(res_disjoint["rule_action_taken"], "created");
    assert_eq!(res_disjoint["rule"]["amount_match"], "between");
    assert_eq!(res_disjoint["rule"]["amount_value_cents"], 50000);
    assert_eq!(res_disjoint["rule"]["amount_max_cents"], 60000);

    // Deactivating the conflicting $10..$100 rule clears the conflict for the earlier proposal
    // (as long as the new rule stays below $500 so it doesn't overlap the $500..$600 rule).
    TestApp::ok(
        app.run(&owner, c, "rule.deactivate", json!({ "id": existing_rule_id }))
            .await,
    );
    let approved_after_deactivate = TestApp::ok(
        app.run(
            &owner,
            c,
            "proposal.approve",
            json!({
                "id": prop_conflict_id,
                "always_do_this": true,
                "rule": {
                    "amount_match": "between",
                    "amount_value_cents": 1000,
                    "amount_max_cents": 10000
                }
            }),
        )
        .await,
    );
    assert_eq!(approved_after_deactivate["proposal"]["status"], "approved");
    assert_eq!(approved_after_deactivate["rule_action_taken"], "created");

    // Different segments on the same pattern & account also refuse with rule_conflict (different_segments).
    TestApp::ok(
        app.run(&owner, c, "settings.update", json!({ "segmentation_enabled": true }))
            .await,
    );
    let prop_type = create_segment_type(&app, &owner, c, "Property", "property").await;
    let oak = create_segment(&app, &owner, c, prop_type, "Oak St", "oak_st").await;
    let elm = create_segment(&app, &owner, c, prop_type, "Elm Ave", "elm_ave").await;
    let seg_rule = TestApp::ok(
        app.run(
            &owner,
            c,
            "rule.create",
            json!({
                "name": "Pine Landscaping Oak",
                "description_pattern": "PINE LANDSCAPING",
                "rule_action": "categorize",
                "category_account_id": repairs,
                "segments": [{ "segment_type_id": prop_type, "segment_id": oak }],
                "auto_apply": true
            }),
        )
        .await,
    );
    let tx_elm = insert_txn(
        &app,
        c,
        conn_id,
        feed_id,
        "pl-1",
        "2026-02-12",
        -7500,
        Some("PINE LANDSCAPING #4"),
        t0,
    )
    .await;
    let prop_elm = TestApp::ok(
        app.run(
            &agent,
            c,
            "proposal.create",
            json!({
                "kind": "categorization",
                "rationale": "Pine Landscaping service at Elm Ave.",
                "payload": {
                    "items": [{
                        "transaction_id": tx_elm,
                        "account_id": repairs,
                        "segments": [{ "segment_type_id": prop_type, "segment_id": elm }]
                    }]
                }
            }),
        )
        .await,
    );
    let (seg_status, seg_err) = conflict_error(
        app.run(
            &owner,
            c,
            "proposal.approve",
            json!({ "id": prop_elm["proposal"]["id"], "always_do_this": true }),
        )
        .await,
    );
    assert_eq!(seg_status, axum::http::StatusCode::CONFLICT);
    assert_eq!(seg_err["error"]["code"], "rule_conflict");
    assert_eq!(seg_err["error"]["conflicts"][0]["rule_id"], seg_rule["rule"]["id"]);
    assert_eq!(seg_err["error"]["conflicts"][0]["reason"], "different_segments");

    // Passing always_do_this on a non-categorization proposal is refused.
    let je_prop = TestApp::ok(
        app.run(
            &agent,
            c,
            "proposal.create",
            json!({
                "kind": "journal_entry",
                "rationale": "Accrue February utility expense before closing.",
                "payload": {
                    "entry_date": "2026-02-28",
                    "memo": "Accrual",
                    "lines": [
                        { "account_id": repairs, "side": "debit", "amount": 1000 },
                        { "account_id": bank, "side": "credit", "amount": 1000 }
                    ]
                }
            }),
        )
        .await,
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "proposal.approve",
                json!({ "id": je_prop["proposal"]["id"], "always_do_this": true })
            )
            .await
        ),
        "always_do_this_unsupported"
    );
}

// ── 2. Approve and always do this (ask_owner answer) ──────────────────────────

#[tokio::test]
async fn ask_owner_answer_always_do_this_creates_rule_from_referenced_rows_and_refuses_conflicts() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Alice Owner").await;
    let owner_id = match owner {
        Actor::Person { person_id } => person_id,
        _ => unreachable!(),
    };
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2025-01-01").await;
    TestApp::ok(
        app.run(&owner, c, "settings.update", json!({ "segmentation_enabled": true }))
            .await,
    );

    let bank = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1000", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let cleaning = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "5300", "name": "Janitorial", "account_type": "expense" }),
    )
    .await;
    let software = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "5010", "name": "Software", "account_type": "expense" }),
    )
    .await;
    let prop_type = create_segment_type(&app, &owner, c, "Property", "property").await;
    let oak_st = create_segment(&app, &owner, c, prop_type, "Oak St", "oak_st").await;
    let (conn_id, feed_id) = setup_csv_feed(&app, &owner, c, bank, "Checking CSV").await;
    let t0 = Utc.with_ymd_and_hms(2026, 3, 1, 10, 0, 0).unwrap();
    app.set_now(t0);

    let tx1 = insert_txn(
        &app,
        c,
        conn_id,
        feed_id,
        "mj-1",
        "2026-02-01",
        -12000,
        Some("MAPLE JANITORIAL #10"),
        t0,
    )
    .await;
    let tx2 = insert_txn(
        &app,
        c,
        conn_id,
        feed_id,
        "mj-2",
        "2026-02-15",
        -15000,
        Some("MAPLE JANITORIAL #11"),
        t0,
    )
    .await;

    let (agent, _) = app.agent(c, &owner, &[Permission::Read, Permission::Prepare]).await;

    let asked = TestApp::ok(
        app.run(
            &agent,
            c,
            "business_context.ask",
            json!({
                "context_key": "merchant:maple-janitorial:category",
                "title": "Maple Janitorial category",
                "question": "Which expense account and property should Maple Janitorial charges use?",
                "why_it_matters": "Determines operating expense classification and property allocation.",
                "resources": [
                    { "type": "transaction", "id": tx1.to_string(), "label": "MAPLE JANITORIAL #10" },
                    { "type": "transaction", "id": tx2.to_string(), "label": "MAPLE JANITORIAL #11" }
                ]
            }),
        )
        .await,
    );
    let q_id = Uuid::parse_str(asked["context_id"].as_str().unwrap()).unwrap();

    // Agents cannot answer questions (person-only).
    assert_eq!(
        code(
            app.run(
                &agent,
                c,
                "business_context.answer",
                json!({
                    "id": q_id,
                    "answer": "Code to Janitorial for Oak St.",
                    "always_do_this": true,
                    "rule": { "category_account_id": cleaning }
                })
            )
            .await
        ),
        "person_only"
    );

    // Owner answers with always_do_this: true -> derives pattern & amount range from the referenced transactions!
    let answered = TestApp::ok(
        app.run(
            &owner,
            c,
            "business_context.answer",
            json!({
                "id": q_id,
                "answer": "Always code Maple Janitorial to Janitorial for Oak St.",
                "memory_scope": "entity",
                "always_do_this": true,
                "rule": {
                    "category_account_id": cleaning,
                    "segments": [{ "segment_type_id": prop_type, "segment_id": oak_st }]
                }
            }),
        )
        .await,
    );
    assert_eq!(answered["context"]["status"], "answered");
    assert_eq!(answered["rule_action_taken"], "created");
    assert_eq!(answered["rule"]["description_pattern"], "MAPLE JANITORIAL");
    assert_eq!(answered["rule"]["category_account_id"], cleaning.to_string());
    assert_eq!(answered["rule"]["amount_match"], "between");
    assert_eq!(answered["rule"]["amount_value_cents"], 12000);
    assert_eq!(answered["rule"]["amount_max_cents"], 15000);
    assert_eq!(answered["rule"]["source"], "owner_answer_always");
    assert_eq!(answered["rule"]["created_by"], owner_id.to_string());
    assert_eq!(answered["rule"]["provenance"]["business_context_id"], q_id.to_string());
    assert_eq!(answered["rule"]["segments"][0]["segment_name"], "Oak St");

    // Asking a second question about Maple Janitorial and trying to answer with a conflicting account refuses!
    let tx3 = insert_txn(
        &app,
        c,
        conn_id,
        feed_id,
        "mj-3",
        "2026-02-20",
        -13500,
        Some("MAPLE JANITORIAL #12"),
        t0,
    )
    .await;
    let asked2 = TestApp::ok(
        app.run(
            &agent,
            c,
            "business_context.ask",
            json!({
                "context_key": "merchant:maple-janitorial:override",
                "question": "Should this Maple Janitorial charge go to Software instead?",
                "why_it_matters": "Checking whether this is a different service.",
                "resources": [
                    { "type": "transaction", "id": tx3.to_string(), "label": "MAPLE JANITORIAL #12" }
                ]
            }),
        )
        .await,
    );
    let q2_id = Uuid::parse_str(asked2["context_id"].as_str().unwrap()).unwrap();

    let (status, err_body) = conflict_error(
        app.run(
            &owner,
            c,
            "business_context.answer",
            json!({
                "id": q2_id,
                "answer": "Code to Software.",
                "always_do_this": true,
                "rule": { "category_account_id": software }
            }),
        )
        .await,
    );
    assert_eq!(status, axum::http::StatusCode::CONFLICT);
    assert_eq!(err_body["error"]["code"], "rule_conflict");
    assert_eq!(err_body["error"]["conflicts"][0]["rule_id"], answered["rule"]["id"]);

    // Question 2 stays pending after conflict refusal.
    let pending = TestApp::ok(
        app.run(&owner, c, "business_context.list", json!({ "status": "pending" }))
            .await,
    );
    assert_eq!(pending["contexts"].as_array().unwrap().len(), 1);
    assert_eq!(pending["contexts"][0]["id"], q2_id.to_string());
}

// ── 3. Per-company playbook (read view, source links, versioning, history) ────

#[tokio::test]
async fn playbook_gathers_rulings_rules_and_policies_with_source_links_and_versioned_history() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Alice Owner").await;
    let c1 = app.company(&owner).await;
    let c2 = app.company(&owner).await;
    let (read_agent, _) = app.agent(c1, &owner, &[Permission::Read]).await;

    let t0 = Utc.with_ymd_and_hms(2026, 4, 1, 9, 0, 0).unwrap();
    app.set_now(t0);

    // Initial playbook: version 0, default automation policies present, empty history.
    let pb0 = TestApp::ok(app.run(&read_agent, c1, "business_context.playbook", empty()).await);
    assert_eq!(pb0["version"], 0);
    let sha0 = pb0["version_sha256"].as_str().unwrap().to_owned();
    assert_eq!(sha0.len(), 64);
    assert!(pb0["history"].as_array().unwrap().is_empty());
    assert!(pb0["document"].as_str().unwrap().contains("## Automation Policies"));

    // 1. Add an owner ruling (tax topic) -> version 1, digest changes, source link matches.
    app.set_now(t0 + Duration::minutes(10));
    let r1 = TestApp::ok(
        app.run(
            &owner,
            c1,
            "business_context.create",
            json!({
                "context_key": "tax:meals:treatment",
                "title": "Team meals",
                "question": "How should team meal expenses be tracked for tax?",
                "answer": "Track client meals separately from 100% deductible office snacks."
            }),
        )
        .await,
    );
    let r1_id = r1["context"]["id"].as_str().unwrap().to_owned();

    let pb1 = TestApp::ok(app.run(&read_agent, c1, "business_context.playbook", empty()).await);
    assert_eq!(pb1["version"], 1);
    let sha1 = pb1["version_sha256"].as_str().unwrap().to_owned();
    assert_ne!(sha1, sha0);
    let tax_section = pb1["sections"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["topic"] == "tax")
        .expect("tax section");
    assert_eq!(tax_section["title"], "Tax");
    assert_eq!(tax_section["lines"].as_array().unwrap().len(), 1);
    assert_eq!(tax_section["lines"][0]["source"]["kind"], "business_context");
    assert_eq!(tax_section["lines"][0]["source"]["id"], r1_id);
    assert_eq!(tax_section["lines"][0]["source"]["version"], 1);
    assert!(
        tax_section["lines"][0]["sentence"]
            .as_str()
            .unwrap()
            .contains("Team meals")
    );

    // 2. Supersede the owner ruling -> version 2, active ruling is v2, history has both v1 and v2.
    app.set_now(t0 + Duration::minutes(20));
    let r2 = TestApp::ok(
        app.run(
            &owner,
            c1,
            "business_context.create",
            json!({
                "context_key": "tax:meals:treatment",
                "title": "Team meals",
                "question": "How should team meal expenses be tracked for tax?",
                "answer": "Code all restaurant meals to Meals & Entertainment (50% deductible)."
            }),
        )
        .await,
    );
    let r2_id = r2["context"]["id"].as_str().unwrap().to_owned();

    let pb2 = TestApp::ok(app.run(&owner, c1, "business_context.playbook", empty()).await);
    assert_eq!(pb2["version"], 2);
    let sha2 = pb2["version_sha256"].as_str().unwrap().to_owned();
    assert_ne!(sha2, sha1);
    let tax_section2 = pb2["sections"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["topic"] == "tax")
        .unwrap();
    assert_eq!(tax_section2["lines"].as_array().unwrap().len(), 1);
    assert_eq!(tax_section2["lines"][0]["source"]["id"], r2_id);
    assert_eq!(tax_section2["lines"][0]["source"]["version"], 2);

    // 3. Enable segmentation and add a categorization rule (with segment & amount range) -> version 4, digest changes.
    app.set_now(t0 + Duration::minutes(25));
    TestApp::ok(
        app.run(&owner, c1, "settings.update", json!({ "segmentation_enabled": true }))
            .await,
    );
    app.set_now(t0 + Duration::minutes(30));
    let software = create_account(
        &app,
        &owner,
        c1,
        json!({ "number": "5010", "name": "Software", "account_type": "expense" }),
    )
    .await;
    let dept_type = create_segment_type(&app, &owner, c1, "Department", "dept").await;
    let eng_seg = create_segment(&app, &owner, c1, dept_type, "Engineering", "eng").await;
    let created_rule = TestApp::ok(
        app.run(
            &owner,
            c1,
            "rule.create",
            json!({
                "name": "Acme Cloud",
                "description_pattern": "ACME CLOUD",
                "rule_action": "categorize",
                "category_account_id": software,
                "amount_match": "between",
                "amount_value_cents": 2000,
                "amount_max_cents": 8000,
                "segments": [{ "segment_type_id": dept_type, "segment_id": eng_seg }],
                "auto_apply": true
            }),
        )
        .await,
    );
    let rule_id = created_rule["rule"]["id"].as_str().unwrap().to_owned();
    let v1_id = created_rule["version"]["id"].as_str().unwrap().to_owned();

    let pb3 = TestApp::ok(app.run(&owner, c1, "business_context.playbook", empty()).await);
    assert_eq!(pb3["version"], 4);
    let sha3 = pb3["version_sha256"].as_str().unwrap().to_owned();
    assert_ne!(sha3, sha2);
    let cat_section = pb3["sections"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["topic"] == "categorization")
        .expect("categorization section");
    let rule_line = &cat_section["lines"][0];
    assert_eq!(rule_line["source"]["kind"], "categorization_rule");
    assert_eq!(rule_line["source"]["id"], rule_id);
    assert_eq!(rule_line["source"]["version"], 1);
    assert_eq!(rule_line["source"]["version_id"], v1_id);
    let rule_sentence = rule_line["sentence"].as_str().unwrap();
    assert!(rule_sentence.contains("ACME CLOUD"), "{rule_sentence}");
    assert!(rule_sentence.contains("$20.00"), "{rule_sentence}");
    assert!(rule_sentence.contains("$80.00"), "{rule_sentence}");
    assert!(rule_sentence.contains("5010 Software"), "{rule_sentence}");
    assert!(rule_sentence.contains("Department: Engineering"), "{rule_sentence}");

    // 4. Update automation policy settings + pause agents -> increments version and changes digest!
    app.set_now(t0 + Duration::minutes(40));
    TestApp::ok(
        app.run(
            &owner,
            c1,
            "settings.update",
            json!({ "autopilot_enabled": false, "transfer_match_window_days": 7 }),
        )
        .await,
    );
    app.set_now(t0 + Duration::minutes(50));
    TestApp::ok(app.run(&owner, c1, "agents.pause", empty()).await);

    let pb4 = TestApp::ok(app.run(&owner, c1, "business_context.playbook", empty()).await);
    assert_eq!(pb4["version"], 6);
    let sha4 = pb4["version_sha256"].as_str().unwrap().to_owned();
    assert_ne!(sha4, sha3);

    let auto_section = pb4["sections"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["topic"] == "automation_policies")
        .unwrap();
    let auto_sentences: Vec<&str> = auto_section["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["sentence"].as_str().unwrap())
        .collect();
    assert!(
        auto_sentences
            .iter()
            .any(|s| s.contains("Nightly autopilot is disabled."))
    );
    assert!(auto_sentences.iter().any(|s| s.contains("within 7 days")));
    assert!(
        auto_sentences
            .iter()
            .any(|s| s.contains("All agents are currently paused by Alice Owner."))
    );

    // Every policy line links to its source record and version.
    for line in auto_section["lines"].as_array().unwrap() {
        let kind = line["source"]["kind"].as_str().unwrap();
        assert!(kind == "company_settings" || kind == "mutation_policy");
        assert!(line["source"]["id"].is_string());
        assert!(line["source"]["version"].is_u64());
    }

    // History is readable newest-first with sequential playbook_version numbers 6..=1.
    let history = pb4["history"].as_array().unwrap();
    assert_eq!(history.len(), 6);
    assert_eq!(history[0]["playbook_version"], 6);
    assert_eq!(history[5]["playbook_version"], 1);
    assert_eq!(history[0]["source"]["kind"], "company_settings");
    assert_eq!(history[2]["source"]["kind"], "categorization_rule");
    assert_eq!(history[4]["source"]["kind"], "business_context");
    assert_eq!(history[4]["source"]["version"], 2);
    assert_eq!(history[5]["source"]["kind"], "business_context");
    assert_eq!(history[5]["source"]["version"], 1);

    // Deactivating the rule removes it from active sections, bumps version to 7, and logs deactivation in history.
    app.set_now(t0 + Duration::minutes(60));
    TestApp::ok(app.run(&owner, c1, "rule.deactivate", json!({ "id": rule_id })).await);
    let pb5 = TestApp::ok(app.run(&owner, c1, "business_context.playbook", empty()).await);
    assert_eq!(pb5["version"], 7);
    assert_ne!(pb5["version_sha256"].as_str().unwrap(), sha4);
    assert!(
        pb5["sections"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["topic"] != "categorization")
    );
    assert!(pb5["history"][0]["summary"].as_str().unwrap().contains("deactivated"));

    // Topic filter returns only matching section while preserving company-wide version & digest.
    let filtered = TestApp::ok(
        app.run(
            &owner,
            c1,
            "business_context.playbook",
            json!({ "topic": "tax", "include_history": false }),
        )
        .await,
    );
    assert_eq!(filtered["version"], pb5["version"]);
    assert_eq!(filtered["version_sha256"], pb5["version_sha256"]);
    assert_eq!(filtered["sections"].as_array().unwrap().len(), 1);
    assert_eq!(filtered["sections"][0]["topic"], "tax");
    assert!(filtered.get("history").is_none());

    // Company RLS isolation: c2 sees none of c1's rulings, rules, or history.
    let pb_c2 = TestApp::ok(app.run(&owner, c2, "business_context.playbook", empty()).await);
    assert_eq!(pb_c2["version"], 0);
    assert!(pb_c2["history"].as_array().unwrap().is_empty());
    assert!(
        pb_c2["sections"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["topic"] == "automation_policies")
    );
}

// ── 4. Proposed playbook lines (agent proposes after answer; person accepts) ──

#[tokio::test]
async fn proposed_playbook_ruling_requires_answered_question_one_line_and_person_acceptance() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Alice Owner").await;
    let owner_id = match owner {
        Actor::Person { person_id } => person_id,
        _ => unreachable!(),
    };
    let viewer = app.person("Bob Viewer").await;
    let c = app.company(&owner).await;
    app.grant(c, &viewer, Role::Viewer).await;
    let (agent, _) = app.agent(c, &owner, &[Permission::Read, Permission::Prepare]).await;

    let t0 = Utc.with_ymd_and_hms(2026, 5, 1, 10, 0, 0).unwrap();
    app.set_now(t0);

    // Agent asks owner a question.
    let asked = TestApp::ok(
        app.run(
            &agent,
            c,
            "business_context.ask",
            json!({
                "context_key": "merchant:cedar-storage:purpose",
                "title": "Cedar Storage rentals",
                "question": "Are Cedar Storage payments for equipment storage or inventory warehousing?",
                "why_it_matters": "Changes whether rent is an operating expense or inventory overhead."
            }),
        )
        .await,
    );
    let q_id = Uuid::parse_str(asked["context_id"].as_str().unwrap()).unwrap();

    // Proposing a playbook ruling BEFORE the person answers is refused.
    assert_eq!(
        code(
            app.run(
                &agent,
                c,
                "proposal.create",
                json!({
                    "kind": "playbook_ruling",
                    "rationale": "Codify owner guidance into the company playbook.",
                    "payload": {
                        "business_context_id": q_id,
                        "ruling": "Code Cedar Storage charges to Equipment Storage Expense."
                    }
                })
            )
            .await
        ),
        "business_context_not_answered"
    );

    // Owner answers the question (memory_scope defaults to once).
    app.set_now(t0 + Duration::minutes(5));
    TestApp::ok(
        app.run(
            &owner,
            c,
            "business_context.answer",
            json!({
                "id": q_id,
                "answer": "We rent unit 4B strictly for field tools and ladders, not resale inventory."
            }),
        )
        .await,
    );

    // Multi-line proposed ruling is refused.
    assert_eq!(
        code(
            app.run(
                &agent,
                c,
                "proposal.create",
                json!({
                    "kind": "playbook_ruling",
                    "rationale": "Codify owner guidance into a concise playbook ruling.",
                    "payload": {
                        "business_context_id": q_id,
                        "ruling": "Code Cedar Storage to Equipment Storage.\nNever capitalize to inventory."
                    }
                })
            )
            .await
        ),
        "ruling_must_be_one_line"
    );

    let pb_before = TestApp::ok(app.run(&owner, c, "business_context.playbook", empty()).await);
    let sha_before = pb_before["version_sha256"].as_str().unwrap().to_owned();
    let ver_before = pb_before["version"].as_u64().unwrap();

    // Agent proposes a valid one-line ruling.
    app.set_now(t0 + Duration::minutes(10));
    let proposed = TestApp::ok(
        app.run(
            &agent,
            c,
            "proposal.create",
            json!({
                "kind": "playbook_ruling",
                "title": "Cedar Storage ruling",
                "rationale": "Owner confirmed Cedar Storage is for field tools, not inventory.",
                "payload": {
                    "business_context_id": q_id,
                    "ruling": "Always code Cedar Storage payments to Equipment Storage Expense (not inventory)."
                }
            }),
        )
        .await,
    );
    let prop_id = Uuid::parse_str(proposed["proposal"]["id"].as_str().unwrap()).unwrap();
    assert_eq!(proposed["proposal"]["status"], "pending");

    // While pending: NOT active in playbook sections/document, version & digest unchanged,
    // and visible under pending_proposed_rulings.
    let pb_pending = TestApp::ok(app.run(&owner, c, "business_context.playbook", empty()).await);
    assert_eq!(pb_pending["version"], ver_before);
    assert_eq!(pb_pending["version_sha256"], sha_before);
    assert!(!pb_pending["document"].as_str().unwrap().contains("Cedar Storage"));
    let pending_list = pb_pending["pending_proposed_rulings"].as_array().unwrap();
    assert_eq!(pending_list.len(), 1);
    assert_eq!(pending_list[0]["proposal_id"], prop_id.to_string());
    assert_eq!(pending_list[0]["source_business_context_id"], q_id.to_string());

    // Agent cannot accept its own proposed ruling (person-only).
    assert_eq!(
        code(app.run(&agent, c, "proposal.approve", json!({ "id": prop_id })).await),
        "person_only"
    );

    // Viewer cannot accept (requires posting permission).
    assert_eq!(
        code(app.run(&viewer, c, "proposal.approve", json!({ "id": prop_id })).await),
        "forbidden"
    );

    // Owner accepts the proposed ruling -> becomes active in the playbook!
    app.set_now(t0 + Duration::minutes(15));
    let accepted = TestApp::ok(app.run(&owner, c, "proposal.approve", json!({ "id": prop_id })).await);
    assert_eq!(accepted["proposal"]["status"], "approved");
    let new_bc_id = accepted["proposal"]["result"]["business_context_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let pb_active = TestApp::ok(app.run(&owner, c, "business_context.playbook", empty()).await);
    assert_eq!(pb_active["version"], ver_before + 1);
    assert_ne!(pb_active["version_sha256"].as_str().unwrap(), sha_before);
    assert!(pb_active["pending_proposed_rulings"].as_array().unwrap().is_empty());
    assert!(
        pb_active["document"]
            .as_str()
            .unwrap()
            .contains("Always code Cedar Storage payments to Equipment Storage Expense (not inventory).")
    );

    let merchants_section = pb_active["sections"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["topic"] == "merchants")
        .expect("merchants section");
    assert_eq!(merchants_section["lines"].as_array().unwrap().len(), 1);
    let src = &merchants_section["lines"][0]["source"];
    assert_eq!(src["kind"], "business_context");
    assert_eq!(src["id"], new_bc_id);
    assert_eq!(src["version"], 1);
    assert_eq!(src["origin_proposal_id"], prop_id.to_string());
    assert_eq!(src["origin_business_context_id"], q_id.to_string());
    assert_eq!(src["decided_by"], owner_id.to_string());
    assert_eq!(src["decided_by_name"], "Alice Owner");

    // Rejecting a second proposed ruling leaves the active playbook untouched.
    let sha_active = pb_active["version_sha256"].as_str().unwrap().to_owned();
    let ver_active = pb_active["version"].as_u64().unwrap();
    let prop2 = TestApp::ok(
        app.run(
            &agent,
            c,
            "proposal.create",
            json!({
                "kind": "playbook_ruling",
                "rationale": "Alternative wording for Cedar Storage ruling.",
                "payload": {
                    "business_context_id": q_id,
                    "ruling": "Code Cedar Storage payments to General Rent instead."
                }
            }),
        )
        .await,
    );
    let prop2_id = prop2["proposal"]["id"].as_str().unwrap().to_owned();
    TestApp::ok(
        app.run(
            &owner,
            c,
            "proposal.reject",
            json!({ "id": prop2_id, "reason": "Keep Equipment Storage Expense." }),
        )
        .await,
    );

    let pb_after_reject = TestApp::ok(app.run(&owner, c, "business_context.playbook", empty()).await);
    assert_eq!(pb_after_reject["version"], ver_active);
    assert_eq!(pb_after_reject["version_sha256"], sha_active);
    assert!(
        !pb_after_reject["document"]
            .as_str()
            .unwrap()
            .contains("General Rent instead")
    );
    assert!(
        pb_after_reject["pending_proposed_rulings"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

// ── Issue #286 Part 4a: "Approve and always do this" past bank row match preview ──

#[tokio::test]
async fn approve_always_do_this_preview_and_commit_report_past_bank_rows_matching_rule() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Pat Owner").await;
    let c = app.company(&owner).await;
    let other_c = app.company(&owner).await;
    app.open_books(&owner, c, "2025-01-01").await;
    app.open_books(&owner, other_c, "2025-01-01").await;

    let bank = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1000", "name": "Operating Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let supplies = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "5300", "name": "Shop Supplies", "account_type": "expense" }),
    )
    .await;
    let other_bank = create_account(
        &app,
        &owner,
        other_c,
        json!({ "number": "1000", "name": "Other Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;

    let (conn_id, feed_id) = setup_csv_feed(&app, &owner, c, bank, "Checking CSV").await;
    let (other_conn, other_feed) = setup_csv_feed(&app, &owner, other_c, other_bank, "Other CSV").await;

    let t0 = Utc.with_ymd_and_hms(2026, 4, 15, 10, 0, 0).unwrap();
    app.set_now(t0);

    // Seed 10 historical categorized rows + 1 ignored row matching "HARBOR FREIGHT" in $40..$60
    // (11 past rows already resolved, plus 2 pending rows in the proposal = 13 total matches).
    let mut expected_newest_ids = Vec::new();
    for day in 1..=10u32 {
        let tid = insert_txn(
            &app,
            c,
            conn_id,
            feed_id,
            &format!("hf-cat-{day}"),
            &format!("2026-03-{day:02}"),
            -(4_000 + i64::from(day) * 100),
            Some(&format!("HARBOR FREIGHT #{day}")),
            t0,
        )
        .await;
        TestApp::ok(
            app.run(
                &owner,
                c,
                "bank_transaction.categorize",
                json!({ "id": tid, "account_id": supplies }),
            )
            .await,
        );
        expected_newest_ids.push(tid);
    }

    let ignored_match = insert_txn(
        &app,
        c,
        conn_id,
        feed_id,
        "hf-ignored",
        "2026-03-15",
        -5_500,
        Some("HARBOR FREIGHT #IGN"),
        t0,
    )
    .await;
    TestApp::ok(
        app.run(&owner, c, "bank_transaction.ignore", json!({ "id": ignored_match }))
            .await,
    );

    // Non-matching rows that the derived rule's own matcher must exclude:
    // 1. Out-of-range amount (-$250 vs derived $40..$60)
    let _out_of_range = insert_txn(
        &app,
        c,
        conn_id,
        feed_id,
        "hf-big",
        "2026-03-20",
        -25_000,
        Some("HARBOR FREIGHT #BIG"),
        t0,
    )
    .await;
    // 2. Different merchant description
    let _other_merchant = insert_txn(
        &app,
        c,
        conn_id,
        feed_id,
        "other-vendor",
        "2026-03-21",
        -5_000,
        Some("MAPLE LUMBER CO"),
        t0,
    )
    .await;
    // 3. Matching row in another company (must be isolated by RLS)
    let _other_company_row = insert_txn(
        &app,
        other_c,
        other_conn,
        other_feed,
        "hf-other-co",
        "2026-03-22",
        -5_000,
        Some("HARBOR FREIGHT #OTHER"),
        t0,
    )
    .await;

    // Two pending rows in the proposal establish the derived range [$40.00, $60.00].
    let prop_tx1 = insert_txn(
        &app,
        c,
        conn_id,
        feed_id,
        "hf-prop-1",
        "2026-04-01",
        -4_000,
        Some("HARBOR FREIGHT #201"),
        t0,
    )
    .await;
    let prop_tx2 = insert_txn(
        &app,
        c,
        conn_id,
        feed_id,
        "hf-prop-2",
        "2026-04-02",
        -6_000,
        Some("HARBOR FREIGHT #202"),
        t0,
    )
    .await;

    let (agent, _) = app.agent(c, &owner, &[Permission::Read, Permission::Prepare]).await;
    let proposed = TestApp::ok(
        app.run(
            &agent,
            c,
            "proposal.create",
            json!({
                "kind": "categorization",
                "title": "Harbor Freight shop supplies",
                "rationale": "Two Harbor Freight purchases for shop supplies.",
                "payload": {
                    "items": [
                        { "transaction_id": prop_tx1, "account_id": supplies },
                        { "transaction_id": prop_tx2, "account_id": supplies }
                    ]
                }
            }),
        )
        .await,
    );
    let proposal_id: Uuid = proposed["proposal"]["id"].as_str().unwrap().parse().unwrap();

    // 1. Approval PREVIEW reports exact historical match count (13) and small newest-first sample (capped at 10)
    //    without persisting the rule or categorizing the rows.
    let preview = TestApp::ok(
        app.preview(
            &owner,
            c,
            "proposal.approve",
            json!({ "id": proposal_id, "always_do_this": true }),
        )
        .await,
    );
    assert_eq!(preview["preview"], true);
    assert_eq!(preview["rule_match_preview"]["matching_count"], 13);
    assert_eq!(preview["rule_match_preview"]["sample_limit"], 10);
    let preview_samples = preview["rule_match_preview"]["sample_transactions"]
        .as_array()
        .unwrap();
    assert_eq!(preview_samples.len(), 10);
    // Newest first: 2026-04-02 (prop_tx2), 2026-04-01 (prop_tx1), 2026-03-15 (ignored_match), 2026-03-10..04
    assert_eq!(preview_samples[0]["id"], prop_tx2.to_string());
    assert_eq!(preview_samples[1]["id"], prop_tx1.to_string());
    assert_eq!(preview_samples[2]["id"], ignored_match.to_string());
    assert_eq!(preview_samples[2]["status"], "ignored");
    assert_eq!(preview_samples[3]["id"], expected_newest_ids[9].to_string());
    assert_eq!(preview_samples[3]["status"], "categorized");

    // Preview rolled back: proposal is still pending and no rule was persisted.
    assert_eq!(
        TestApp::ok(app.run(&owner, c, "proposal.get", json!({ "id": proposal_id })).await)["proposal"]["status"],
        "pending"
    );
    assert!(
        TestApp::ok(app.run(&owner, c, "rule.list", empty()).await)["rules"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    // 2. Approval COMMIT returns the exact same past-row match preview count & sample.
    let approved = TestApp::ok(
        app.run(
            &owner,
            c,
            "proposal.approve",
            json!({ "id": proposal_id, "always_do_this": true }),
        )
        .await,
    );
    assert_eq!(approved["proposal"]["status"], "approved");
    assert_eq!(approved["rule_match_preview"]["matching_count"], 13);
    assert_eq!(approved["rule_match_preview"]["sample_limit"], 10);
    assert_eq!(
        approved["rule_match_preview"]["sample_transactions"]
            .as_array()
            .unwrap()
            .len(),
        10
    );
    assert_eq!(
        approved["rule_match_preview"]["sample_transactions"][0]["id"],
        prop_tx2.to_string()
    );
}

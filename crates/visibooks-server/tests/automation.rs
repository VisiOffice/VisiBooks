mod common;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use chrono::{Duration, NaiveDate, TimeZone, Utc};
use common::{TestApp, code, empty};
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::commands::{self as domain_commands, CommandSpec, RiskTier};
use visibooks_domain::permissions::{Permission, Role};
use visibooks_server::Actor;
use visibooks_server::commands::{self, CommandError, Mode, automation as automation_cmd};
use visibooks_store::bank_transactions::{self, NewImportedTransaction};
use visibooks_store::events::{self, ActorKind, ListEventsFilter, NewEvent};
use visibooks_store::merchant_mappings::{self, ImportMerchantMapping};

fn b64(s: &str) -> String {
    BASE64_STANDARD.encode(s.as_bytes())
}

struct TestAccounts {
    checking_id: Uuid,
    connection_id: Uuid,
    feed_id: Uuid,
    office_id: Uuid,
    groceries_id: Uuid,
    software_id: Uuid,
    loan_liability_id: Uuid,
    loan_interest_id: Uuid,
}

async fn setup_company_with_feed(app: &TestApp, owner: &Actor, open_books: bool) -> (Uuid, TestAccounts) {
    let company = app.company(owner).await;
    if open_books {
        app.open_books(owner, company, "2026-01-01").await;
    }

    let checking = TestApp::ok(
        app.run(
            owner,
            company,
            "account.create",
            json!({ "name": "Operating Checking", "account_type": "asset", "sub_type": "cash" }),
        )
        .await,
    );
    let checking_id = Uuid::parse_str(checking["account"]["id"].as_str().unwrap()).unwrap();

    let office = TestApp::ok(
        app.run(
            owner,
            company,
            "account.create",
            json!({ "name": "Office Supplies", "account_type": "expense" }),
        )
        .await,
    );
    let office_id = Uuid::parse_str(office["account"]["id"].as_str().unwrap()).unwrap();

    let groceries = TestApp::ok(
        app.run(
            owner,
            company,
            "account.create",
            json!({ "name": "Groceries", "account_type": "expense" }),
        )
        .await,
    );
    let groceries_id = Uuid::parse_str(groceries["account"]["id"].as_str().unwrap()).unwrap();

    let software = TestApp::ok(
        app.run(
            owner,
            company,
            "account.create",
            json!({ "name": "Software", "account_type": "expense" }),
        )
        .await,
    );
    let software_id = Uuid::parse_str(software["account"]["id"].as_str().unwrap()).unwrap();

    let loan_liability = TestApp::ok(
        app.run(
            owner,
            company,
            "account.create",
            json!({ "name": "Equipment Loan Payable", "account_type": "liability", "sub_type": "long_term_loan" }),
        )
        .await,
    );
    let loan_liability_id = Uuid::parse_str(loan_liability["account"]["id"].as_str().unwrap()).unwrap();

    let loan_interest = TestApp::ok(
        app.run(
            owner,
            company,
            "account.create",
            json!({ "name": "Interest Expense", "account_type": "expense" }),
        )
        .await,
    );
    let loan_interest_id = Uuid::parse_str(loan_interest["account"]["id"].as_str().unwrap()).unwrap();

    let conn = TestApp::ok(
        app.run(
            owner,
            company,
            "connection.create",
            json!({ "provider": "csv", "account_ids": [checking_id] }),
        )
        .await,
    );
    let connection_id = Uuid::parse_str(conn["connection"]["id"].as_str().unwrap()).unwrap();
    let feed_id = Uuid::parse_str(conn["connection"]["feed_accounts"][0]["id"].as_str().unwrap()).unwrap();

    (
        company,
        TestAccounts {
            checking_id,
            connection_id,
            feed_id,
            office_id,
            groceries_id,
            software_id,
            loan_liability_id,
            loan_interest_id,
        },
    )
}

async fn seed_bank_txn(
    app: &TestApp,
    company: Uuid,
    accts: &TestAccounts,
    external_id: &str,
    posted_on: &str,
    description: &str,
    amount_cents: i64,
) -> Uuid {
    let mut tx = app.store.begin(company).await.unwrap();
    let outcome = bank_transactions::insert_imported(
        &mut tx,
        company,
        &NewImportedTransaction {
            connection_id: accts.connection_id,
            feed_account_id: accts.feed_id,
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

async fn create_active_borrowed_loan(app: &TestApp, owner: &Actor, company: Uuid, accts: &TestAccounts) -> (Uuid, i64) {
    let created = TestApp::ok(
        app.run(
            owner,
            company,
            "loan.create",
            json!({
                "name": "Equipment Term Loan",
                "lender_name": "First Bank",
                "direction": "borrowed",
                "day_count_convention": "thirty_360",
                "principal_minor": 1_200_000,
                "annual_rate_millipercent": 6000,
                "term_months": 12,
                "origination_date": "2026-01-01",
                "first_payment_date": "2026-02-01",
                "liability_account_id": accts.loan_liability_id,
                "interest_account_id": accts.loan_interest_id,
                "cash_account_id": accts.checking_id,
            }),
        )
        .await,
    );
    let loan_id = Uuid::parse_str(created["loan"]["id"].as_str().unwrap()).unwrap();
    let first_payment = created["schedule_periods"][0]["payment_minor"].as_i64().unwrap();
    TestApp::ok(
        app.confirm(owner, company, "loan.activate", json!({ "id": loan_id }))
            .await,
    );
    (loan_id, first_payment)
}

async fn seed_merchant_mapping(
    app: &TestApp,
    company: Uuid,
    normalized_name: &str,
    default_account_id: Uuid,
    use_count: i32,
    override_count: i32,
    confidence_score: f64,
) -> Uuid {
    let mut tx = app.store.begin(company).await.unwrap();
    let (row, _) = merchant_mappings::import_upsert_in_savepoint(
        &mut tx,
        company,
        None,
        ImportMerchantMapping {
            normalized_merchant_name: normalized_name,
            contact_id: None,
            default_account_id: Some(default_account_id),
            use_count,
            override_count,
            confidence_score,
            last_used_at: Some(app.now()),
            last_override_at: None,
            last_auto_applied_at: None,
            created_by_kind: Some(ActorKind::System),
            created_by_id: None,
            last_used_by_kind: Some(ActorKind::System),
            last_used_by_id: None,
            last_override_by_kind: None,
            last_override_by_id: None,
            created_at: app.now(),
            updated_at: app.now(),
        },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    row.id
}

#[tokio::test]
async fn pipeline_precedence_system_attribution_and_exclude_ids() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let Actor::Person { person_id: owner_id } = owner else {
        unreachable!()
    };
    let (company, accts) = setup_company_with_feed(&app, &owner, true).await;

    // Step 3 candidate: active borrowed loan whose first scheduled payment is on 2026-02-01.
    let (loan_id, loan_payment_cents) = create_active_borrowed_loan(&app, &owner, company, &accts).await;

    // Competing auto-apply rule AND eligible merchant mapping that ALSO match the loan payment
    // description — loan scan MUST win before either generic categorizer sees the row.
    TestApp::ok(
        app.run(
            &owner,
            company,
            "rule.create",
            json!({
                "name": "Mortgage catch-all",
                "description_pattern": "equipment loan",
                "rule_action": "categorize",
                "category_account_id": accts.office_id,
                "active": true,
                "auto_apply": true,
            }),
        )
        .await,
    );
    seed_merchant_mapping(&app, company, "EQUIPMENT LOAN PAYMENT", accts.groceries_id, 5, 0, 1.0).await;

    // Two competing active auto-apply rules matching "coffee" — oldest-first MUST win.
    app.set_now(app.now() + Duration::seconds(10));
    TestApp::ok(
        app.run(
            &owner,
            company,
            "rule.create",
            json!({
                "name": "Older Coffee Rule",
                "description_pattern": "coffee",
                "rule_action": "categorize",
                "category_account_id": accts.office_id,
                "active": true,
                "auto_apply": true,
            }),
        )
        .await,
    );
    app.set_now(app.now() + Duration::seconds(10));
    TestApp::ok(
        app.run(
            &owner,
            company,
            "rule.create",
            json!({
                "name": "Newer Coffee Rule",
                "description_pattern": "coffee",
                "rule_action": "categorize",
                "category_account_id": accts.software_id,
                "active": true,
                "auto_apply": true,
            }),
        )
        .await,
    );

    // Non-auto-apply rule and inactive rule must NOT run automatically.
    TestApp::ok(
        app.run(
            &owner,
            company,
            "rule.create",
            json!({
                "name": "Manual Only Rule",
                "description_pattern": "unknown vendor",
                "rule_action": "categorize",
                "category_account_id": accts.software_id,
                "active": true,
                "auto_apply": false,
            }),
        )
        .await,
    );

    // Eligible merchant mapping for Costco (use_count = 3, confidence = 1.0).
    let costco_mapping_id = seed_merchant_mapping(&app, company, "COSTCO WHSE", accts.groceries_id, 3, 0, 1.0).await;

    let loan_txn = seed_bank_txn(
        &app,
        company,
        &accts,
        "txn-loan",
        "2026-02-01",
        "Equipment Loan Payment",
        -loan_payment_cents,
    )
    .await;
    let rule_txn = seed_bank_txn(
        &app,
        company,
        &accts,
        "txn-coffee",
        "2026-02-02",
        "Morning Coffee",
        -650,
    )
    .await;
    let merchant_txn = seed_bank_txn(
        &app,
        company,
        &accts,
        "txn-costco",
        "2026-02-03",
        "COSTCO WHSE #123",
        -8_000,
    )
    .await;
    let excluded_txn = seed_bank_txn(
        &app,
        company,
        &accts,
        "txn-excluded",
        "2026-02-04",
        "COSTCO WHSE #456",
        -4_500,
    )
    .await;
    let unmatched_txn = seed_bank_txn(
        &app,
        company,
        &accts,
        "txn-unknown",
        "2026-02-05",
        "Random Unknown Vendor",
        -2_200,
    )
    .await;

    app.set_now(Utc.with_ymd_and_hms(2026, 2, 10, 9, 0, 0).unwrap());
    let run_at = app.now();

    let res = TestApp::ok(
        app.run(
            &owner,
            company,
            "automation.run",
            json!({
                "exclude_ids": [excluded_txn],
                "imported_count": 5,
            }),
        )
        .await,
    );

    assert_eq!(res["loan_matched"], 1);
    assert_eq!(res["auto_applied"], 1);
    assert_eq!(res["merchant_applied"], 1);
    assert_eq!(res["transfer_matches"], 0);
    assert_eq!(res["check_matched"], 0);
    assert_eq!(res["stripe_payout_matched"], 0);
    assert_eq!(res["pending_count"], 2);
    assert_eq!(res["auto_handled_pct"], 60.0);
    assert_eq!(res["failures"], json!([]));

    // Loan row was claimed as matched by the loan scan (NOT categorized to Office Supplies).
    let loan_detail = TestApp::ok(
        app.run(&owner, company, "bank_transaction.get", json!({ "id": loan_txn }))
            .await,
    );
    assert_eq!(loan_detail["transaction"]["status"], "matched");
    assert_eq!(loan_detail["postings"][0]["created_by_kind"], "system");
    assert_eq!(loan_detail["postings"][0]["created_by_id"], Value::Null);
    let loan_view = TestApp::ok(app.run(&owner, company, "loan.get", json!({ "id": loan_id })).await);
    assert_eq!(loan_view["payments"].as_array().unwrap().len(), 1);
    assert_eq!(
        loan_view["payments"][0]["imported_transaction_id"],
        loan_txn.to_string()
    );

    // Coffee row was categorized by the OLDER rule (Office Supplies), attributed to system.
    let rule_detail = TestApp::ok(
        app.run(&owner, company, "bank_transaction.get", json!({ "id": rule_txn }))
            .await,
    );
    assert_eq!(rule_detail["transaction"]["status"], "categorized");
    assert_eq!(rule_detail["postings"][0]["created_by_kind"], "system");
    assert_eq!(rule_detail["postings"][0]["created_by_id"], Value::Null);
    let rule_je = TestApp::ok(
        app.run(
            &owner,
            company,
            "journal.get",
            json!({ "id": rule_detail["transaction"]["journal_entry_id"] }),
        )
        .await,
    );
    assert_eq!(rule_je["journal_entry"]["created_by"], Value::Null);
    assert_eq!(rule_je["journal_entry"]["posted_by"], Value::Null);
    let rule_je_accounts: Vec<&str> = rule_je["journal_entry"]["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["account_id"].as_str().unwrap())
        .collect();
    assert!(rule_je_accounts.contains(&accts.office_id.to_string().as_str()));
    assert!(!rule_je_accounts.contains(&accts.software_id.to_string().as_str()));

    // Costco row was categorized by the merchant mapping with learn_merchant_memory: false.
    let merchant_detail = TestApp::ok(
        app.run(&owner, company, "bank_transaction.get", json!({ "id": merchant_txn }))
            .await,
    );
    assert_eq!(merchant_detail["transaction"]["status"], "categorized");
    assert_eq!(merchant_detail["postings"][0]["created_by_kind"], "system");
    assert_eq!(merchant_detail["postings"][0]["created_by_id"], Value::Null);
    assert_eq!(merchant_detail["postings"][0]["rule_type"], "merchant_mapping");
    assert_eq!(merchant_detail["postings"][0]["rule_id"], costco_mapping_id.to_string());
    let mapping_after = TestApp::ok(
        app.run(
            &owner,
            company,
            "merchant_mapping.get",
            json!({ "id": costco_mapping_id }),
        )
        .await,
    );
    // use_count did NOT increment (learn_merchant_memory: false), while last_auto_applied_at WAS stamped.
    assert_eq!(mapping_after["merchant_mapping"]["use_count"], 3);
    assert_eq!(mapping_after["merchant_mapping"]["last_auto_applied_at"], json!(run_at));

    // Excluded and unmatched rows stayed pending.
    for id in [excluded_txn, unmatched_txn] {
        let detail = TestApp::ok(
            app.run(&owner, company, "bank_transaction.get", json!({ "id": id }))
                .await,
        );
        assert_eq!(detail["transaction"]["status"], "pending");
    }

    // Verify events: both automation.run_completed and import_completed are attributed to `system`,
    // never to the first member, while recording triggered_by_kind/id.
    let mut tx = app.store.begin(company).await.unwrap();
    let import_events = events::list(
        &mut tx,
        ListEventsFilter {
            kind: Some("import_completed"),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let run_events = events::list(
        &mut tx,
        ListEventsFilter {
            kind: Some("automation.run_completed"),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    assert_eq!(import_events.events.len(), 1);
    let ie = &import_events.events[0];
    assert_eq!(ie.actor_kind, "system");
    assert_eq!(ie.actor_id, None);
    assert_eq!(ie.payload["imported_count"], 5);
    assert_eq!(ie.payload["loan_matched"], 1);
    assert_eq!(ie.payload["auto_applied"], 1);
    assert_eq!(ie.payload["merchant_applied"], 1);
    assert_eq!(ie.payload["pending_count"], 2);
    assert_eq!(ie.payload["auto_handled_pct"], 60.0);
    assert_eq!(ie.payload["triggered_by_kind"], "person");
    assert_eq!(ie.payload["triggered_by_id"], owner_id.to_string());

    assert_eq!(run_events.events.len(), 1);
    assert_eq!(run_events.events[0].actor_kind, "system");
    assert_eq!(run_events.events[0].actor_id, None);
}

#[tokio::test]
async fn scoped_only_ids_leaves_existing_backlog_alone_and_respects_imported_count_zero() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let (company, accts) = setup_company_with_feed(&app, &owner, true).await;

    seed_merchant_mapping(&app, company, "COSTCO WHSE", accts.groceries_id, 3, 0, 1.0).await;

    let old_backlog = seed_bank_txn(&app, company, &accts, "old-1", "2026-01-10", "COSTCO WHSE #123", -8_000).await;
    let fresh_row = seed_bank_txn(
        &app,
        company,
        &accts,
        "fresh-1",
        "2026-02-02",
        "COSTCO WHSE #123",
        -8_000,
    )
    .await;

    // Empty only_ids touches nothing and emits no import_completed when imported_count == 0.
    let empty_run = TestApp::ok(
        app.run(
            &owner,
            company,
            "automation.run",
            json!({ "only_ids": [], "imported_count": 0 }),
        )
        .await,
    );
    assert_eq!(empty_run["merchant_applied"], 0);
    assert_eq!(empty_run["pending_count"], 2);

    // Scoped run with only_ids: [fresh_row] categorizes only fresh_row, leaving old_backlog pending.
    let scoped = TestApp::ok(
        app.run(
            &owner,
            company,
            "automation.run",
            json!({ "only_ids": [fresh_row], "imported_count": 1 }),
        )
        .await,
    );
    assert_eq!(scoped["merchant_applied"], 1);
    assert_eq!(scoped["pending_count"], 1);
    assert_eq!(scoped["auto_handled_pct"], 100.0);

    let fresh_detail = TestApp::ok(
        app.run(&owner, company, "bank_transaction.get", json!({ "id": fresh_row }))
            .await,
    );
    assert_eq!(fresh_detail["transaction"]["status"], "categorized");

    let old_detail = TestApp::ok(
        app.run(&owner, company, "bank_transaction.get", json!({ "id": old_backlog }))
            .await,
    );
    assert_eq!(old_detail["transaction"]["status"], "pending");

    // Only ONE import_completed event was emitted (the imported_count: 0 run emitted none).
    let mut tx = app.store.begin(company).await.unwrap();
    let import_events = events::list(
        &mut tx,
        ListEventsFilter {
            kind: Some("import_completed"),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(import_events.events.len(), 1);
    assert_eq!(import_events.events[0].payload["imported_count"], 1);
}

#[tokio::test]
async fn merchant_mapping_eligibility_and_aggregator_guard_enforced() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let (company, accts) = setup_company_with_feed(&app, &owner, true).await;

    // Aggregator with short history (use_count = 2 < 5): NOT eligible.
    seed_merchant_mapping(&app, company, "AMAZON MKTPL", accts.office_id, 2, 0, 1.0).await;
    // Aggregator with long history (use_count = 5 >= 5): ELIGIBLE.
    seed_merchant_mapping(&app, company, "PAYPAL", accts.software_id, 5, 0, 1.0).await;
    // Contactless single-use mapping (use_count = 1 < 2): NOT eligible.
    seed_merchant_mapping(&app, company, "ONE TIME SHOP", accts.office_id, 1, 0, 1.0).await;
    // Low-confidence mapping (0.8 < 0.9): NOT eligible.
    seed_merchant_mapping(&app, company, "LOW CONF SHOP", accts.office_id, 4, 0, 0.8).await;
    // High override rate (1 / 3 = 33.3% > 30%): NOT eligible.
    seed_merchant_mapping(&app, company, "NOISY SHOP", accts.office_id, 2, 1, 1.0).await;

    let amazon_txn = seed_bank_txn(
        &app,
        company,
        &accts,
        "agg-short",
        "2026-02-01",
        "AMAZON MKTPL*AB12",
        -2_500,
    )
    .await;
    let paypal_txn = seed_bank_txn(
        &app,
        company,
        &accts,
        "agg-long",
        "2026-02-02",
        "PAYPAL *HOSTING",
        -1_900,
    )
    .await;
    let single_use_txn = seed_bank_txn(&app, company, &accts, "single", "2026-02-03", "One Time Shop", -1_000).await;
    let low_conf_txn = seed_bank_txn(&app, company, &accts, "lowconf", "2026-02-04", "Low Conf Shop", -1_000).await;
    let noisy_txn = seed_bank_txn(&app, company, &accts, "noisy", "2026-02-05", "Noisy Shop", -1_000).await;

    let res = TestApp::ok(app.run(&owner, company, "automation.run", empty()).await);
    assert_eq!(res["merchant_applied"], 1);
    assert_eq!(res["pending_count"], 4);

    let paypal_detail = TestApp::ok(
        app.run(&owner, company, "bank_transaction.get", json!({ "id": paypal_txn }))
            .await,
    );
    assert_eq!(paypal_detail["transaction"]["status"], "categorized");

    for pending_id in [amazon_txn, single_use_txn, low_conf_txn, noisy_txn] {
        let d = TestApp::ok(
            app.run(&owner, company, "bank_transaction.get", json!({ "id": pending_id }))
                .await,
        );
        assert_eq!(d["transaction"]["status"], "pending");
    }
}

#[tokio::test]
async fn closed_period_skips_locked_rows_without_failing_open_period_rows() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let (company, accts) = setup_company_with_feed(&app, &owner, true).await;

    // Close January 2026 (auto-created by open_books("2026-01-01")).
    let periods = TestApp::ok(app.run(&owner, company, "period.list", empty()).await);
    let jan_id = Uuid::parse_str(periods["periods"][0]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(app.run(&owner, company, "period.close", json!({ "id": jan_id })).await);

    TestApp::ok(
        app.run(
            &owner,
            company,
            "rule.create",
            json!({
                "name": "Office rule",
                "description_pattern": "staples",
                "rule_action": "categorize",
                "category_account_id": accts.office_id,
                "active": true,
                "auto_apply": true,
            }),
        )
        .await,
    );
    seed_merchant_mapping(&app, company, "COSTCO WHSE", accts.groceries_id, 3, 0, 1.0).await;

    let jan_rule = seed_bank_txn(&app, company, &accts, "jr", "2026-01-20", "Staples #1", -1_500).await;
    let feb_rule = seed_bank_txn(&app, company, &accts, "fr", "2026-02-20", "Staples #2", -1_500).await;
    let jan_merch = seed_bank_txn(&app, company, &accts, "jm", "2026-01-21", "COSTCO WHSE #1", -5_000).await;
    let feb_merch = seed_bank_txn(&app, company, &accts, "fm", "2026-02-21", "COSTCO WHSE #2", -5_000).await;

    let res = TestApp::ok(app.run(&owner, company, "automation.run", empty()).await);
    assert_eq!(res["auto_applied"], 1);
    assert_eq!(res["merchant_applied"], 1);
    assert_eq!(res["pending_count"], 2);

    let failures = res["failures"].as_array().unwrap();
    assert_eq!(failures.len(), 2);
    assert!(failures.iter().all(|f| f["code"] == "period_locked"));

    for locked_id in [jan_rule, jan_merch] {
        let d = TestApp::ok(
            app.run(&owner, company, "bank_transaction.get", json!({ "id": locked_id }))
                .await,
        );
        assert_eq!(d["transaction"]["status"], "pending");
    }
    for open_id in [feb_rule, feb_merch] {
        let d = TestApp::ok(
            app.run(&owner, company, "bank_transaction.get", json!({ "id": open_id }))
                .await,
        );
        assert_eq!(d["transaction"]["status"], "categorized");
    }
}

#[tokio::test]
async fn feed_csv_upload_confirm_runs_automation_and_isolates_failures() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let (company, accts) = setup_company_with_feed(&app, &owner, true).await;
    let (agent_prep, _) = app
        .agent(company, &owner, &[Permission::Read, Permission::Prepare])
        .await;

    let (_loan_id, loan_payment_cents) = create_active_borrowed_loan(&app, &owner, company, &accts).await;
    TestApp::ok(
        app.run(
            &owner,
            company,
            "rule.create",
            json!({
                "name": "AWS Rule",
                "description_pattern": "amazon web services",
                "rule_action": "categorize",
                "category_account_id": accts.software_id,
                "active": true,
                "auto_apply": true,
            }),
        )
        .await,
    );
    seed_merchant_mapping(&app, company, "COSTCO WHSE", accts.groceries_id, 3, 0, 1.0).await;

    let loan_dollars = format!("-{}.{:02}", loan_payment_cents / 100, loan_payment_cents % 100);
    let csv = format!(
        "Date,Description,Amount\n\
         2026-02-01,Equipment Loan AutoDebit,{loan_dollars}\n\
         2026-02-02,Amazon Web Services,-45.00\n\
         2026-02-03,COSTCO WHSE #777,-80.00\n\
         2026-02-04,Mystery Vendor,-12.34\n"
    );

    // Even when an agent with only `Prepare` scope confirms the CSV upload,
    // post-import automation runs as `Actor::System` and succeeds cleanly.
    let preview = TestApp::ok(
        app.run(
            &agent_prep,
            company,
            "feed_csv_upload.preview",
            json!({
                "feed_account_id": accts.feed_id,
                "filename": "feb.csv",
                "content_base64": b64(&csv),
            }),
        )
        .await,
    );
    let upload_id = Uuid::parse_str(preview["feed_csv_upload_id"].as_str().unwrap()).unwrap();

    let confirmed = TestApp::ok(
        app.run(
            &agent_prep,
            company,
            "feed_csv_upload.confirm",
            json!({ "id": upload_id, "row_indices": [0, 1, 2, 3] }),
        )
        .await,
    );

    assert_eq!(confirmed["imported_count"], 4);
    assert_eq!(confirmed["loan_matched"], 1);
    assert_eq!(confirmed["auto_applied"], 1);
    assert_eq!(confirmed["merchant_applied"], 1);
    assert_eq!(confirmed["pending_count"], 1);
    assert_eq!(confirmed["post_import_failed"], false);
    assert!(confirmed["automation_run_id"].as_str().is_some());

    // Verify `import_completed` event recorded with system actor and source upload id.
    let mut tx = app.store.begin(company).await.unwrap();
    let import_events = events::list(
        &mut tx,
        ListEventsFilter {
            kind: Some("import_completed"),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(import_events.events.len(), 1);
    assert_eq!(import_events.events[0].actor_kind, "system");
    assert_eq!(import_events.events[0].entity_id, Some(upload_id));
    assert_eq!(import_events.events[0].payload["auto_handled_pct"], 75.0);

    // Failure isolation inside a real DB transaction: a failing post-import callback
    // rolls back its own savepoint writes, commits the outer import, records
    // `automation.post_import_failed`, and returns `failed: true`.
    static SYNTHETIC_SPEC: CommandSpec = CommandSpec {
        name: "feed_csv_upload.confirm",
        summary: "Synthetic import failure-isolation test.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: domain_commands::NO_INPUT,
    };

    let fake_upload_id = Uuid::now_v7();
    let conn_id = accts.connection_id;
    let feed_id = accts.feed_id;
    let outcome_json = TestApp::ok(
        commands::run_spec(
            &app.state,
            &owner,
            company,
            &SYNTHETIC_SPEC,
            empty(),
            Mode::Commit { confirm_token: None },
            move |cx, _| {
                Box::pin(async move {
                    // Outer import inserts a row and emits confirmed event.
                    let inserted = bank_transactions::insert_imported(
                        &mut cx.tx,
                        cx.company_id,
                        &NewImportedTransaction {
                            connection_id: conn_id,
                            feed_account_id: feed_id,
                            external_id: "isolated-survives",
                            posted_on: NaiveDate::from_ymd_opt(2026, 2, 15).unwrap(),
                            description: Some("Survives Failure"),
                            amount: Cents(-999),
                            currency: "USD",
                            raw_payload: &json!({}),
                            memo: None,
                            contact_id: None,
                            batch_ref: None,
                        },
                        cx.now,
                    )
                    .await
                    .unwrap()
                    .into_transaction();

                    let txn_id = inserted.id;
                    let hook = automation_cmd::run_post_import_isolated_with(
                        cx,
                        Some(fake_upload_id),
                        "feed_csv_upload.confirm",
                        1,
                        move |cx| {
                            Box::pin(async move {
                                // Mutate inside savepoint, then fail — savepoint MUST roll back this mutation!
                                bank_transactions::set_ignored(&mut cx.tx, txn_id, cx.now)
                                    .await
                                    .unwrap();
                                Err(CommandError::Internal(anyhow::anyhow!("simulated automation boom")))
                            })
                        },
                    )
                    .await;

                    Ok(json!({
                        "imported_id": txn_id,
                        "post_import_failed": hook.failed,
                    }))
                })
            },
        )
        .await,
    );

    assert_eq!(outcome_json["post_import_failed"], true);
    let survived_id = Uuid::parse_str(outcome_json["imported_id"].as_str().unwrap()).unwrap();
    // Row survived AND remained `pending` (the `set_ignored` inside the failed savepoint rolled back!).
    let survived = TestApp::ok(
        app.run(&owner, company, "bank_transaction.get", json!({ "id": survived_id }))
            .await,
    );
    assert_eq!(survived["transaction"]["status"], "pending");

    // `automation.post_import_failed` event was recorded in the event log under system actor.
    let mut tx = app.store.begin(company).await.unwrap();
    let failed_events = events::list(
        &mut tx,
        ListEventsFilter {
            kind: Some("automation.post_import_failed"),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(failed_events.events.len(), 1);
    assert_eq!(failed_events.events[0].actor_kind, "system");
    assert_eq!(failed_events.events[0].entity_id, Some(fake_upload_id));
    assert_eq!(failed_events.events[0].payload["error_code"], "internal");
    assert!(
        failed_events.events[0].payload["error"]
            .as_str()
            .unwrap()
            .contains("simulated automation boom")
    );
}

#[tokio::test]
async fn autopilot_sweeps_backlog_skips_kept_elsewhere_and_unopened_and_enforces_permissions() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let accountant = app.person("Accountant").await;
    let viewer = app.person("Viewer").await;

    // 1. Backlog row arrived before rule existed -> autopilot sweeps backlog under Actor::System.
    let (company, accts) = setup_company_with_feed(&app, &owner, true).await;
    app.grant(company, &accountant, Role::Accountant).await;
    app.grant(company, &viewer, Role::Viewer).await;
    let (agent_full, _) = app
        .agent(
            company,
            &owner,
            &[Permission::Read, Permission::Prepare, Permission::Post],
        )
        .await;

    let old_row = seed_bank_txn(
        &app,
        company,
        &accts,
        "old-aws",
        "2026-01-15",
        "Amazon Web Services",
        -3_876,
    )
    .await;

    TestApp::ok(
        app.run(
            &owner,
            company,
            "rule.create",
            json!({
                "name": "AWS",
                "description_pattern": "Amazon Web Services",
                "rule_action": "categorize",
                "category_account_id": accts.software_id,
                "active": true,
                "auto_apply": true,
            }),
        )
        .await,
    );

    TestApp::ok(
        app.run(
            &owner,
            company,
            "settings.update",
            json!({ "autopilot_enabled": true }),
        )
        .await,
    );

    // Preview rolls back cleanly without categorizing old_row.
    let preview = TestApp::ok(
        app.preview(&Actor::System, company, "automation.autopilot", empty())
            .await,
    );
    assert_eq!(preview["preview"], true);
    assert_eq!(preview["processed"]["auto_applied"], 1);
    let still_pending = TestApp::ok(
        app.run(&owner, company, "bank_transaction.get", json!({ "id": old_row }))
            .await,
    );
    assert_eq!(still_pending["transaction"]["status"], "pending");

    // Permissions: Viewer refused with forbidden; Agent refused with mutation_not_authorized.
    assert_eq!(
        code(app.run(&viewer, company, "automation.autopilot", empty()).await),
        "forbidden"
    );
    assert_eq!(
        code(app.run(&viewer, company, "automation.run", empty()).await),
        "forbidden"
    );
    assert_eq!(
        code(app.run(&agent_full, company, "automation.autopilot", empty()).await),
        "mutation_not_authorized"
    );
    assert_eq!(
        code(app.run(&agent_full, company, "automation.run", empty()).await),
        "mutation_not_authorized"
    );
    // Both Viewer and Agent CAN read automation.stats.
    TestApp::ok(app.run(&viewer, company, "automation.stats", empty()).await);
    TestApp::ok(app.run(&agent_full, company, "automation.stats", empty()).await);

    // Commit autopilot as Actor::System (as a nightly scheduler does).
    let res = TestApp::ok(app.run(&Actor::System, company, "automation.autopilot", empty()).await);
    assert_eq!(res["skipped"], false);
    assert_eq!(res["transfers_confirmed"], 0);
    assert_eq!(res["clearing_settled"], 0);
    assert_eq!(res["processed"]["auto_applied"], 1);
    assert_eq!(res["pending_count"], 0);

    let after = TestApp::ok(
        app.run(&owner, company, "bank_transaction.get", json!({ "id": old_row }))
            .await,
    );
    assert_eq!(after["transaction"]["status"], "categorized");
    assert_eq!(after["postings"][0]["created_by_kind"], "system");
    assert_eq!(after["postings"][0]["created_by_id"], Value::Null);

    // Autopilot does NOT emit a spurious `import_completed` event, and DOES emit `automation.autopilot_completed`.
    let mut tx = app.store.begin(company).await.unwrap();
    let import_events = events::list(
        &mut tx,
        ListEventsFilter {
            kind: Some("import_completed"),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let autopilot_events = events::list(
        &mut tx,
        ListEventsFilter {
            kind: Some("automation.autopilot_completed"),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(import_events.events.len(), 0);
    assert_eq!(autopilot_events.events.len(), 1);
    assert_eq!(autopilot_events.events[0].actor_kind, "system");

    // Accountant can also manually trigger autopilot.
    let manual = TestApp::ok(app.run(&accountant, company, "automation.autopilot", empty()).await);
    assert_eq!(manual["skipped"], false);

    // 2. Company with books_kept_elsewhere = true is skipped cleanly.
    TestApp::ok(
        app.run(
            &owner,
            company,
            "settings.update",
            json!({ "books_kept_elsewhere": true }),
        )
        .await,
    );
    let kept_elsewhere_row = seed_bank_txn(
        &app,
        company,
        &accts,
        "elsewhere-aws",
        "2026-02-15",
        "Amazon Web Services",
        -1_000,
    )
    .await;
    let skipped = TestApp::ok(app.run(&Actor::System, company, "automation.autopilot", empty()).await);
    assert_eq!(skipped["skipped"], true);
    assert_eq!(skipped["skip_reason"], "books_kept_elsewhere");
    assert_eq!(skipped["processed"], Value::Null);
    let untouched = TestApp::ok(
        app.run(
            &owner,
            company,
            "bank_transaction.get",
            json!({ "id": kept_elsewhere_row }),
        )
        .await,
    );
    assert_eq!(untouched["transaction"]["status"], "pending");

    // 3. Company without ledger_start_date is skipped cleanly.
    let (unopened_company, unopened_accts) = setup_company_with_feed(&app, &owner, false).await;
    let unopened_row = seed_bank_txn(
        &app,
        unopened_company,
        &unopened_accts,
        "unopened-1",
        "2026-02-01",
        "Ignore Me",
        -500,
    )
    .await;
    TestApp::ok(
        app.run(
            &owner,
            unopened_company,
            "rule.create",
            json!({
                "name": "Ignore rule",
                "description_pattern": "ignore me",
                "rule_action": "ignore",
                "active": true,
                "auto_apply": true,
            }),
        )
        .await,
    );
    let skipped_unopened = TestApp::ok(
        app.run(&Actor::System, unopened_company, "automation.autopilot", empty())
            .await,
    );
    assert_eq!(skipped_unopened["skipped"], true);
    assert_eq!(skipped_unopened["skip_reason"], "ledger_start_date_missing");
    let unopened_detail = TestApp::ok(
        app.run(
            &owner,
            unopened_company,
            "bank_transaction.get",
            json!({ "id": unopened_row }),
        )
        .await,
    );
    assert_eq!(unopened_detail["transaction"]["status"], "pending");
}

#[tokio::test]
async fn automation_stats_aggregates_windows_inbox_zero_rails_events_and_rls() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let (company_a, accts_a) = setup_company_with_feed(&app, &owner, true).await;
    let (company_b, _accts_b) = setup_company_with_feed(&app, &owner, true).await;

    let base_now = Utc.with_ymd_and_hms(2026, 4, 15, 12, 0, 0).unwrap();
    app.set_now(base_now);

    // Empty company returns zeros and nulls.
    let empty_stats = TestApp::ok(app.run(&owner, company_a, "automation.stats", empty()).await);
    assert_eq!(
        empty_stats,
        json!({
            "last_30d": { "imports": 0, "imported": 0, "auto_applied": 0, "merchant_applied": 0, "avg_auto_pct": 0.0 },
            "all_time": { "imports": 0, "imported": 0, "auto_applied": 0, "merchant_applied": 0, "avg_auto_pct": 0.0 },
            "current": { "pending_count": 0, "total_transactions": 0, "auto_handled_pct": 0.0 },
            "last_inbox_zero_at": null,
            "last_import_at": null,
        })
    );

    // 1. Seed a historic Rails-imported `import_completed` event 45 days ago (outside 30d window).
    // Uses the exact Rails payload shape imported by `EventsImporter` (no `command`, no `run_id`).
    let t_old = base_now - Duration::days(45);
    {
        let mut tx = app.store.begin(company_a).await.unwrap();
        events::append(
            &mut tx,
            NewEvent {
                company_id: company_a,
                kind: "import_completed",
                entity_id: None,
                actor_kind: ActorKind::System,
                actor_id: None,
                command: None,
                mutation_decision_id: None,
                run_id: None,
                payload: &json!({
                    "imported_count": 10,
                    "auto_applied": 6,
                    "merchant_applied": 2,
                    "overlap_review_deferred": 0,
                    "transfer_matches": 1,
                    "pending_count": 0,
                    "auto_handled_pct": 80.0,
                }),
                at: t_old,
            },
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    // 2. Seed two recent imports inside the 30-day window via real `automation.run`.
    TestApp::ok(
        app.run(
            &owner,
            company_a,
            "rule.create",
            json!({
                "name": "SaaS rule",
                "description_pattern": "vercel",
                "rule_action": "categorize",
                "category_account_id": accts_a.software_id,
                "active": true,
                "auto_apply": true,
            }),
        )
        .await,
    );
    seed_merchant_mapping(&app, company_a, "COSTCO WHSE", accts_a.groceries_id, 3, 0, 1.0).await;

    // Import 2 at T - 10 days: 3 rows -> 1 rule, 1 merchant, 1 pending (66.7%).
    let t_10d = base_now - Duration::days(10);
    app.set_now(t_10d);
    let r1 = seed_bank_txn(&app, company_a, &accts_a, "s1", "2026-04-01", "Vercel Pro", -2_000).await;
    let r2 = seed_bank_txn(&app, company_a, &accts_a, "s2", "2026-04-02", "COSTCO WHSE #1", -5_000).await;
    let r3 = seed_bank_txn(&app, company_a, &accts_a, "s3", "2026-04-03", "Unknown One", -1_000).await;
    TestApp::ok(
        app.run(
            &owner,
            company_a,
            "automation.run",
            json!({ "only_ids": [r1, r2, r3], "imported_count": 3 }),
        )
        .await,
    );

    // Clear r3 so the next import hits inbox zero!
    TestApp::ok(
        app.run(&owner, company_a, "bank_transaction.ignore", json!({ "id": r3 }))
            .await,
    );

    // Import 3 at T - 2 days: 2 rows -> 2 rules, 0 pending (100.0%, inbox zero!).
    let t_2d = base_now - Duration::days(2);
    app.set_now(t_2d);
    let r4 = seed_bank_txn(&app, company_a, &accts_a, "s4", "2026-04-10", "Vercel Team", -4_000).await;
    let r5 = seed_bank_txn(&app, company_a, &accts_a, "s5", "2026-04-11", "Vercel Addon", -1_000).await;
    TestApp::ok(
        app.run(
            &owner,
            company_a,
            "automation.run",
            json!({ "only_ids": [r4, r5], "imported_count": 2 }),
        )
        .await,
    );

    // Add 2 more pending rows afterwards (not yet imported via automation.run) so current inbox is 2/7 pending -> 71.4% handled.
    app.set_now(base_now);
    seed_bank_txn(&app, company_a, &accts_a, "s6", "2026-04-14", "Unprocessed A", -700).await;
    seed_bank_txn(&app, company_a, &accts_a, "s7", "2026-04-14", "Unprocessed B", -800).await;

    let stats = TestApp::ok(app.run(&owner, company_a, "automation.stats", empty()).await);

    // last_30d: imports=2, imported=5, auto_applied=3, merchant_applied=1, avg((66.7 + 100.0)/2) = 83.4
    assert_eq!(stats["last_30d"]["imports"], 2);
    assert_eq!(stats["last_30d"]["imported"], 5);
    assert_eq!(stats["last_30d"]["auto_applied"], 3);
    assert_eq!(stats["last_30d"]["merchant_applied"], 1);
    assert_eq!(stats["last_30d"]["avg_auto_pct"], 83.4);

    // all_time: imports=3, imported=15, auto_applied=9, merchant_applied=3, avg((80.0 + 66.7 + 100.0)/3) = 82.2
    assert_eq!(stats["all_time"]["imports"], 3);
    assert_eq!(stats["all_time"]["imported"], 15);
    assert_eq!(stats["all_time"]["auto_applied"], 9);
    assert_eq!(stats["all_time"]["merchant_applied"], 3);
    assert_eq!(stats["all_time"]["avg_auto_pct"], 82.2);

    // current: 2 pending out of 7 total -> 5/7 = 71.4%
    assert_eq!(stats["current"]["pending_count"], 2);
    assert_eq!(stats["current"]["total_transactions"], 7);
    assert_eq!(stats["current"]["auto_handled_pct"], 71.4);

    assert_eq!(stats["last_inbox_zero_at"], json!(t_2d));
    assert_eq!(stats["last_import_at"], json!(t_2d));

    // Moving the clock forward 35 days ages all imports out of last_30d while keeping all_time & timestamps.
    app.set_now(base_now + Duration::days(35));
    let aged = TestApp::ok(app.run(&owner, company_a, "automation.stats", empty()).await);
    assert_eq!(aged["last_30d"]["imports"], 0);
    assert_eq!(aged["last_30d"]["avg_auto_pct"], 0.0);
    assert_eq!(aged["all_time"]["imports"], 3);
    assert_eq!(aged["last_inbox_zero_at"], json!(t_2d));
    assert_eq!(aged["last_import_at"], json!(t_2d));

    // RLS isolation: company_b sees none of company_a's events or transactions.
    let b_stats = TestApp::ok(app.run(&owner, company_b, "automation.stats", empty()).await);
    assert_eq!(b_stats["all_time"]["imports"], 0);
    assert_eq!(b_stats["current"]["total_transactions"], 0);
    assert_eq!(b_stats["last_import_at"], Value::Null);
}

#[tokio::test]
async fn transfer_pairs_are_claimed_before_rules_and_autopilot_confirms_unambiguous_pairs() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let (company, accts) = setup_company_with_feed(&app, &owner, true).await;

    let savings = TestApp::ok(
        app.run(
            &owner,
            company,
            "account.create",
            json!({ "name": "Reserve Savings", "account_type": "asset", "sub_type": "cash" }),
        )
        .await,
    );
    let savings_id = Uuid::parse_str(savings["account"]["id"].as_str().unwrap()).unwrap();
    let conn = TestApp::ok(
        app.run(
            &owner,
            company,
            "connection.create",
            json!({ "provider": "csv", "account_ids": [savings_id] }),
        )
        .await,
    );
    let savings_conn = Uuid::parse_str(conn["connection"]["id"].as_str().unwrap()).unwrap();
    // The company's CSV connection is shared, so pick the feed mapped to savings.
    let savings_feed = conn["connection"]["feed_accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["account_id"] == savings_id.to_string())
        .map(|f| Uuid::parse_str(f["id"].as_str().unwrap()).unwrap())
        .expect("savings feed");

    // A catch-all rule that would otherwise categorize both sides.
    TestApp::ok(
        app.run(
            &owner,
            company,
            "rule.create",
            json!({
                "name": "Transfer catch-all",
                "description_pattern": "transfer",
                "rule_action": "categorize",
                "category_account_id": accts.office_id,
                "active": true,
                "auto_apply": true,
            }),
        )
        .await,
    );

    let out_txn = seed_bank_txn(
        &app,
        company,
        &accts,
        "t-out",
        "2026-03-10",
        "Online transfer to savings",
        -25_000,
    )
    .await;
    let mut tx = app.store.begin(company).await.unwrap();
    let in_txn = bank_transactions::insert_imported(
        &mut tx,
        company,
        &NewImportedTransaction {
            connection_id: savings_conn,
            feed_account_id: savings_feed,
            external_id: "t-in",
            posted_on: NaiveDate::from_ymd_opt(2026, 3, 11).unwrap(),
            description: Some("Online transfer from checking"),
            amount: Cents(25_000),
            currency: "USD",
            raw_payload: &json!({}),
            memo: None,
            contact_id: None,
            batch_ref: None,
        },
        app.now(),
    )
    .await
    .unwrap()
    .into_transaction()
    .id;
    tx.commit().await.unwrap();

    let res = TestApp::ok(
        app.run(&owner, company, "automation.run", json!({ "imported_count": 2 }))
            .await,
    );
    assert_eq!(res["transfer_matches"], 1);
    assert_eq!(res["auto_applied"], 0);
    for id in [out_txn, in_txn] {
        let t = TestApp::ok(
            app.run(&owner, company, "bank_transaction.get", json!({ "id": id }))
                .await,
        );
        assert_eq!(t["transaction"]["status"], "pending");
    }

    // Nightly: the only two rows carrying 250.00 inside the window -> confirmed.
    TestApp::ok(
        app.run(
            &owner,
            company,
            "settings.update",
            json!({ "autopilot_enabled": true }),
        )
        .await,
    );
    let res = TestApp::ok(app.run(&Actor::System, company, "automation.autopilot", empty()).await);
    assert_eq!(res["transfers_confirmed"], 1);
    for id in [out_txn, in_txn] {
        let t = TestApp::ok(
            app.run(&owner, company, "bank_transaction.get", json!({ "id": id }))
                .await,
        );
        assert_eq!(t["transaction"]["status"], "matched");
    }
}

mod common;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{TimeZone, Utc};
use common::{TestApp, code};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::permissions::{Permission, Role};
use visibooks_server::Actor;
use visibooks_server::narrative_selector::{FakeNarrativeSelector, NarrativeProviderResult};
use visibooks_store::pl_explanation as store_pl;

async fn create_account(app: &TestApp, actor: &Actor, company: Uuid, input: Value) -> Uuid {
    let v = TestApp::ok(app.run(actor, company, "account.create", input).await);
    Uuid::parse_str(v["account"]["id"].as_str().unwrap()).unwrap()
}

async fn create_contact(app: &TestApp, actor: &Actor, company: Uuid, name: &str, contact_type: &str) -> Uuid {
    let v = TestApp::ok(
        app.run(
            actor,
            company,
            "contact.create",
            json!({ "name": name, "contact_type": contact_type }),
        )
        .await,
    );
    Uuid::parse_str(v["contact"]["id"].as_str().unwrap()).unwrap()
}

async fn create_period(app: &TestApp, actor: &Actor, company: Uuid, name: &str, start: &str, end: &str) -> Uuid {
    let v = TestApp::ok(
        app.run(
            actor,
            company,
            "period.create",
            json!({ "name": name, "start_date": start, "end_date": end }),
        )
        .await,
    );
    Uuid::parse_str(v["period"]["id"].as_str().unwrap()).unwrap()
}

/// Posts a balanced two-line journal entry and returns `(entry_id, first_line_id, second_line_id)`.
#[allow(clippy::too_many_arguments)]
async fn post_two_line(
    app: &TestApp,
    actor: &Actor,
    company: Uuid,
    entry_date: &str,
    memo: &str,
    contact_id: Option<Uuid>,
    debit_account: Uuid,
    credit_account: Uuid,
    amount_cents: i64,
) -> (Uuid, Uuid, Uuid) {
    let mut payload = json!({
        "entry_date": entry_date,
        "memo": memo,
        "lines": [
            { "account_id": debit_account, "side": "debit", "amount": amount_cents },
            { "account_id": credit_account, "side": "credit", "amount": amount_cents }
        ]
    });
    if let Some(cid) = contact_id {
        payload["contact_id"] = json!(cid);
    }
    let created = TestApp::ok(app.run(actor, company, "journal.create", payload).await);
    let entry_id = Uuid::parse_str(created["journal_entry"]["id"].as_str().unwrap()).unwrap();
    let lines = created["journal_entry"]["lines"].as_array().unwrap();
    let l1 = Uuid::parse_str(lines[0]["id"].as_str().unwrap()).unwrap();
    let l2 = Uuid::parse_str(lines[1]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(app.run(actor, company, "journal.post", json!({ "id": entry_id })).await);
    (entry_id, l1, l2)
}

async fn rest_command(
    app: &TestApp,
    person: &Actor,
    company: Uuid,
    command: &str,
    input: Value,
) -> (StatusCode, Value) {
    let Actor::Person { person_id } = person else {
        panic!("expected person actor");
    };
    let router = visibooks_server::router(app.state.clone());
    let req = Request::builder()
        .method("POST")
        .uri(format!("/api/companies/{company}/commands/{command}"))
        .header("content-type", "application/json")
        .header("x-dev-person", person_id.to_string())
        .body(Body::from(serde_json::to_vec(&json!({ "input": input })).unwrap()))
        .unwrap();
    let resp = router.oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    (status, body)
}

struct PlFixture {
    owner: Actor,
    company: Uuid,
    bank: Uuid,
    ar: Uuid,
    revenue: Uuid,
    expense: Uuid,
}

async fn setup_fixture(app: &TestApp) -> PlFixture {
    app.set_now(Utc.with_ymd_and_hms(2026, 2, 15, 12, 0, 0).unwrap());
    let owner = app.person("Nora").await;
    let company = app.company(&owner).await;
    app.open_books(&owner, company, "2025-01-01").await;

    let bank = create_account(
        app,
        &owner,
        company,
        json!({ "number": "1010", "name": "Operating Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let ar = create_account(
        app,
        &owner,
        company,
        json!({
            "number": "1200",
            "name": "Accounts Receivable",
            "account_type": "asset",
            "sub_type": "accounts_receivable"
        }),
    )
    .await;
    let revenue = create_account(
        app,
        &owner,
        company,
        json!({ "number": "4000", "name": "Consulting Revenue", "account_type": "revenue" }),
    )
    .await;
    let expense = create_account(
        app,
        &owner,
        company,
        json!({ "number": "6100", "name": "Cloud Services", "account_type": "expense" }),
    )
    .await;

    create_period(app, &owner, company, "Dec 2025", "2025-12-01", "2025-12-31").await;
    create_period(app, &owner, company, "Jan 2026", "2026-01-01", "2026-01-31").await;
    create_period(app, &owner, company, "Feb 2026", "2026-02-01", "2026-02-28").await;

    PlFixture {
        owner,
        company,
        bank,
        ar,
        revenue,
        expense,
    }
}

#[tokio::test]
async fn explanation_returns_exact_contributors_lineage_and_closed_narrative_input() {
    let Some(app) = TestApp::new().await else { return };
    let fx = setup_fixture(&app).await;

    let (_e1, _b1, rev_line_1) = post_two_line(
        &app,
        &fx.owner,
        fx.company,
        "2026-01-05",
        "January retainer",
        None,
        fx.bank,
        fx.revenue,
        7_000,
    )
    .await;
    let (_e2, _b2, rev_line_2) = post_two_line(
        &app,
        &fx.owner,
        fx.company,
        "2026-01-20",
        "January workshop",
        None,
        fx.bank,
        fx.revenue,
        3_000,
    )
    .await;

    let res = TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "report.profit_loss_explanation",
            json!({
                "account_id": fx.revenue,
                "from": "2026-01-01",
                "to": "2026-01-31"
            }),
        )
        .await,
    );

    assert_eq!(res["schema_version"], 2);
    assert_eq!(res["report"], "profit_loss");
    assert_eq!(res["subject"]["account_id"], json!(fx.revenue));
    assert_eq!(res["subject"]["account_name"], "Consulting Revenue");
    assert_eq!(res["current"]["amount_minor"], 10_000);
    assert_eq!(res["current"]["calculated_amount_minor"], 10_000);
    assert_eq!(res["current"]["reconciles"], true);
    assert_eq!(res["current"]["lineage_status"], "complete");
    assert_eq!(res["current"]["missing"], json!([]));

    let contributing_ids: Vec<&str> = res["current"]["contributing_lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["journal_line_id"].as_str().unwrap())
        .collect();
    assert_eq!(contributing_ids, vec![rev_line_1.to_string(), rev_line_2.to_string()]);

    let material = res["current"]["material_contributors"].as_array().unwrap();
    assert_eq!(material.len(), 2);
    for m in material {
        assert_eq!(m["lineage"]["lineage_status"], "complete");
        assert_eq!(m["lifecycle_status"], "complete");
    }

    // Closed narrative input projection checks.
    assert_eq!(res["narrative_input"]["policy_id"], "PL_NARRATIVE_INPUT_V1");
    assert!(res["narrative_input"]["subject"].get("account_id").is_none());
    let group_json = serde_json::to_string(&res["narrative_input"]).unwrap();
    assert!(!group_json.contains("journal_line_id"));
    assert!(!group_json.contains("contribution_ids"));
    assert!(!group_json.contains("January retainer"));

    // Unclassified contributors stay in explicit `other` group.
    let other = &res["driver_grouping"]["groups"][0];
    assert_eq!(other["group_key"], "other");
    assert_eq!(other["group_type"], "other");
    assert_eq!(other["label"], "Other");
    assert_eq!(other["current_amount_minor"], 10_000);
    assert_eq!(other["current"]["contributor_count"], 2);
}

#[tokio::test]
async fn explanation_computes_comparison_variance_and_counterparty_driver_groups() {
    let Some(app) = TestApp::new().await else { return };
    let fx = setup_fixture(&app).await;

    let cedar = create_contact(&app, &fx.owner, fx.company, "Cedar Ridge LLC", "customer").await;
    let harbor = create_contact(&app, &fx.owner, fx.company, "Harbor Analytics", "customer").await;

    let (_e1, _b1, cur_cedar_line) = post_two_line(
        &app,
        &fx.owner,
        fx.company,
        "2026-01-05",
        "Cedar January",
        Some(cedar),
        fx.bank,
        fx.revenue,
        10_000,
    )
    .await;
    post_two_line(
        &app,
        &fx.owner,
        fx.company,
        "2026-01-08",
        "Harbor January",
        Some(harbor),
        fx.bank,
        fx.revenue,
        5_000,
    )
    .await;
    let (_e3, _b3, prior_cedar_line) = post_two_line(
        &app,
        &fx.owner,
        fx.company,
        "2025-12-05",
        "Cedar December",
        Some(cedar),
        fx.bank,
        fx.revenue,
        4_000,
    )
    .await;

    let res = TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "report.profit_loss_explanation",
            json!({
                "account_id": fx.revenue,
                "from": "2026-01-01",
                "to": "2026-01-31",
                "comparison_from": "2025-12-01",
                "comparison_to": "2025-12-31"
            }),
        )
        .await,
    );

    assert_eq!(res["context"]["from"], "2026-01-01");
    assert_eq!(res["context"]["to"], "2026-01-31");
    assert_eq!(res["context"]["comparison_from"], "2025-12-01");
    assert_eq!(res["context"]["comparison_to"], "2025-12-31");
    assert_eq!(res["context"]["basis"], "accrual");
    assert_eq!(res["current"]["amount_minor"], 15_000);
    assert_eq!(res["comparison"]["amount_minor"], 4_000);
    assert_eq!(res["variance_minor"], 11_000);

    let grouping = &res["driver_grouping"];
    assert_eq!(grouping["policy_id"], "PL_DRIVER_GROUP_V1");
    assert_eq!(grouping["current_amount_minor"], 15_000);
    assert_eq!(grouping["comparison_amount_minor"], 4_000);
    assert_eq!(grouping["variance_minor"], 11_000);
    assert_eq!(grouping["grouped_current_amount_minor"], 15_000);
    assert_eq!(grouping["grouped_comparison_amount_minor"], 4_000);
    assert_eq!(grouping["grouped_variance_minor"], 11_000);
    assert_eq!(grouping["omitted_current_amount_minor"], 0);
    assert_eq!(grouping["omitted_comparison_amount_minor"], 0);
    assert_eq!(grouping["omitted_variance_minor"], 0);
    assert_eq!(grouping["reconciles_current"], true);
    assert_eq!(grouping["reconciles_comparison"], true);
    assert_eq!(grouping["reconciles_variance"], true);

    let cedar_key = format!("counterparty:{cedar}");
    let cedar_group = grouping["groups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["group_key"] == cedar_key)
        .unwrap();
    assert_eq!(cedar_group["group_type"], "counterparty");
    assert_eq!(cedar_group["label"], "Cedar Ridge LLC");
    assert_eq!(cedar_group["current_amount_minor"], 10_000);
    assert_eq!(cedar_group["comparison_amount_minor"], 4_000);
    assert_eq!(cedar_group["variance_minor"], 6_000);
    assert_eq!(cedar_group["current"]["journal_line_ids"], json!([cur_cedar_line]));
    assert_eq!(cedar_group["comparison"]["journal_line_ids"], json!([prior_cedar_line]));
}

#[tokio::test]
async fn explanation_groups_by_source_object_class_and_rule_version() {
    let Some(app) = TestApp::new().await else { return };
    let fx = setup_fixture(&app).await;

    // 1. Persisted source object class without entry-level counterparty:
    //    link a posted journal entry (no contact_id) to a persisted invoice row.
    let customer = create_contact(&app, &fx.owner, fx.company, "Bluebird Co", "customer").await;
    let (inv_je, _, _) = post_two_line(
        &app,
        &fx.owner,
        fx.company,
        "2026-01-05",
        "Posted invoice entry",
        None,
        fx.ar,
        fx.revenue,
        7_300,
    )
    .await;
    let inv_id = visibooks_store::new_id();
    let mut tx = app.store.begin(fx.company).await.unwrap();
    sqlx::query(
        "INSERT INTO invoices (
             id, company_id, contact_id, invoice_number, issue_date, due_date,
             currency, status, subtotal_cents, discount_cents, tax_cents, total_cents,
             journal_entry_id, created_at, updated_at
         ) VALUES (
             $1, $2, $3, 'INV-1001', '2026-01-05', '2026-02-04',
             'USD', 'posted', 7300, 0, 0, 7300,
             $4, $5, $5
         )",
    )
    .bind(inv_id)
    .bind(fx.company)
    .bind(customer)
    .bind(inv_je)
    .bind(app.now())
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let inv_res = TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "report.profit_loss_explanation",
            json!({
                "account_id": fx.revenue,
                "from": "2026-01-01",
                "to": "2026-01-31"
            }),
        )
        .await,
    );
    let inv_group = &inv_res["driver_grouping"]["groups"][0];
    assert_eq!(inv_group["group_key"], "source:invoice");
    assert_eq!(inv_group["group_type"], "source_object_class");
    assert_eq!(inv_group["label"], "Invoice");
    assert_eq!(inv_group["source_type"], "invoice");
    assert_eq!(inv_group["current_amount_minor"], 7_300);

    // 2. Bank posting categorized by a categorization rule version (no counterparty/source).
    let conn = TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "connection.create",
            json!({
                "provider": "csv",
                "name": "Operating Feed",
                "account_ids": [fx.bank]
            }),
        )
        .await,
    );
    let conn_id = Uuid::parse_str(conn["connection"]["id"].as_str().unwrap()).unwrap();
    let feed_acct_id = Uuid::parse_str(conn["connection"]["feed_accounts"][0]["id"].as_str().unwrap()).unwrap();

    let rule_created = TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "rule.create",
            json!({
                "name": "Cloud Hosting Auto Rule",
                "description_pattern": "PINECONE CLOUD",
                "category_account_id": fx.expense
            }),
        )
        .await,
    );
    let rule_id = Uuid::parse_str(rule_created["rule"]["id"].as_str().unwrap()).unwrap();
    let rule_ver_num = rule_created["version"]["version_number"].as_i64().unwrap();

    // Ingest one outflow row and apply the rule.
    let mut tx = app.store.begin(fx.company).await.unwrap();
    let ingested = visibooks_store::bank_transactions::insert_imported(
        &mut tx,
        fx.company,
        &visibooks_store::bank_transactions::NewImportedTransaction {
            connection_id: conn_id,
            feed_account_id: feed_acct_id,
            external_id: "txn-cloud-001",
            posted_on: chrono::NaiveDate::from_ymd_opt(2026, 1, 10).unwrap(),
            description: Some("PINECONE CLOUD MONTHLY"),
            amount: visibooks_domain::Cents(-7_300),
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
    let txn_id = ingested.into_transaction().id;

    TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "rule.apply",
            json!({ "id": rule_id, "only_ids": [txn_id] }),
        )
        .await,
    );

    let rule_res = TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "report.profit_loss_explanation",
            json!({
                "account_id": fx.expense,
                "from": "2026-01-01",
                "to": "2026-01-31"
            }),
        )
        .await,
    );
    let rule_group = &rule_res["driver_grouping"]["groups"][0];
    assert_eq!(
        rule_group["group_key"],
        format!("rule:categorization_rule:{rule_id}:{rule_ver_num}")
    );
    assert_eq!(rule_group["group_type"], "rule_provenance");
    assert_eq!(rule_group["rule_type"], "categorization_rule");
    assert_eq!(rule_group["rule_id"], json!(rule_id));
    assert_eq!(rule_group["rule_version"], rule_ver_num);
    assert_eq!(rule_group["current_amount_minor"], 7_300);
    assert!(
        rule_group["rule_versions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|rv| rv["type"] == "categorization_rule"
                && rv["id"] == json!(rule_id)
                && rv["version"] == rule_ver_num)
    );
}

#[tokio::test]
async fn explanation_cash_basis_includes_synthetic_application_events_and_filters() {
    let Some(app) = TestApp::new().await else { return };
    let fx = setup_fixture(&app).await;

    // Configure AR + default revenue + segmentation settings for invoice & segment tests.
    TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "settings.update",
            json!({
                "ar_account_id": fx.ar,
                "default_revenue_account_id": fx.revenue,
                "segmentation_enabled": true
            }),
        )
        .await,
    );

    let customer = create_contact(&app, &fx.owner, fx.company, "Willow Creek Co", "customer").await;
    let seg_type = TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "segment_type.create",
            json!({ "name": "Department", "code": "department" }),
        )
        .await,
    );
    let seg_type_id = Uuid::parse_str(seg_type["segment_type"]["id"].as_str().unwrap()).unwrap();
    let seg = TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "segment.create",
            json!({ "segment_type_id": seg_type_id, "name": "Advisory", "code": "advisory" }),
        )
        .await,
    );
    let seg_id = Uuid::parse_str(seg["segment"]["id"].as_str().unwrap()).unwrap();

    // Direct cash sale tagged with customer + segment.
    let (direct_je, _b1, direct_rev_line) = post_two_line(
        &app,
        &fx.owner,
        fx.company,
        "2026-01-05",
        "Direct cash sale",
        Some(customer),
        fx.bank,
        fx.revenue,
        4_200,
    )
    .await;
    TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "line_segment.batch_assign",
            json!({
                "segment_type_id": seg_type_id,
                "segment_id": seg_id,
                "journal_line_ids": [direct_rev_line]
            }),
        )
        .await,
    );
    // Excluded cash sale (no customer / no segment).
    post_two_line(
        &app,
        &fx.owner,
        fx.company,
        "2026-01-06",
        "Other cash sale",
        None,
        fx.bank,
        fx.revenue,
        8_100,
    )
    .await;

    // 1. Filtered cash-basis explanation matches exact tagged line.
    let filtered = TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "report.profit_loss_explanation",
            json!({
                "account_id": fx.revenue,
                "from": "2026-01-01",
                "to": "2026-01-31",
                "basis": "cash",
                "contact_id": customer,
                "segment_type_id": seg_type_id,
                "segment_id": seg_id
            }),
        )
        .await,
    );
    assert_eq!(filtered["current"]["amount_minor"], 4_200);
    assert_eq!(filtered["current"]["calculated_amount_minor"], 4_200);
    assert_eq!(filtered["current"]["reconciles"], true);
    let sole = &filtered["current"]["contributing_lines"][0];
    assert_eq!(filtered["current"]["contributing_lines"].as_array().unwrap().len(), 1);
    assert_eq!(sole["journal_line_id"], json!(direct_rev_line));
    assert_eq!(sole["journal_entry_id"], json!(direct_je));
    assert_eq!(sole["amount_minor"], 4_200);

    // 2. Invoice issued in Dec 2025, paid in Jan 2026 -> cash-basis synthetic
    //    contributor in Jan 2026 carries source_journal_line_id and payment_application event.
    let inv = TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "invoice.create",
            json!({
                "contact_id": customer,
                "issue_date": "2025-12-15",
                "due_date": "2026-01-14",
                "lines": [{
                    "description": "Q4 Retainer",
                    "quantity": "1",
                    "unit_price_cents": 20_000,
                    "revenue_account_id": fx.revenue
                }]
            }),
        )
        .await,
    );
    let inv_id = Uuid::parse_str(inv["invoice"]["id"].as_str().unwrap()).unwrap();
    let posted_inv = TestApp::ok(
        app.confirm(&fx.owner, fx.company, "invoice.post", json!({ "id": inv_id }))
            .await,
    );
    let inv_je_id = Uuid::parse_str(posted_inv["invoice"]["journal_entry_id"].as_str().unwrap()).unwrap();

    let pay = TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "payment.apply",
            json!({
                "contact_id": customer,
                "received_at": "2026-01-12",
                "applied_on": "2026-01-12",
                "amount_cents": 12_500,
                "method": "ach",
                "receipt_mode": "bank_deposit",
                "applications": [{ "invoice_id": inv_id, "amount_cents": 12_500 }]
            }),
        )
        .await,
    );
    let pay_id = Uuid::parse_str(pay["payment"]["id"].as_str().unwrap()).unwrap();

    let cash_res = TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "report.profit_loss_explanation",
            json!({
                "account_id": fx.revenue,
                "from": "2026-01-01",
                "to": "2026-01-31",
                "basis": "cash",
                "contact_id": customer
            }),
        )
        .await,
    );
    // 42.00 direct + 125.00 prorated invoice payment = 167.00 (16_700 cents).
    assert_eq!(cash_res["current"]["amount_minor"], 16_700);
    assert_eq!(cash_res["current"]["calculated_amount_minor"], 16_700);
    assert_eq!(cash_res["current"]["reconciles"], true);
    let synth = cash_res["current"]["contributing_lines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l.get("cash_basis_event").is_some())
        .expect("expected synthetic cash-basis contributor");
    assert_eq!(synth["amount_minor"], 12_500);
    assert_eq!(synth["journal_entry_id"], json!(inv_je_id));
    assert_eq!(synth["cash_basis_event"]["type"], "payment_application");
    assert_eq!(synth["cash_basis_event"]["payment_id"], json!(pay_id));
    assert_eq!(synth["cash_basis_event"]["applied_amount_minor"], 12_500);
    assert_eq!(synth["cash_basis_event"]["source_total_minor"], 20_000);
    assert_eq!(synth["cash_basis_event"]["source_journal_entry_id"], json!(inv_je_id));
}

#[tokio::test]
async fn explanation_marks_omitted_non_material_contributors_explicitly() {
    let Some(app) = TestApp::new().await else { return };
    let fx = setup_fixture(&app).await;

    post_two_line(
        &app,
        &fx.owner,
        fx.company,
        "2026-01-05",
        "Material entry",
        None,
        fx.bank,
        fx.revenue,
        7_000,
    )
    .await;
    post_two_line(
        &app,
        &fx.owner,
        fx.company,
        "2026-01-06",
        "Small entry",
        None,
        fx.bank,
        fx.revenue,
        300,
    )
    .await;

    let res = TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "report.profit_loss_explanation",
            json!({
                "account_id": fx.revenue,
                "from": "2026-01-01",
                "to": "2026-01-31",
                "material_limit": 1
            }),
        )
        .await,
    );

    assert_eq!(res["current"]["contributor_count"], 2);
    assert_eq!(res["current"]["material_contributors"].as_array().unwrap().len(), 1);
    assert_eq!(res["current"]["omitted_contributor_count"], 1);
    assert_eq!(res["current"]["omitted_amount_minor"], 300);
    assert_eq!(res["current"]["lineage_status"], "partial");
    assert!(
        res["current"]["missing"]
            .as_array()
            .unwrap()
            .contains(&json!("unresolved_non_material_contributors"))
    );
    // Driver grouping still covers 100% of contributors and reconciles to the cent!
    assert_eq!(res["driver_grouping"]["reconciles_current"], true);
    assert_eq!(res["driver_grouping"]["grouped_current_amount_minor"], 7_300);
}

#[tokio::test]
async fn narrative_disabled_cached_rejected_and_provider_failed_lifecycle() {
    let Some(mut app) = TestApp::new().await else { return };

    let fake = Arc::new(FakeNarrativeSelector::with_responses(vec![
        // 1st provider call: valid selection (contributor_count)
        NarrativeProviderResult {
            content: Ok(json!({
                "schema_version": 1,
                "claims": [{ "group_key": "other", "fact": "contributor_count" }]
            })),
            provider: Some("fake-ai".to_owned()),
            model: Some("selector-v1".to_owned()),
            input_tokens: Some(100),
            output_tokens: Some(20),
            latency_ms: Some(48),
        },
        // 2nd provider call (different period / hash): provider tries to write prose -> rejected!
        NarrativeProviderResult {
            content: Ok(json!({
                "schema_version": 1,
                "claims": [{
                    "group_key": "other",
                    "fact": "current_amount",
                    "text": "Hallucinated prose should be rejected."
                }]
            })),
            provider: Some("fake-ai".to_owned()),
            model: Some("selector-v1".to_owned()),
            input_tokens: Some(110),
            output_tokens: Some(35),
            latency_ms: Some(62),
        },
        // 3rd provider call (another date range): provider network error -> failed!
        NarrativeProviderResult {
            content: Err("upstream timeout".to_owned()),
            provider: Some("fake-ai".to_owned()),
            model: Some("selector-v1".to_owned()),
            input_tokens: None,
            output_tokens: None,
            latency_ms: Some(5000),
        },
    ]));
    app.state.narrative_selector = fake.clone();

    let fx = setup_fixture(&app).await;
    post_two_line(
        &app,
        &fx.owner,
        fx.company,
        "2026-01-12",
        "Cloud hosting fee",
        None,
        fx.expense,
        fx.bank,
        12_499,
    )
    .await;

    let jan_params = json!({
        "account_id": fx.expense,
        "from": "2026-01-01",
        "to": "2026-01-31",
        "basis": "accrual"
    });

    // 1. AI disabled by default -> deterministic fallback, provider NEVER called, 0 DB rows.
    let disabled = TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "report.profit_loss_narrative",
            jan_params.clone(),
        )
        .await,
    );
    assert_eq!(disabled["schema_version"], 1);
    assert_eq!(disabled["source"], "deterministic");
    assert_eq!(disabled["cached"], false);
    assert_eq!(disabled["fallback_reason"], "ai_disabled");
    assert_eq!(disabled["policy_id"], "PL_NARRATIVE_INPUT_V1");
    assert_eq!(disabled["selection_policy_id"], "PL_NARRATIVE_SELECTION_V1");
    assert_eq!(
        disabled["claims"][0]["text"],
        "Other contributed $124.99 to the current-period total."
    );
    assert_eq!(fake.call_count(), 0);

    let mut tx = app.store.begin(fx.company).await.unwrap();
    assert_eq!(store_pl::list_narratives(&mut tx).await.unwrap().len(), 0);
    tx.rollback().await.unwrap();

    // 2. Enable AI narratives in company settings.
    TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "settings.update",
            json!({ "ai_enabled": true, "ai_narratives_enabled": true }),
        )
        .await,
    );

    // Preview mode must NOT invoke the external provider or persist rows.
    let previewed = TestApp::ok(
        app.preview(
            &fx.owner,
            fx.company,
            "report.profit_loss_narrative",
            jan_params.clone(),
        )
        .await,
    );
    assert_eq!(previewed["source"], "deterministic");
    assert_eq!(previewed["fallback_reason"], "preview");
    assert_eq!(fake.call_count(), 0);

    // 3. First commit call invokes provider once, renders server-side prose, persists & caches.
    let first = TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "report.profit_loss_narrative",
            jan_params.clone(),
        )
        .await,
    );
    assert_eq!(first["source"], "generated");
    assert_eq!(first["cached"], false);
    assert_eq!(first["provider"], "fake-ai");
    assert_eq!(first["model"], "selector-v1");
    assert_eq!(
        first["claims"][0]["text"],
        "Other is supported by 1 contributing entry in the current period."
    );
    assert_eq!(fake.call_count(), 1);

    // Verify no line IDs, memos, or account IDs crossed into the provider request!
    let sent_json = serde_json::to_string(&fake.recorded_requests()[0]).unwrap();
    assert!(!sent_json.contains("journal_line_id"));
    assert!(!sent_json.contains("contribution_ids"));
    assert!(!sent_json.contains("account_id"));
    assert!(!sent_json.contains("Cloud hosting fee"));

    // 4. Second identical call hits cache without calling provider.
    let second = TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "report.profit_loss_narrative",
            jan_params.clone(),
        )
        .await,
    );
    assert_eq!(second["source"], "generated");
    assert_eq!(second["cached"], true);
    assert_eq!(second["claims"], first["claims"]);
    assert_eq!(fake.call_count(), 1);

    // 5. Turning ai_narratives_enabled back off bypasses cache and returns deterministic fallback.
    TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "settings.update",
            json!({ "ai_narratives_enabled": false }),
        )
        .await,
    );
    let disabled_after = TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "report.profit_loss_narrative",
            jan_params.clone(),
        )
        .await,
    );
    assert_eq!(disabled_after["source"], "deterministic");
    assert_eq!(disabled_after["fallback_reason"], "ai_disabled");
    assert_eq!(fake.call_count(), 1);

    // Re-enable to test rejection and provider failure on distinct inputs.
    TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "settings.update",
            json!({ "ai_narratives_enabled": true }),
        )
        .await,
    );

    // 6. Rejected provider prose -> deterministic fallback + status='rejected' persisted.
    let rejected = TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "report.profit_loss_narrative",
            json!({
                "account_id": fx.expense,
                "from": "2026-01-01",
                "to": "2026-01-20",
                "basis": "accrual"
            }),
        )
        .await,
    );
    assert_eq!(rejected["source"], "deterministic");
    assert_eq!(rejected["fallback_reason"], "invalid_model_output");
    assert_eq!(
        rejected["claims"][0]["text"],
        "Other contributed $124.99 to the current-period total."
    );
    assert_eq!(fake.call_count(), 2);

    // 7. Provider failure -> deterministic fallback + status='failed' persisted.
    let failed = TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "report.profit_loss_narrative",
            json!({
                "account_id": fx.expense,
                "from": "2026-01-01",
                "to": "2026-01-15",
                "basis": "accrual"
            }),
        )
        .await,
    );
    assert_eq!(failed["source"], "deterministic");
    assert_eq!(failed["fallback_reason"], "provider_failed");
    assert_eq!(fake.call_count(), 3);

    // Inspect recorded telemetry in `report_narratives`.
    let mut tx = app.store.begin(fx.company).await.unwrap();
    let rows = store_pl::list_narratives(&mut tx).await.unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(rows.len(), 3);

    let gen_row = rows.iter().find(|r| r.status == "generated").unwrap();
    assert_eq!(gen_row.validation_outcome, "accepted");
    assert_eq!(gen_row.provider.as_deref(), Some("fake-ai"));
    assert_eq!(gen_row.model.as_deref(), Some("selector-v1"));
    assert_eq!(gen_row.input_tokens, Some(100));
    assert_eq!(gen_row.output_tokens, Some(20));
    assert_eq!(gen_row.latency_ms, Some(48));
    assert_eq!(gen_row.selection_policy_id, "PL_NARRATIVE_SELECTION_V1");

    let rej_row = rows.iter().find(|r| r.status == "rejected").unwrap();
    assert_eq!(rej_row.validation_outcome, "rejected");
    assert_eq!(
        rej_row.fallback_reason.as_deref(),
        Some("Narrative output contains unsupported fields")
    );

    let fail_row = rows.iter().find(|r| r.status == "failed").unwrap();
    assert_eq!(fail_row.validation_outcome, "provider_failed");
    assert_eq!(fail_row.fallback_reason.as_deref(), Some("upstream timeout"));

    // RLS isolation: a second company sees zero narrative rows.
    let other_company = app.company(&fx.owner).await;
    let mut tx = app.store.begin(other_company).await.unwrap();
    assert_eq!(store_pl::list_narratives(&mut tx).await.unwrap().len(), 0);
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn rest_endpoint_validation_isolation_and_permissions() {
    let Some(app) = TestApp::new().await else { return };
    let fx = setup_fixture(&app).await;

    let (entry_id, _, _) = post_two_line(
        &app,
        &fx.owner,
        fx.company,
        "2026-01-12",
        "Analytics subscription",
        None,
        fx.expense,
        fx.bank,
        12_499,
    )
    .await;

    // 1. REST path returns non-inferential evidence graph for expense account.
    let (status, body) = rest_command(
        &app,
        &fx.owner,
        fx.company,
        "report.profit_loss_explanation",
        json!({
            "account_id": fx.expense,
            "from": "2026-01-01",
            "to": "2026-01-31",
            "basis": "accrual"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["subject"]["account_name"], "Cloud Services");
    assert_eq!(body["current"]["amount_minor"], 12_499);
    assert_eq!(
        body["current"]["contributing_lines"][0]["journal_entry_id"],
        json!(entry_id)
    );
    assert_eq!(
        body["current"]["material_contributors"][0]["lineage"]["origin"]["records"][0]["relationship"],
        "entered_manually"
    );
    assert_eq!(body["driver_grouping"]["policy_id"], "PL_DRIVER_GROUP_V1");
    assert_eq!(body["driver_grouping"]["groups"][0]["group_key"], "other");
    assert_eq!(body["driver_grouping"]["reconciles_current"], true);

    // 2. REST path for narrative returns deterministic grounded narrative when AI is disabled.
    let (status, nbody) = rest_command(
        &app,
        &fx.owner,
        fx.company,
        "report.profit_loss_narrative",
        json!({
            "account_id": fx.expense,
            "from": "2026-01-01",
            "to": "2026-01-31",
            "basis": "accrual"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(nbody["schema_version"], 1);
    assert_eq!(nbody["source"], "deterministic");
    assert_eq!(nbody["fallback_reason"], "ai_disabled");
    assert_eq!(nbody["policy_id"], "PL_NARRATIVE_INPUT_V1");
    assert_eq!(nbody["claims"][0]["group_key"], "other");
    assert_eq!(nbody["claims"][0]["fact"], "current_amount");

    // 3. Does not expose another company's account.
    let other_owner = app.person("Sam").await;
    let other_company = app.company(&other_owner).await;
    let other_expense = create_account(
        &app,
        &other_owner,
        other_company,
        json!({ "number": "6200", "name": "Other Co Expense", "account_type": "expense" }),
    )
    .await;
    let (status, err) = rest_command(
        &app,
        &fx.owner,
        fx.company,
        "report.profit_loss_explanation",
        json!({
            "account_id": other_expense,
            "from": "2026-01-01",
            "to": "2026-01-31"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(err["error"]["code"], "not_found");

    // 4. Validation errors.
    assert_eq!(
        code(
            app.run(
                &fx.owner,
                fx.company,
                "report.profit_loss_explanation",
                json!({ "account_id": fx.bank, "from": "2026-01-01", "to": "2026-01-31" }),
            )
            .await
        ),
        "invalid_explanation_account"
    );
    assert_eq!(
        code(
            app.run(
                &fx.owner,
                fx.company,
                "report.profit_loss_explanation",
                json!({ "account_id": fx.expense, "from": "2026-02-01", "to": "2026-01-31" }),
            )
            .await
        ),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(
                &fx.owner,
                fx.company,
                "report.profit_loss_explanation",
                json!({
                    "account_id": fx.expense,
                    "from": "2026-01-01",
                    "to": "2026-01-31",
                    "comparison_from": "2025-12-01"
                }),
            )
            .await
        ),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(
                &fx.owner,
                fx.company,
                "report.profit_loss_explanation",
                json!({
                    "account_id": fx.expense,
                    "from": "2026-01-01",
                    "to": "2026-01-31",
                    "comparison_from": "2025-12-31",
                    "comparison_to": "2025-12-01"
                }),
            )
            .await
        ),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(
                &fx.owner,
                fx.company,
                "report.profit_loss_explanation",
                json!({ "account_id": fx.expense, "material_limit": 101 }),
            )
            .await
        ),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(
                &fx.owner,
                fx.company,
                "report.profit_loss_explanation",
                json!({ "account_id": fx.expense, "unknown_field": true }),
            )
            .await
        ),
        "invalid_input"
    );

    // 5. Permissions: Viewer and Read agent succeed; Stranger gets not_found.
    let viewer = app.person("Pat").await;
    app.grant(fx.company, &viewer, Role::Viewer).await;
    TestApp::ok(
        app.run(
            &viewer,
            fx.company,
            "report.profit_loss_explanation",
            json!({ "account_id": fx.expense, "from": "2026-01-01", "to": "2026-01-31" }),
        )
        .await,
    );
    TestApp::ok(
        app.run(
            &viewer,
            fx.company,
            "report.profit_loss_narrative",
            json!({ "account_id": fx.expense, "from": "2026-01-01", "to": "2026-01-31" }),
        )
        .await,
    );

    let (read_agent, _) = app.agent(fx.company, &fx.owner, &[Permission::Read]).await;
    TestApp::ok(
        app.run(
            &read_agent,
            fx.company,
            "report.profit_loss_explanation",
            json!({ "account_id": fx.expense, "from": "2026-01-01", "to": "2026-01-31" }),
        )
        .await,
    );

    let stranger = app.person("Quinn").await;
    assert_eq!(
        code(
            app.run(
                &stranger,
                fx.company,
                "report.profit_loss_explanation",
                json!({ "account_id": fx.expense }),
            )
            .await
        ),
        "not_found"
    );
}

#[tokio::test]
async fn explanation_reconciles_contra_revenue_reversals_bank_fallback_and_unconfigured_provider() {
    let Some(app) = TestApp::new().await else { return };
    let fx = setup_fixture(&app).await;

    // 1. Contra-revenue account (Revenue type, Debit normal balance) reconciles
    //    identically to report.profit_loss (negative section-signed balance).
    let discounts = create_account(
        &app,
        &fx.owner,
        fx.company,
        json!({
            "number": "4900",
            "name": "Sales Discounts",
            "account_type": "revenue",
            "normal_balance": "debit"
        }),
    )
    .await;
    post_two_line(
        &app,
        &fx.owner,
        fx.company,
        "2026-01-10",
        "Early pay discount",
        None,
        discounts,
        fx.bank,
        1_500,
    )
    .await;

    let pl = TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "report.profit_loss",
            json!({ "from": "2026-01-01", "to": "2026-01-31" }),
        )
        .await,
    );
    let pl_discount_balance = pl["revenue"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["account_id"] == json!(discounts))
        .unwrap()["balance"]
        .as_i64()
        .unwrap();
    assert_eq!(pl_discount_balance, -1_500);

    let discount_expl = TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "report.profit_loss_explanation",
            json!({
                "account_id": discounts,
                "from": "2026-01-01",
                "to": "2026-01-31"
            }),
        )
        .await,
    );
    assert_eq!(discount_expl["current"]["amount_minor"], -1_500);
    assert_eq!(discount_expl["current"]["calculated_amount_minor"], -1_500);
    assert_eq!(discount_expl["current"]["reconciles"], true);
    assert_eq!(discount_expl["driver_grouping"]["reconciles_current"], true);

    // 2. Reversed entry + reversing entry follow the single report inclusion rule
    //    (each on its own date), reconciling with report.profit_loss.
    let (rev_entry, _, _) = post_two_line(
        &app,
        &fx.owner,
        fx.company,
        "2026-01-11",
        "Duplicate billing",
        None,
        fx.bank,
        fx.revenue,
        5_000,
    )
    .await;
    TestApp::ok(
        app.confirm(&fx.owner, fx.company, "journal.reverse", json!({ "id": rev_entry }))
            .await,
    );
    let rev_expl = TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "report.profit_loss_explanation",
            json!({
                "account_id": fx.revenue,
                "from": "2026-01-01",
                "to": "2026-01-31"
            }),
        )
        .await,
    );
    assert_eq!(rev_expl["current"]["amount_minor"], 0);
    assert_eq!(rev_expl["current"]["calculated_amount_minor"], 0);
    assert_eq!(rev_expl["current"]["reconciles"], true);
    assert_eq!(rev_expl["current"]["contributor_count"], 2);
    assert_eq!(rev_expl["driver_grouping"]["reconciles_current"], true);

    // 3. Manually categorized bank transaction (no counterparty, no business source,
    //    no rule) falls into `source:bank_transaction` ("Bank transaction").
    let conn = TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "connection.create",
            json!({
                "provider": "csv",
                "name": "Checking CSV",
                "account_ids": [fx.bank]
            }),
        )
        .await,
    );
    let conn_id = Uuid::parse_str(conn["connection"]["id"].as_str().unwrap()).unwrap();
    let feed_id = Uuid::parse_str(conn["connection"]["feed_accounts"][0]["id"].as_str().unwrap()).unwrap();

    let mut tx = app.store.begin(fx.company).await.unwrap();
    let txn = visibooks_store::bank_transactions::insert_imported(
        &mut tx,
        fx.company,
        &visibooks_store::bank_transactions::NewImportedTransaction {
            connection_id: conn_id,
            feed_account_id: feed_id,
            external_id: "txn-manual-001",
            posted_on: chrono::NaiveDate::from_ymd_opt(2026, 1, 18).unwrap(),
            description: Some("METRO COURIER"),
            amount: visibooks_domain::Cents(-3_200),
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
    .into_transaction();
    tx.commit().await.unwrap();

    TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "bank_transaction.categorize",
            json!({ "id": txn.id, "account_id": fx.expense }),
        )
        .await,
    );

    let bank_expl = TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "report.profit_loss_explanation",
            json!({
                "account_id": fx.expense,
                "from": "2026-01-01",
                "to": "2026-01-31"
            }),
        )
        .await,
    );
    let bank_group = &bank_expl["driver_grouping"]["groups"][0];
    assert_eq!(bank_group["group_key"], "source:bank_transaction");
    assert_eq!(bank_group["group_type"], "source_object_class");
    assert_eq!(bank_group["label"], "Bank transaction");
    assert_eq!(bank_group["current_amount_minor"], 3_200);

    // 4. Default UnconfiguredNarrativeSelector returns deterministic fallback with
    //    fallback_reason="provider_unconfigured", zero network calls and no
    //    telemetry row when AI is enabled.
    TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "settings.update",
            json!({ "ai_enabled": true, "ai_narratives_enabled": true }),
        )
        .await,
    );
    let unconf = TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "report.profit_loss_narrative",
            json!({
                "account_id": fx.expense,
                "from": "2026-01-01",
                "to": "2026-01-31"
            }),
        )
        .await,
    );
    assert_eq!(unconf["source"], "deterministic");
    assert_eq!(unconf["fallback_reason"], "provider_unconfigured");
    assert_eq!(
        unconf["claims"][0]["text"],
        "Bank transaction contributed $32.00 to the current-period total."
    );
}

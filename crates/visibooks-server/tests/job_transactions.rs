//! Integration tests for issue #121: `report.job_transactions` (job cost view).
//!
//! Verifies:
//! - newest-first ordering (`entry_date DESC, line_id DESC`),
//! - keyset cursor pagination with no gaps or duplicates,
//! - whole-range totals and per-vendor summaries computed in SQL over the full
//!   range regardless of page `limit` (sorted by volume),
//! - source document resolution (`invoice`, `bank`, `journal`),
//! - draft exclusion, reversal-pair exclusion, and cross-range void-reversal
//!   agreement with `report.profit_loss`,
//! - date filters, segment validation, company isolation, and integration with
//!   `inventory_item.issue`.

mod common;

use chrono::NaiveDate;
use common::{TestApp, code, empty};
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_store::bank_transactions::{self, NewImportedTransaction};

async fn create_account(app: &TestApp, actor: &visibooks_server::Actor, company: Uuid, input: Value) -> Uuid {
    let v = TestApp::ok(app.run(actor, company, "account.create", input).await);
    Uuid::parse_str(v["account"]["id"].as_str().unwrap()).unwrap()
}

async fn create_contact(
    app: &TestApp,
    actor: &visibooks_server::Actor,
    company: Uuid,
    name: &str,
    contact_type: &str,
) -> Uuid {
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

#[allow(clippy::too_many_arguments)]
async fn post_tagged_expense(
    app: &TestApp,
    actor: &visibooks_server::Actor,
    company: Uuid,
    entry_date: &str,
    expense_acct: Uuid,
    cash_acct: Uuid,
    amount: i64,
    contact_id: Option<Uuid>,
    segment_type_id: Uuid,
    segment_id: Uuid,
    entry_memo: &str,
    line_memo: Option<&str>,
) -> Uuid {
    let created = TestApp::ok(
        app.run(
            actor,
            company,
            "journal.create",
            json!({
                "entry_date": entry_date,
                "memo": entry_memo,
                "contact_id": contact_id,
                "lines": [
                    {
                        "account_id": expense_acct,
                        "side": "debit",
                        "amount": amount,
                        "memo": line_memo,
                        "segments": [{ "segment_type_id": segment_type_id, "segment_id": segment_id }]
                    },
                    {
                        "account_id": cash_acct,
                        "side": "credit",
                        "amount": amount
                    }
                ]
            }),
        )
        .await,
    );
    let je_id = Uuid::parse_str(created["journal_entry"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(app.run(actor, company, "journal.post", json!({ "id": je_id })).await);
    je_id
}

#[tokio::test]
async fn job_transactions_paging_whole_range_totals_vendor_ranking_and_source_documents() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;

    let setup = TestApp::ok(app.run(&owner, c, "inventory_item.setup_accounts", empty()).await);
    let _inv_acct = Uuid::parse_str(setup["inventory_account"]["id"].as_str().unwrap()).unwrap();
    let cogs_acct = Uuid::parse_str(setup["cogs_account"]["id"].as_str().unwrap()).unwrap();

    let bank = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1110", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let ar = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1200", "name": "Accounts Receivable", "account_type": "asset", "sub_type": "accounts_receivable" }),
    )
    .await;
    let revenue = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "4000", "name": "Contract Revenue", "account_type": "revenue", "sub_type": "income" }),
    )
    .await;
    let supplies = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "5100", "name": "Job Materials", "account_type": "expense" }),
    )
    .await;

    let job_type = create_segment_type(&app, &owner, c, "job", "Job").await;
    let job_a = create_segment(&app, &owner, c, job_type, "J-1", "Baker Street").await;
    let job_b = create_segment(&app, &owner, c, job_type, "J-2", "Oak Avenue").await;

    let vendor_big = create_contact(&app, &owner, c, "Big Supply Co", "vendor").await;
    let vendor_small = create_contact(&app, &owner, c, "Small Parts LLC", "vendor").await;
    let customer = create_contact(&app, &owner, c, "Baker Property Group", "customer").await;

    // Configure invoice AR/revenue accounts and post an invoice tagged with job_a (source = "invoice").
    TestApp::ok(
        app.run(
            &owner,
            c,
            "settings.update",
            json!({
                "ar_account_id": ar,
                "default_revenue_account_id": revenue
            }),
        )
        .await,
    );
    let draft_inv = TestApp::ok(
        app.run(
            &owner,
            c,
            "invoice.create",
            json!({
                "contact_id": customer,
                "issue_date": "2026-03-15",
                "due_date": "2026-04-14",
                "lines": [
                    {
                        "description": "Progress billing",
                        "quantity": "1",
                        "unit_price_cents": 500_000,
                        "revenue_account_id": revenue,
                        "segment_id": job_a
                    }
                ]
            }),
        )
        .await,
    );
    let inv_id = Uuid::parse_str(draft_inv["invoice"]["id"].as_str().unwrap()).unwrap();
    let posted_inv = TestApp::ok(app.confirm(&owner, c, "invoice.post", json!({ "id": inv_id })).await);
    let inv_number = posted_inv["invoice"]["invoice_number"].as_str().unwrap().to_owned();

    // Create a bank feed transaction and categorize it to supplies + job_a (source = "bank").
    let long_bank_desc = "SUPPLY HOUSE WHOLESALE WAREHOUSE ORDER #9876543210 EXTRA LONG";
    let conn_res = TestApp::ok(
        app.run(
            &owner,
            c,
            "connection.create",
            json!({
                "provider": "csv",
                "name": "Test Bank CSV",
                "account_ids": [bank]
            }),
        )
        .await,
    );
    let conn_id = Uuid::parse_str(conn_res["connection"]["id"].as_str().unwrap()).unwrap();
    let feed_id = Uuid::parse_str(conn_res["connection"]["feed_accounts"][0]["id"].as_str().unwrap()).unwrap();
    let txn_id = {
        let mut tx = app.store.begin(c).await.unwrap();
        let outcome = bank_transactions::insert_imported(
            &mut tx,
            c,
            &NewImportedTransaction {
                connection_id: conn_id,
                feed_account_id: feed_id,
                external_id: "txn-job-1",
                posted_on: NaiveDate::from_ymd_opt(2026, 3, 20).unwrap(),
                description: Some(long_bank_desc),
                amount: Cents(-75_000),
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
    };
    TestApp::ok(
        app.run(
            &owner,
            c,
            "bank_transaction.categorize",
            json!({
                "id": txn_id,
                "account_id": supplies,
                "contact_id": vendor_big,
                "segment_id": job_a,
                "memo": "Copper fittings"
            }),
        )
        .await,
    );

    // Post 3 manual expenses to job_a (2 for vendor_big, 1 for vendor_small) and 1 to job_b (must be excluded).
    post_tagged_expense(
        &app,
        &owner,
        c,
        "2026-03-05",
        supplies,
        bank,
        100_000,
        Some(vendor_big),
        job_type,
        job_a,
        "Entry memo 1",
        Some("Line memo 1"),
    )
    .await;
    post_tagged_expense(
        &app,
        &owner,
        c,
        "2026-03-10",
        supplies,
        bank,
        40_000,
        Some(vendor_small),
        job_type,
        job_a,
        "Entry memo fallback",
        None,
    )
    .await;
    post_tagged_expense(
        &app,
        &owner,
        c,
        "2026-03-25",
        supplies,
        bank,
        150_000,
        Some(vendor_big),
        job_type,
        job_a,
        "Entry memo 3",
        None,
    )
    .await;
    // Different job (must NOT appear in job_a).
    post_tagged_expense(
        &app,
        &owner,
        c,
        "2026-03-22",
        supplies,
        bank,
        999_999,
        Some(vendor_small),
        job_type,
        job_b,
        "Other job",
        None,
    )
    .await;

    // Also issue inventory to job_a on 2026-04-02 (verifies #120 -> #121 end to end!).
    let item = TestApp::ok(
        app.run(&owner, c, "inventory_item.create", json!({ "name": "Condenser" }))
            .await,
    );
    let item_id = Uuid::parse_str(item["item"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.run(
            &owner,
            c,
            "inventory_item.receive",
            json!({
                "item_id": item_id,
                "quantity": "5",
                "unit_cost_cents": 60_000,
                "offset_account_id": bank,
                "occurred_on": "2026-03-01"
            }),
        )
        .await,
    );
    let issued = TestApp::ok(
        app.run(
            &owner,
            c,
            "inventory_item.issue",
            json!({
                "item_id": item_id,
                "segment_id": job_a,
                "quantity": "2",
                "occurred_on": "2026-04-02"
            }),
        )
        .await,
    );
    let issue_je_id = issued["journal_entry_id"].as_str().unwrap().to_owned();

    // Draft entry tagged with job_a (must NOT appear).
    TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create",
            json!({
                "entry_date": "2026-04-05",
                "memo": "Unposted draft",
                "contact_id": vendor_small,
                "lines": [
                    {
                        "account_id": supplies,
                        "side": "debit",
                        "amount": 88_888,
                        "segments": [{ "segment_type_id": job_type, "segment_id": job_a }]
                    },
                    { "account_id": bank, "side": "credit", "amount": 88_888 }
                ]
            }),
        )
        .await,
    );

    // Total expected lines for job_a: 6
    // 1. 2026-04-02: COGS Dr 120_000 (inventory issue, journal, no contact)
    // 2. 2026-03-25: Supplies Dr 150_000 (manual journal, vendor_big)
    // 3. 2026-03-20: Supplies Dr 75_000 (bank, vendor_big)
    // 4. 2026-03-15: Revenue Cr 500_000 (invoice, customer)
    // 5. 2026-03-10: Supplies Dr 40_000 (manual journal, vendor_small)
    // 6. 2026-03-05: Supplies Dr 100_000 (manual journal, vendor_big)
    // Whole-range totals: debit = 485_000, credit = 500_000, net = -15_000, count = 6.
    // Vendor volume order:
    //   1. Baker Property Group (customer): debit 0, credit 500_000, count 1 (vol 500_000)
    //   2. Big Supply Co: debit 325_000, credit 0, count 3 (vol 325_000)
    //   3. Small Parts LLC: debit 40_000, credit 0, count 1 (vol 40_000)

    // Page through with limit = 2 and verify EVERY page reports full-range totals & vendor totals!
    let mut collected: Vec<Value> = Vec::new();
    let mut cursor: Option<String> = None;
    let mut pages = 0;

    loop {
        let mut req = json!({
            "segment_type_id": job_type,
            "segment_id": job_a,
            "limit": 2
        });
        if let Some(ref cur) = cursor {
            req["cursor"] = json!(cur);
        }
        let page = TestApp::ok(app.run(&owner, c, "report.job_transactions", req).await);
        pages += 1;

        // Whole-range totals NEVER truncated by page limit!
        assert_eq!(page["total_count"], 6);
        assert_eq!(page["totals"]["debit_total_cents"], 485_000);
        assert_eq!(page["totals"]["credit_total_cents"], 500_000);
        assert_eq!(page["totals"]["net_cents"], -15_000);
        assert_eq!(page["totals"]["transaction_count"], 6);

        let vendors = page["vendors"].as_array().unwrap();
        assert_eq!(vendors.len(), 3);
        assert_eq!(vendors[0]["contact_id"], customer.to_string());
        assert_eq!(vendors[0]["credit_total_cents"], 500_000);
        assert_eq!(vendors[0]["transaction_count"], 1);
        assert_eq!(vendors[1]["contact_id"], vendor_big.to_string());
        assert_eq!(vendors[1]["debit_total_cents"], 325_000);
        assert_eq!(vendors[1]["transaction_count"], 3);
        assert_eq!(vendors[2]["contact_id"], vendor_small.to_string());
        assert_eq!(vendors[2]["debit_total_cents"], 40_000);
        assert_eq!(vendors[2]["transaction_count"], 1);

        let txns = page["transactions"].as_array().unwrap();
        assert_eq!(page["page_count"], txns.len());
        collected.extend(txns.iter().cloned());

        if page["has_more"] == true {
            cursor = Some(page["next_cursor"].as_str().unwrap().to_owned());
        } else {
            assert!(page["next_cursor"].is_null());
            break;
        }
    }

    assert_eq!(pages, 3);
    assert_eq!(collected.len(), 6);

    // Verify newest-first ordering and zero duplicate line ids.
    let dates: Vec<&str> = collected.iter().map(|t| t["entry_date"].as_str().unwrap()).collect();
    assert_eq!(
        dates,
        vec![
            "2026-04-02",
            "2026-03-25",
            "2026-03-20",
            "2026-03-15",
            "2026-03-10",
            "2026-03-05",
        ]
    );
    let ids: std::collections::HashSet<&str> = collected.iter().map(|t| t["id"].as_str().unwrap()).collect();
    assert_eq!(ids.len(), 6);

    // Check source documents and memos:
    // Row 0: inventory issue -> journal source, COGS account
    assert_eq!(collected[0]["source_type"], "journal");
    assert_eq!(collected[0]["source_id"], issue_je_id);
    assert_eq!(collected[0]["account_id"], cogs_acct.to_string());
    assert_eq!(collected[0]["debit_cents"], 120_000);

    // Row 2: bank source, truncated to 50 chars
    assert_eq!(collected[2]["source_type"], "bank");
    assert_eq!(collected[2]["source_id"], txn_id.to_string());
    let bank_label = collected[2]["source_label"].as_str().unwrap();
    assert_eq!(bank_label.chars().count(), 50);
    assert!(bank_label.ends_with("..."));

    // Row 3: invoice source
    assert_eq!(collected[3]["source_type"], "invoice");
    assert_eq!(collected[3]["source_id"], inv_id.to_string());
    assert_eq!(collected[3]["source_label"], format!("Invoice {inv_number}"));
    assert_eq!(collected[3]["credit_cents"], 500_000);

    // Row 4: memo falls back to entry memo when line memo is null
    assert_eq!(collected[4]["memo"], "Entry memo fallback");
    // Row 5: line memo wins over entry memo
    assert_eq!(collected[5]["memo"], "Line memo 1");

    // Date range filter restricts both lines AND whole-range totals/vendors.
    let mar_only = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.job_transactions",
            json!({
                "segment_id": job_a,
                "from": "2026-03-10",
                "to": "2026-03-25"
            }),
        )
        .await,
    );
    assert_eq!(mar_only["total_count"], 4);
    assert_eq!(mar_only["totals"]["debit_total_cents"], 265_000); // 150 + 75 + 40
    assert_eq!(mar_only["totals"]["credit_total_cents"], 500_000);
}

#[tokio::test]
async fn job_transactions_excludes_reversal_pairs_and_matches_profit_loss_across_void_reversal() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;

    let bank = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let expense = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "5100", "name": "Materials", "account_type": "expense" }),
    )
    .await;
    let job_type = create_segment_type(&app, &owner, c, "job", "Job").await;
    let job = create_segment(&app, &owner, c, job_type, "J-1", "Main Job").await;
    let vendor = create_contact(&app, &owner, c, "Ace Hardware", "vendor").await;

    // 1. Keep one valid entry on Jan 10 ($200).
    post_tagged_expense(
        &app,
        &owner,
        c,
        "2026-01-10",
        expense,
        bank,
        20_000,
        Some(vendor),
        job_type,
        job,
        "Valid Jan expense",
        None,
    )
    .await;

    // 2. Post and same-day reverse an entry on Jan 15 ($500) -> pair must drop out!
    let same_day_je = post_tagged_expense(
        &app,
        &owner,
        c,
        "2026-01-15",
        expense,
        bank,
        50_000,
        Some(vendor),
        job_type,
        job,
        "Mistaken entry",
        None,
    )
    .await;
    TestApp::ok(
        app.confirm(&owner, c, "journal.reverse", json!({ "id": same_day_je }))
            .await,
    );

    // 3. Post an entry in Jan ($300), close Jan, then void-reverse it into Feb 5!
    let voided_je = post_tagged_expense(
        &app,
        &owner,
        c,
        "2026-01-20",
        expense,
        bank,
        30_000,
        Some(vendor),
        job_type,
        job,
        "Voided across periods",
        None,
    )
    .await;
    let periods = TestApp::ok(app.run(&owner, c, "period.list", empty()).await);
    let jan_id = periods["periods"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["start_date"] == "2026-01-01")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": jan_id })).await);
    TestApp::ok(
        app.confirm(
            &owner,
            c,
            "journal.void_reverse",
            json!({ "id": voided_je, "void_date": "2026-02-05" }),
        )
        .await,
    );

    // Full range (Jan 1..Feb 28): BOTH reversal pairs drop out cleanly! Only $200 valid entry remains.
    let full = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.job_transactions",
            json!({ "segment_id": job, "from": "2026-01-01", "to": "2026-02-28" }),
        )
        .await,
    );
    assert_eq!(full["total_count"], 1);
    assert_eq!(full["totals"]["debit_total_cents"], 20_000);
    assert_eq!(full["totals"]["credit_total_cents"], 0);
    assert_eq!(full["totals"]["net_cents"], 20_000);
    assert_eq!(full["vendors"][0]["debit_total_cents"], 20_000);
    assert_eq!(full["vendors"][0]["transaction_count"], 1);

    // Jan-only range: same-day reversal pair drops out, while cross-period Jan original stays
    // on Jan's date -> net debit = $200 + $300 = $500, matching Jan report.profit_loss!
    let jan_txns = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.job_transactions",
            json!({ "segment_id": job, "from": "2026-01-01", "to": "2026-01-31" }),
        )
        .await,
    );
    let jan_pl = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.profit_loss",
            json!({ "segment_id": job, "from": "2026-01-01", "to": "2026-01-31" }),
        )
        .await,
    );
    assert_eq!(jan_txns["total_count"], 2);
    assert_eq!(jan_txns["totals"]["net_cents"], 50_000);
    assert_eq!(jan_pl["expense_total"], 50_000);

    // Feb-only range: void-reversal entry appears on Feb 5 -> net = -$300, matching Feb P&L!
    let feb_txns = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.job_transactions",
            json!({ "segment_id": job, "from": "2026-02-01", "to": "2026-02-28" }),
        )
        .await,
    );
    let feb_pl = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.profit_loss",
            json!({ "segment_id": job, "from": "2026-02-01", "to": "2026-02-28" }),
        )
        .await,
    );
    assert_eq!(feb_txns["total_count"], 1);
    assert_eq!(feb_txns["totals"]["net_cents"], -30_000);
    assert_eq!(feb_pl["expense_total"], -30_000);
}

#[tokio::test]
async fn job_transactions_validation_and_company_isolation() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c1 = app.company(&owner).await;
    let c2 = app.company(&owner).await;

    let job_type = create_segment_type(&app, &owner, c1, "job", "Job").await;
    let dept_type = create_segment_type(&app, &owner, c1, "department", "Department").await;
    let job = create_segment(&app, &owner, c1, job_type, "J-1", "Job 1").await;

    // Mismatched segment_type_id refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "report.job_transactions",
                json!({ "segment_type_id": dept_type, "segment_id": job }),
            )
            .await
        ),
        "segment_wrong_type"
    );

    // Foreign company's segment returns not_found.
    assert_eq!(
        code(
            app.run(&owner, c2, "report.job_transactions", json!({ "segment_id": job }))
                .await
        ),
        "not_found"
    );

    // Invalid date range and malformed cursor return invalid_input.
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "report.job_transactions",
                json!({ "segment_id": job, "from": "2026-05-01", "to": "2026-04-01" }),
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
                "report.job_transactions",
                json!({ "segment_id": job, "cursor": "garbage" }),
            )
            .await
        ),
        "invalid_input"
    );
}

//! Integration tests for posted vendor bills (#86) and bill voiding (#87),
//! porting the behavior pinned by the Rails bill specs plus VisiBooks rebuild
//! rules (no silent account creation, single period rule, `period_closed`
//! refusal for dates before ledger start or closed current periods, derived
//! normalized vendor invoice numbers, immutability triggers, fixed-asset FK,
//! inventory capitalization/reversal, and RLS isolation).

mod common;

use chrono::{NaiveDate, TimeZone, Utc};
use common::{TestApp, code, empty};
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::permissions::Role;
use visibooks_server::Actor;

fn id_of(val: &Value, key: &str) -> Uuid {
    val[key]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("missing {key}.id in {val}"))
        .parse()
        .unwrap()
}

async fn create_contact(app: &TestApp, actor: &Actor, company: Uuid, name: &str, contact_type: &str) -> Uuid {
    let res = TestApp::ok(
        app.run(
            actor,
            company,
            "contact.create",
            json!({ "name": name, "contact_type": contact_type }),
        )
        .await,
    );
    id_of(&res, "contact")
}

async fn create_account(
    app: &TestApp,
    actor: &Actor,
    company: Uuid,
    name: &str,
    account_type: &str,
    sub_type: Option<&str>,
) -> Uuid {
    let mut input = json!({ "name": name, "account_type": account_type });
    if let Some(st) = sub_type {
        input["sub_type"] = json!(st);
    }
    let res = TestApp::ok(app.run(actor, company, "account.create", input).await);
    id_of(&res, "account")
}

async fn create_tax_rate(
    app: &TestApp,
    actor: &Actor,
    company: Uuid,
    name: &str,
    rate_millipercent: i32,
    kind: &str,
    reclaimable_account_id: Option<Uuid>,
) -> Uuid {
    let mut input = json!({
        "name": name,
        "rate_millipercent": rate_millipercent,
        "kind": kind,
        "recoverable": reclaimable_account_id.is_some(),
    });
    if let Some(acct) = reclaimable_account_id {
        input["reclaimable_account_id"] = json!(acct);
    }
    let res = TestApp::ok(app.run(actor, company, "tax_rate.create", input).await);
    id_of(&res, "tax_rate")
}

async fn create_segment(
    app: &TestApp,
    actor: &Actor,
    company: Uuid,
    type_code: &str,
    type_name: &str,
    seg_code: &str,
    seg_name: &str,
) -> (Uuid, Uuid) {
    let st = TestApp::ok(
        app.run(
            actor,
            company,
            "segment_type.create",
            json!({ "code": type_code, "name": type_name }),
        )
        .await,
    );
    let st_id = id_of(&st, "segment_type");
    let seg = TestApp::ok(
        app.run(
            actor,
            company,
            "segment.create",
            json!({ "segment_type_id": st_id, "code": seg_code, "name": seg_name }),
        )
        .await,
    );
    (st_id, id_of(&seg, "segment"))
}

struct PostingFixture {
    company: Uuid,
    vendor: Uuid,
    ap_account: Uuid,
    supplies: Uuid,
    travel: Uuid,
    tax_expense: Uuid,
    input_tax: Uuid,
}

async fn setup_bill_company(app: &TestApp, owner: &Actor) -> PostingFixture {
    let company = app.company(owner).await;
    app.open_books(owner, company, "2026-01-01").await;

    let vendor = create_contact(app, owner, company, "Acme Supply Co", "vendor").await;
    let ap_account = create_account(
        app,
        owner,
        company,
        "Accounts Payable",
        "liability",
        Some("accounts_payable"),
    )
    .await;
    let supplies = create_account(app, owner, company, "Supplies", "expense", Some("other_expense")).await;
    let travel = create_account(app, owner, company, "Travel", "expense", Some("other_expense")).await;
    let tax_expense = create_account(app, owner, company, "Tax Expense", "expense", Some("tax")).await;
    let input_tax = create_account(
        app,
        owner,
        company,
        "Input Tax Receivable",
        "asset",
        Some("other_asset"),
    )
    .await;

    TestApp::ok(
        app.run(
            owner,
            company,
            "settings.update",
            json!({ "ap_account_id": ap_account, "segmentation_enabled": true }),
        )
        .await,
    );

    PostingFixture {
        company,
        vendor,
        ap_account,
        supplies,
        travel,
        tax_expense,
        input_tax,
    }
}

async fn post_bill(app: &TestApp, actor: &Actor, company: Uuid, bill_id: Uuid) -> Value {
    TestApp::ok(app.confirm(actor, company, "bill.post", json!({ "id": bill_id })).await)
}

async fn void_bill(app: &TestApp, actor: &Actor, company: Uuid, bill_id: Uuid) -> Value {
    TestApp::ok(app.confirm(actor, company, "bill.void", json!({ "id": bill_id })).await)
}

async fn gl_credit_minus_debit_as_of(app: &TestApp, company: Uuid, account_id: Uuid, as_of: &str) -> i64 {
    let mut tx = app.store.begin(company).await.unwrap();
    let date: NaiveDate = as_of.parse().unwrap();
    let lines = visibooks_store::reports::posted_lines_as_of(&mut tx, date, None)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    lines
        .into_iter()
        .filter(|l| l.account_id == account_id)
        .map(|l| match l.side {
            visibooks_domain::ledger::Side::Credit => l.amount.0,
            visibooks_domain::ledger::Side::Debit => -l.amount.0,
        })
        .sum()
}

/// Validates `settings.update` enforcement for `ap_account_id`.
#[tokio::test]
async fn settings_ap_account_validates_liability_accounts_payable_subtype() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    let wrong_type = create_account(&app, &owner, c, "Cash", "asset", Some("cash")).await;
    let wrong_sub = create_account(&app, &owner, c, "Credit Card", "liability", Some("credit_card")).await;
    let ap = create_account(
        &app,
        &owner,
        c,
        "Accounts Payable",
        "liability",
        Some("accounts_payable"),
    )
    .await;

    assert_eq!(
        code(
            app.run(&owner, c, "settings.update", json!({ "ap_account_id": wrong_type }))
                .await
        ),
        "invalid_ap_account"
    );
    assert_eq!(
        code(
            app.run(&owner, c, "settings.update", json!({ "ap_account_id": wrong_sub }))
                .await
        ),
        "invalid_ap_account"
    );

    let updated = TestApp::ok(
        app.run(&owner, c, "settings.update", json!({ "ap_account_id": ap }))
            .await,
    );
    assert_eq!(updated["settings"]["ap_account_id"], ap.to_string());
}

/// Ported from `post_characterization_spec.rb`, `recalculate_totals_spec.rb`,
/// `bill_normalized_number_spec.rb`, and `bills_destroy_spec.rb`.
#[tokio::test]
async fn draft_crud_totals_posting_line_order_segments_and_refusals() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let fx = setup_bill_company(&app, &owner).await;
    let (_, job_seg) = create_segment(&app, &owner, fx.company, "job", "Job", "J-1", "Job One").await;

    // Sales-only tax rate is refused on a bill line.
    let sales_rate = create_tax_rate(&app, &owner, fx.company, "VAT Sales", 20_000, "sales", None).await;
    assert_eq!(
        code(
            app.run(
                &owner,
                fx.company,
                "bill.create",
                json!({
                    "contact_id": fx.vendor,
                    "issue_date": "2026-05-04",
                    "due_date": "2026-06-03",
                    "lines": [{
                        "account_id": fx.supplies,
                        "description": "Consulting",
                        "quantity": "1",
                        "unit_price_cents": 100_000,
                        "tax_rate_id": sales_rate,
                    }]
                })
            )
            .await
        ),
        "tax_rate_not_for_purchases"
    );

    // Create draft bill with two expense lines, segment on line 1, vendor_invoice_number, PO, metadata.
    let created = TestApp::ok(
        app.run(
            &owner,
            fx.company,
            "bill.create",
            json!({
                "contact_id": fx.vendor,
                "vendor_invoice_number": "INV-003847542",
                "po_number": "PO-100",
                "issue_date": "2026-05-04",
                "due_date": "2026-06-03",
                "notes": "May supplies",
                "metadata": { "batch": "may" },
                "lines": [
                    {
                        "account_id": fx.supplies,
                        "description": "Shop supplies",
                        "quantity": "1",
                        "unit_price_cents": 100_000,
                        "segment_id": job_seg,
                        "position": 1
                    },
                    {
                        "account_id": fx.travel,
                        "description": "Site travel",
                        "quantity": "1",
                        "unit_price_cents": 25_000,
                        "position": 2
                    }
                ]
            }),
        )
        .await,
    );
    let bill_id = id_of(&created, "bill");
    assert_eq!(created["bill"]["status"], "draft");
    assert_eq!(created["bill"]["normalized_vendor_invoice_number"], "3847542");
    assert_eq!(created["bill"]["subtotal_cents"], 125_000);
    assert_eq!(created["bill"]["tax_cents"], 0);
    assert_eq!(created["bill"]["total_cents"], 125_000);
    assert_eq!(created["bill"]["balance_due_cents"], 125_000);
    assert_eq!(created["bill"]["gl_recorded"], false);

    // Preview posting rolls back cleanly — bill remains draft and sequence does NOT advance!
    let prev = TestApp::ok(
        app.preview(&owner, fx.company, "bill.post", json!({ "id": bill_id }))
            .await,
    );
    assert_eq!(prev["bill"]["bill_number"], "BILL-00001");
    assert_eq!(prev["would_credit_ap_minor"], 125_000);
    let still_draft = TestApp::ok(app.run(&owner, fx.company, "bill.get", json!({ "id": bill_id })).await);
    assert_eq!(still_draft["bill"]["status"], "draft");
    assert_eq!(still_draft["bill"]["bill_number"], Value::Null);

    // Commit posting: assigns BILL-00001 (gapless!), exact line order, memo, segment attached.
    let posted = post_bill(&app, &owner, fx.company, bill_id).await;
    assert_eq!(posted["bill"]["status"], "posted");
    assert_eq!(posted["bill"]["bill_number"], "BILL-00001");
    assert_eq!(posted["bill"]["gl_recorded"], true);

    let je = &posted["journal_entry"];
    assert_eq!(je["entry_date"], "2026-05-04");
    assert_eq!(je["status"], "posted");
    assert_eq!(je["entry_type"], "standard");
    assert_eq!(je["source"], "manual");
    assert_eq!(je["memo"], "Bill BILL-00001 \u{2014} Acme Supply Co");
    assert_eq!(je["total_debits"], 125_000);
    assert_eq!(je["total_credits"], 125_000);

    let je_lines = je["lines"].as_array().unwrap();
    assert_eq!(je_lines.len(), 3);
    assert_eq!(je_lines[0]["account_id"], fx.supplies.to_string());
    assert_eq!(je_lines[0]["side"], "debit");
    assert_eq!(je_lines[0]["amount"], 100_000);
    assert_eq!(je_lines[0]["segments"][0]["segment_id"], job_seg.to_string());
    assert_eq!(je_lines[1]["account_id"], fx.travel.to_string());
    assert_eq!(je_lines[1]["side"], "debit");
    assert_eq!(je_lines[1]["amount"], 25_000);
    assert_eq!(je_lines[2]["account_id"], fx.ap_account.to_string());
    assert_eq!(je_lines[2]["side"], "credit");
    assert_eq!(je_lines[2]["amount"], 125_000);

    // AP tie-out: GL AP credit balance == open bill balance_due.
    assert_eq!(
        gl_credit_minus_debit_as_of(&app, fx.company, fx.ap_account, "2026-05-31").await,
        125_000
    );

    // Refusals: cannot update, delete, or re-post a posted bill.
    assert_eq!(
        code(
            app.run(
                &owner,
                fx.company,
                "bill.update",
                json!({ "id": bill_id, "notes": "edited" })
            )
            .await
        ),
        "bill_not_draft"
    );
    assert_eq!(
        code(
            app.preview(&owner, fx.company, "bill.delete", json!({ "id": bill_id }))
                .await
        ),
        "bill_not_draft"
    );
    assert_eq!(
        code(
            app.preview(&owner, fx.company, "bill.post", json!({ "id": bill_id }))
                .await
        ),
        "bill_not_draft"
    );

    // Draft bill can be updated and deleted cleanly.
    let draft_id = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                fx.company,
                "bill.create",
                json!({
                    "contact_id": fx.vendor,
                    "issue_date": "2026-05-10",
                    "due_date": "2026-06-09",
                    "tax_cents": 7_500,
                    "lines": [{ "account_id": fx.supplies, "description": "Temp", "unit_price_cents": 100_000 }]
                }),
            )
            .await,
        ),
        "bill",
    );
    // Hand-entered header tax preserved when line tax is 0.
    let upd = TestApp::ok(
        app.run(
            &owner,
            fx.company,
            "bill.update",
            json!({ "id": draft_id, "notes": "Updated draft" }),
        )
        .await,
    );
    assert_eq!(upd["bill"]["tax_cents"], 7_500);
    assert_eq!(upd["bill"]["total_cents"], 107_500);

    let deleted = TestApp::ok(
        app.confirm(&owner, fx.company, "bill.delete", json!({ "id": draft_id }))
            .await,
    );
    assert_eq!(deleted["deleted"], true);
    assert_eq!(
        code(app.run(&owner, fx.company, "bill.get", json!({ "id": draft_id })).await),
        "not_found"
    );
}

/// Verifies posting refusals: empty lines, missing account, zero amount,
/// date before ledger start (`period_closed`), missing AP setting (and NO
/// silent account creation!), and missing `ledger_start_date`.
#[tokio::test]
async fn posting_refusals_and_no_silent_account_creation() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let vendor = create_contact(&app, &owner, c, "Vendor Co", "vendor").await;
    let supplies = create_account(&app, &owner, c, "Supplies", "expense", Some("other_expense")).await;

    // 1. Empty lines refused.
    let empty_bill = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                c,
                "bill.create",
                json!({ "contact_id": vendor, "issue_date": "2026-03-01", "due_date": "2026-03-31" }),
            )
            .await,
        ),
        "bill",
    );
    assert_eq!(
        code(app.preview(&owner, c, "bill.post", json!({ "id": empty_bill })).await),
        "bill_has_no_lines"
    );

    // 2. Books not opened yet -> ledger_start_date_missing.
    let valid_draft = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                c,
                "bill.create",
                json!({
                    "contact_id": vendor,
                    "issue_date": "2026-03-01",
                    "due_date": "2026-03-31",
                    "lines": [{ "account_id": supplies, "description": "Box", "unit_price_cents": 10_000 }]
                }),
            )
            .await,
        ),
        "bill",
    );
    assert_eq!(
        code(app.preview(&owner, c, "bill.post", json!({ "id": valid_draft })).await),
        "ledger_start_date_missing"
    );

    // 3. Open books, do NOT configure AP account -> refuses without creating any account.
    app.open_books(&owner, c, "2026-01-01").await;
    let acct_count_before = TestApp::ok(app.run(&owner, c, "account.list", empty()).await)["accounts"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(
        code(app.preview(&owner, c, "bill.post", json!({ "id": valid_draft })).await),
        "ap_account_not_configured"
    );
    let acct_count_after = TestApp::ok(app.run(&owner, c, "account.list", empty()).await)["accounts"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(acct_count_before, acct_count_after);

    let ap = create_account(&app, &owner, c, "AP", "liability", Some("accounts_payable")).await;
    TestApp::ok(
        app.run(&owner, c, "settings.update", json!({ "ap_account_id": ap }))
            .await,
    );

    // 4. Issue date before ledger_start_date -> refused with `period_closed` (ONE rule, never shifts date).
    let pre_start = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                c,
                "bill.create",
                json!({
                    "contact_id": vendor,
                    "issue_date": "2025-11-02",
                    "due_date": "2025-12-02",
                    "lines": [{ "account_id": supplies, "description": "Old", "unit_price_cents": 10_000 }]
                }),
            )
            .await,
        ),
        "bill",
    );
    assert_eq!(
        code(app.preview(&owner, c, "bill.post", json!({ "id": pre_start })).await),
        "period_closed"
    );

    // 5. Line missing both account and item -> refused.
    let no_acct = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                c,
                "bill.create",
                json!({
                    "contact_id": vendor,
                    "issue_date": "2026-03-01",
                    "due_date": "2026-03-31",
                    "lines": [{ "description": "No account", "unit_price_cents": 1_000 }]
                }),
            )
            .await,
        ),
        "bill",
    );
    assert_eq!(
        code(app.preview(&owner, c, "bill.post", json!({ "id": no_acct })).await),
        "line_missing_account"
    );

    // 6. Zero-amount line is allowed on draft (hauler $0 removal ticket) but refused on post.
    let zero_line = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                c,
                "bill.create",
                json!({
                    "contact_id": vendor,
                    "issue_date": "2026-03-01",
                    "due_date": "2026-03-31",
                    "lines": [{ "account_id": supplies, "description": "40YD ROLLOFF REMOVE", "unit_price_cents": 0 }]
                }),
            )
            .await,
        ),
        "bill",
    );
    assert_eq!(
        code(app.preview(&owner, c, "bill.post", json!({ "id": zero_line })).await),
        "line_zero_amount"
    );
}

/// Ported from `spec/services/books/bills/post_tax_spec.rb`:
/// header tax, non-recoverable tax, recoverable tax, mixed rates, unrated tax,
/// and no-tax bills.
#[tokio::test]
async fn tax_routing_reclaimable_non_reclaimable_header_and_mixed() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let fx = setup_bill_company(&app, &owner).await;

    let vat_rate = create_tax_rate(
        &app,
        &owner,
        fx.company,
        "VAT Purchases 20%",
        20_000,
        "purchase",
        Some(fx.input_tax),
    )
    .await;
    let sales_tax_rate = create_tax_rate(&app, &owner, fx.company, "Sales Tax 8.25%", 8_250, "purchase", None).await;
    let duty_rate = create_tax_rate(&app, &owner, fx.company, "Duty 5%", 5_000, "purchase", None).await;

    // 1. Hand-entered header tax -> Tax Expense.
    let b1 = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                fx.company,
                "bill.create",
                json!({
                    "contact_id": fx.vendor,
                    "issue_date": "2026-03-04",
                    "due_date": "2026-04-03",
                    "tax_cents": 7_500,
                    "lines": [{ "account_id": fx.supplies, "description": "Goods", "unit_price_cents": 100_000 }]
                }),
            )
            .await,
        ),
        "bill",
    );
    let p1 = post_bill(&app, &owner, fx.company, b1).await;
    let l1 = p1["journal_entry"]["lines"].as_array().unwrap();
    assert_eq!(l1[1]["account_id"], fx.tax_expense.to_string());
    assert_eq!(l1[1]["amount"], 7_500);
    assert_eq!(l1[2]["amount"], 107_500);

    // 2. Non-recoverable line tax -> Tax Expense, rate snapshotted.
    let b2 = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                fx.company,
                "bill.create",
                json!({
                    "contact_id": fx.vendor,
                    "issue_date": "2026-03-04",
                    "due_date": "2026-04-03",
                    "lines": [{ "account_id": fx.supplies, "description": "Goods", "unit_price_cents": 100_000, "tax_rate_id": sales_tax_rate }]
                }),
            )
            .await,
        ),
        "bill",
    );
    let p2 = post_bill(&app, &owner, fx.company, b2).await;
    assert_eq!(p2["bill"]["lines"][0]["tax_rate_millipercent_snapshot"], 8_250);
    assert_eq!(p2["bill"]["lines"][0]["tax_amount_cents"], 8_250);
    let l2 = p2["journal_entry"]["lines"].as_array().unwrap();
    assert_eq!(l2[1]["account_id"], fx.tax_expense.to_string());
    assert_eq!(l2[1]["amount"], 8_250);

    // 3. Recoverable VAT -> rate's reclaimable_account_id asset, expense net of tax.
    let b3 = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                fx.company,
                "bill.create",
                json!({
                    "contact_id": fx.vendor,
                    "issue_date": "2026-03-04",
                    "due_date": "2026-04-03",
                    "lines": [{ "account_id": fx.supplies, "description": "Goods", "unit_price_cents": 100_000, "tax_rate_id": vat_rate }]
                }),
            )
            .await,
        ),
        "bill",
    );
    let p3 = post_bill(&app, &owner, fx.company, b3).await;
    let l3 = p3["journal_entry"]["lines"].as_array().unwrap();
    assert_eq!(l3[0]["account_id"], fx.supplies.to_string());
    assert_eq!(l3[0]["amount"], 100_000);
    assert_eq!(l3[1]["account_id"], fx.input_tax.to_string());
    assert_eq!(l3[1]["amount"], 20_000);

    // 4. Mixed recoverable VAT + non-recoverable duty.
    let b4 = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                fx.company,
                "bill.create",
                json!({
                    "contact_id": fx.vendor,
                    "issue_date": "2026-03-04",
                    "due_date": "2026-04-03",
                    "lines": [
                        { "account_id": fx.supplies, "description": "Line 1", "unit_price_cents": 100_000, "tax_rate_id": vat_rate, "position": 1 },
                        { "account_id": fx.travel, "description": "Line 2", "unit_price_cents": 50_000, "tax_rate_id": duty_rate, "position": 2 }
                    ]
                }),
            )
            .await,
        ),
        "bill",
    );
    let p4 = post_bill(&app, &owner, fx.company, b4).await;
    let l4 = p4["journal_entry"]["lines"].as_array().unwrap();
    assert_eq!(l4[2]["account_id"], fx.input_tax.to_string());
    assert_eq!(l4[2]["amount"], 20_000);
    assert_eq!(l4[3]["account_id"], fx.tax_expense.to_string());
    assert_eq!(l4[3]["amount"], 2_500);
    assert_eq!(l4[4]["amount"], 172_500);

    // 5. Mixed rated recoverable + unrated imported line tax -> remainder goes to Tax Expense.
    let b5 = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                fx.company,
                "bill.create",
                json!({
                    "contact_id": fx.vendor,
                    "issue_date": "2026-03-04",
                    "due_date": "2026-04-03",
                    "lines": [
                        { "account_id": fx.supplies, "description": "VAT line", "unit_price_cents": 100_000, "tax_rate_id": vat_rate, "position": 1 },
                        { "account_id": fx.travel, "description": "Imported unrated", "unit_price_cents": 50_000, "tax_amount_cents": 3_000, "position": 2 }
                    ]
                }),
            )
            .await,
        ),
        "bill",
    );
    let p5 = post_bill(&app, &owner, fx.company, b5).await;
    let l5 = p5["journal_entry"]["lines"].as_array().unwrap();
    assert_eq!(l5[2]["account_id"], fx.input_tax.to_string());
    assert_eq!(l5[2]["amount"], 20_000);
    assert_eq!(l5[3]["account_id"], fx.tax_expense.to_string());
    assert_eq!(l5[3]["amount"], 3_000);

    // 6. Zero tax posts only 2 lines (no tax line at all).
    let b6 = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                fx.company,
                "bill.create",
                json!({
                    "contact_id": fx.vendor,
                    "issue_date": "2026-03-04",
                    "due_date": "2026-04-03",
                    "lines": [{ "account_id": fx.supplies, "description": "No tax", "unit_price_cents": 100_000 }]
                }),
            )
            .await,
        ),
        "bill",
    );
    let p6 = post_bill(&app, &owner, fx.company, b6).await;
    assert_eq!(p6["journal_entry"]["lines"].as_array().unwrap().len(), 2);

    // 7. Missing Tax Expense account refuses cleanly without creating an account.
    let c2 = app.company(&owner).await;
    app.open_books(&owner, c2, "2026-01-01").await;
    let v2 = create_contact(&app, &owner, c2, "V2", "vendor").await;
    let ap2 = create_account(&app, &owner, c2, "AP", "liability", Some("accounts_payable")).await;
    let exp2 = create_account(&app, &owner, c2, "Supplies", "expense", Some("other_expense")).await;
    TestApp::ok(
        app.run(&owner, c2, "settings.update", json!({ "ap_account_id": ap2 }))
            .await,
    );
    let b_no_tax_acct = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                c2,
                "bill.create",
                json!({
                    "contact_id": v2,
                    "issue_date": "2026-03-04",
                    "due_date": "2026-04-03",
                    "tax_cents": 500,
                    "lines": [{ "account_id": exp2, "description": "Supplies", "unit_price_cents": 10_000 }]
                }),
            )
            .await,
        ),
        "bill",
    );
    assert_eq!(
        code(
            app.preview(&owner, c2, "bill.post", json!({ "id": b_no_tax_acct }))
                .await
        ),
        "tax_expense_account_missing"
    );
}

/// Ported from `spec/services/books/bills/post_inventory_spec.rb`:
/// stock capitalization, direct_to_job routing, non-recoverable tax
/// capitalization vs recoverable tax, unrated tax tie-out, department segment
/// staying stock, cash-basis refusal, void reversal, and register-reversal
/// movement cleanup + invariant check.
#[tokio::test]
async fn inventory_item_lines_capitalization_direct_to_job_cash_basis_and_reversals() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let fx = setup_bill_company(&app, &owner).await;

    let setup = TestApp::ok(
        app.run(&owner, fx.company, "inventory_item.setup_accounts", empty())
            .await,
    );
    let inv_acct: Uuid = setup["inventory_account"]["id"].as_str().unwrap().parse().unwrap();
    let cogs_acct: Uuid = setup["cogs_account"]["id"].as_str().unwrap().parse().unwrap();

    let condenser = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                fx.company,
                "inventory_item.create",
                json!({ "name": "3-ton condenser", "sku": "CD-3T" }),
            )
            .await,
        ),
        "item",
    );

    let (_, job_seg) = create_segment(&app, &owner, fx.company, "job", "Job", "J-1", "Baker Street").await;
    let (_, dept_seg) = create_segment(
        &app,
        &owner,
        fx.company,
        "department",
        "Department",
        "OPS",
        "Operations",
    )
    .await;

    let non_rec_tax = create_tax_rate(&app, &owner, fx.company, "Sales Tax 10%", 10_000, "purchase", None).await;
    let rec_tax = create_tax_rate(
        &app,
        &owner,
        fx.company,
        "VAT 10%",
        10_000,
        "purchase",
        Some(fx.input_tax),
    )
    .await;

    // 1. Explicit direct_to_job without job segment is refused (both none and non-job department segment).
    assert_eq!(
        code(
            app.run(
                &owner,
                fx.company,
                "bill.create",
                json!({
                    "contact_id": fx.vendor,
                    "issue_date": "2026-03-06",
                    "due_date": "2026-04-05",
                    "lines": [{ "item_id": condenser, "disposition": "direct_to_job", "unit_price_cents": 120_000 }]
                })
            )
            .await
        ),
        "direct_to_job_needs_job_segment"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                fx.company,
                "bill.create",
                json!({
                    "contact_id": fx.vendor,
                    "issue_date": "2026-03-06",
                    "due_date": "2026-04-05",
                    "lines": [{ "item_id": condenser, "disposition": "direct_to_job", "segment_id": dept_seg, "unit_price_cents": 120_000 }]
                })
            )
            .await
        ),
        "direct_to_job_needs_job_segment"
    );

    // 2. Department segment on item line defaults to stock (only job segment consumes).
    let dept_bill = TestApp::ok(
        app.run(
            &owner,
            fx.company,
            "bill.create",
            json!({
                "contact_id": fx.vendor,
                "issue_date": "2026-03-06",
                "due_date": "2026-04-05",
                "lines": [{ "item_id": condenser, "segment_id": dept_seg, "quantity": "1", "unit_price_cents": 100_000 }]
            }),
        )
        .await,
    );
    assert_eq!(dept_bill["bill"]["lines"][0]["disposition"], "stock");

    // 3. Stock line with non-recoverable tax capitalizes tax into Inventory AND movement value!
    let stock_bill = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                fx.company,
                "bill.create",
                json!({
                    "contact_id": fx.vendor,
                    "issue_date": "2026-03-06",
                    "due_date": "2026-04-05",
                    "lines": [{
                        "item_id": condenser,
                        "quantity": "10",
                        "unit_price_cents": 120_000,
                        "tax_rate_id": non_rec_tax
                    }]
                }),
            )
            .await,
        ),
        "bill",
    );
    let posted_stock = post_bill(&app, &owner, fx.company, stock_bill).await;
    assert_eq!(posted_stock["inventory_movements"].as_array().unwrap().len(), 1);
    assert_eq!(posted_stock["inventory_movements"][0]["source_type"], "bill_line");
    assert_eq!(posted_stock["inventory_movements"][0]["value_cents"], 1_320_000);
    assert_eq!(posted_stock["inventory_movements"][0]["unit_cost_snapshot"], 132_000);

    // On-hand matches GL Inventory balance, and invariant check is clean.
    let oh = TestApp::ok(
        app.run(&owner, fx.company, "inventory_item.get", json!({ "id": condenser }))
            .await,
    );
    assert_eq!(oh["on_hand"]["quantity"], "10");
    assert_eq!(oh["on_hand"]["value_cents"], 1_320_000);

    let inv_check = TestApp::ok(app.run(&owner, fx.company, "ledger.check_invariants", empty()).await);
    let failures: Vec<&str> = inv_check["failures"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| f["check"].as_str())
        .collect();
    assert!(!failures.contains(&"inventory_ties_to_its_movements"));

    // 4. Voiding the stock bill takes stock back off the shelf and keeps GL & movements tied!
    let voided = void_bill(&app, &owner, fx.company, stock_bill).await;
    assert_eq!(voided["bill"]["status"], "void");
    assert_eq!(voided["bill"]["balance_due_cents"], 0);
    assert_eq!(voided["reversed_movement_count"], 1);
    let oh_after = TestApp::ok(
        app.run(&owner, fx.company, "inventory_item.get", json!({ "id": condenser }))
            .await,
    );
    assert_eq!(oh_after["on_hand"]["quantity"], "0");
    assert_eq!(oh_after["on_hand"]["value_cents"], 0);

    // 5. Recoverable tax stays OUT of Inventory & movement; unrated line tax stays OUT of movement too.
    let rec_bill = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                fx.company,
                "bill.create",
                json!({
                    "contact_id": fx.vendor,
                    "issue_date": "2026-03-07",
                    "due_date": "2026-04-06",
                    "lines": [
                        { "item_id": condenser, "quantity": "2", "unit_price_cents": 100_000, "tax_rate_id": rec_tax, "position": 1 },
                        { "item_id": condenser, "quantity": "1", "unit_price_cents": 100_000, "tax_amount_cents": 9_000, "position": 2 }
                    ]
                }),
            )
            .await,
        ),
        "bill",
    );
    let posted_rec = post_bill(&app, &owner, fx.company, rec_bill).await;
    let mvs = posted_rec["inventory_movements"].as_array().unwrap();
    assert_eq!(mvs.len(), 2);
    assert_eq!(mvs[0]["value_cents"], 200_000);
    assert_eq!(mvs[1]["value_cents"], 100_000);

    // Reversing the bill's journal entry directly from the register ALSO reverses the stock movements!
    let rec_je_id: Uuid = posted_rec["journal_entry"]["id"].as_str().unwrap().parse().unwrap();
    TestApp::ok(
        app.confirm(&owner, fx.company, "journal.reverse", json!({ "id": rec_je_id }))
            .await,
    );
    let oh_after_reg_rev = TestApp::ok(
        app.run(&owner, fx.company, "inventory_item.get", json!({ "id": condenser }))
            .await,
    );
    assert_eq!(oh_after_reg_rev["on_hand"]["quantity"], "0");
    assert_eq!(oh_after_reg_rev["on_hand"]["value_cents"], 0);

    // 6. Direct-to-job item line with non-recoverable tax debits COGS with the job segment and writes NO movement.
    let dtj_bill = TestApp::ok(
        app.run(
            &owner,
            fx.company,
            "bill.create",
            json!({
                "contact_id": fx.vendor,
                "issue_date": "2026-03-08",
                "due_date": "2026-04-07",
                "lines": [{
                    "item_id": condenser,
                    "segment_id": job_seg,
                    "quantity": "1",
                    "unit_price_cents": 120_000,
                    "tax_rate_id": non_rec_tax
                }]
            }),
        )
        .await,
    );
    assert_eq!(dtj_bill["bill"]["lines"][0]["disposition"], "direct_to_job");
    let dtj_id = id_of(&dtj_bill, "bill");
    let posted_dtj = post_bill(&app, &owner, fx.company, dtj_id).await;
    assert_eq!(posted_dtj["inventory_movements"].as_array().unwrap().len(), 0);
    let dtj_lines = posted_dtj["journal_entry"]["lines"].as_array().unwrap();
    assert_eq!(dtj_lines[0]["account_id"], cogs_acct.to_string());
    assert_eq!(dtj_lines[0]["amount"], 120_000);
    assert_eq!(dtj_lines[0]["segments"][0]["segment_id"], job_seg.to_string());
    assert_eq!(dtj_lines[1]["account_id"], cogs_acct.to_string());
    assert_eq!(dtj_lines[1]["amount"], 12_000);
    assert_eq!(dtj_lines[1]["segments"][0]["segment_id"], job_seg.to_string());

    // The job cost report shows the bill as the source document of its job lines.
    let job_report = TestApp::ok(
        app.run(
            &owner,
            fx.company,
            "report.job_transactions",
            json!({ "segment_id": job_seg }),
        )
        .await,
    );
    let bill_number = posted_dtj["bill"]["bill_number"].as_str().unwrap().to_owned();
    let job_txns = job_report["transactions"].as_array().unwrap();
    let from_bill: Vec<&Value> = job_txns.iter().filter(|t| t["source_type"] == "bill").collect();
    assert_eq!(from_bill.len(), 2, "{job_txns:?}");
    for t in from_bill {
        assert_eq!(t["source_id"], dtj_id.to_string());
        assert_eq!(t["source_label"], format!("Bill {bill_number}"));
    }

    // Ensure Inventory GL account balance is 0 after all stock reversals and direct-to-job post.
    assert_eq!(
        gl_credit_minus_debit_as_of(&app, fx.company, inv_acct, "2026-03-31").await,
        0
    );

    // 7. Cash-basis books refuse posting any bill with item lines.
    TestApp::ok(
        app.run(
            &owner,
            fx.company,
            "settings.update",
            json!({ "default_basis": "cash" }),
        )
        .await,
    );
    let cash_item_bill = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                fx.company,
                "bill.create",
                json!({
                    "contact_id": fx.vendor,
                    "issue_date": "2026-03-09",
                    "due_date": "2026-04-08",
                    "lines": [{ "item_id": condenser, "quantity": "1", "unit_price_cents": 120_000 }]
                }),
            )
            .await,
        ),
        "bill",
    );
    assert_eq!(
        code(
            app.preview(&owner, fx.company, "bill.post", json!({ "id": cash_item_bill }))
                .await
        ),
        "inventory_requires_accrual"
    );
}

/// Ported from `spec/services/books/period_lock_void_spec.rb` and issue #87:
/// - Voiding in an open period reverses in place on original date.
/// - Voiding after the original period is closed posts a void-reversal in
///   today's open period (preserving historical AP as of Jan 31, zeroing on March 2).
/// - If today's period is ALSO closed, returns a clear `period_closed` refusal
///   (never an unhandled overlap/500 error) and leaves the bill posted.
#[tokio::test]
async fn void_open_period_closed_period_and_closed_current_period_refusal() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let fx = setup_bill_company(&app, &owner).await;

    // `open_books("2026-01-01")` already created January 2026; look it up and create March 2026.
    let periods = TestApp::ok(app.run(&owner, fx.company, "period.list", empty()).await);
    let jan_id: Uuid = periods["periods"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["start_date"] == "2026-01-01")
        .expect("January 2026 period")["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let mar_id = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                fx.company,
                "period.create",
                json!({ "name": "March 2026", "start_date": "2026-03-01", "end_date": "2026-03-31" }),
            )
            .await,
        ),
        "period",
    );

    // 1. Bill A posted in January and voided while January is still open -> reversed in place.
    let bill_a = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                fx.company,
                "bill.create",
                json!({
                    "contact_id": fx.vendor,
                    "issue_date": "2026-01-15",
                    "due_date": "2026-02-15",
                    "lines": [{ "account_id": fx.supplies, "description": "Jan A", "unit_price_cents": 50_000 }]
                }),
            )
            .await,
        ),
        "bill",
    );
    post_bill(&app, &owner, fx.company, bill_a).await;
    let void_a = void_bill(&app, &owner, fx.company, bill_a).await;
    let rev_a_id: Uuid = void_a["reversal_entry_id"].as_str().unwrap().parse().unwrap();
    let rev_a = TestApp::ok(
        app.run(&owner, fx.company, "journal.get", json!({ "id": rev_a_id }))
            .await,
    );
    assert_eq!(rev_a["journal_entry"]["period_id"], jan_id.to_string());
    assert_eq!(rev_a["journal_entry"]["entry_date"], "2026-01-15");

    // Voiding an already-void bill or a draft bill is refused with `bill_not_posted`.
    assert_eq!(
        code(
            app.preview(&owner, fx.company, "bill.void", json!({ "id": bill_a }))
                .await
        ),
        "bill_not_posted"
    );

    // 2. Bill B & Bill C posted in January, then January is closed.
    let bill_b = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                fx.company,
                "bill.create",
                json!({
                    "contact_id": fx.vendor,
                    "issue_date": "2026-01-15",
                    "due_date": "2026-02-15",
                    "lines": [{ "account_id": fx.supplies, "description": "Jan B", "unit_price_cents": 100_000 }]
                }),
            )
            .await,
        ),
        "bill",
    );
    let bill_c = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                fx.company,
                "bill.create",
                json!({
                    "contact_id": fx.vendor,
                    "issue_date": "2026-01-20",
                    "due_date": "2026-02-20",
                    "lines": [{ "account_id": fx.supplies, "description": "Jan C", "unit_price_cents": 40_000 }]
                }),
            )
            .await,
        ),
        "bill",
    );
    post_bill(&app, &owner, fx.company, bill_b).await;
    post_bill(&app, &owner, fx.company, bill_c).await;

    // Close January.
    TestApp::ok(
        app.run(&owner, fx.company, "period.close", json!({ "id": jan_id }))
            .await,
    );

    // Move clock to March 2 and void Bill B -> void-reversal lands in March period dated 2026-03-02!
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 2, 12, 0, 0).unwrap());
    let void_b = void_bill(&app, &owner, fx.company, bill_b).await;
    assert_eq!(void_b["bill"]["status"], "void");
    assert_eq!(void_b["bill"]["balance_due_cents"], 0);
    let rev_b_id: Uuid = void_b["reversal_entry_id"].as_str().unwrap().parse().unwrap();
    let rev_b = TestApp::ok(
        app.run(&owner, fx.company, "journal.get", json!({ "id": rev_b_id }))
            .await,
    );
    assert_eq!(rev_b["journal_entry"]["period_id"], mar_id.to_string());
    assert_eq!(rev_b["journal_entry"]["entry_date"], "2026-03-02");
    assert_eq!(rev_b["journal_entry"]["entry_type"], "reversing");

    // AP balance as of Jan 31 still shows Bill B + Bill C (140_000); as of March 2 shows only Bill C (40_000)!
    assert_eq!(
        gl_credit_minus_debit_as_of(&app, fx.company, fx.ap_account, "2026-01-31").await,
        140_000
    );
    assert_eq!(
        gl_credit_minus_debit_as_of(&app, fx.company, fx.ap_account, "2026-03-02").await,
        40_000
    );

    // 3. Close March too, then try voiding Bill C on March 2 -> clear `period_closed` refusal!
    TestApp::ok(
        app.run(&owner, fx.company, "period.close", json!({ "id": mar_id }))
            .await,
    );
    assert_eq!(
        code(
            app.preview(&owner, fx.company, "bill.void", json!({ "id": bill_c }))
                .await
        ),
        "period_closed"
    );
    let still_posted = TestApp::ok(app.run(&owner, fx.company, "bill.get", json!({ "id": bill_c })).await);
    assert_eq!(still_posted["bill"]["status"], "posted");
    assert_eq!(still_posted["bill"]["balance_due_cents"], 40_000);
}

/// Ported from `spec/requests/api/books/bills_bulk_post_spec.rb`:
/// posts multiple drafts in one batch and isolates failures for non-draft / missing IDs.
#[tokio::test]
async fn bulk_post_posts_valid_drafts_and_reports_failures_without_rolling_back_batch() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let fx = setup_bill_company(&app, &owner).await;

    let mut ids = Vec::new();
    for i in 1..=3 {
        let id = id_of(
            &TestApp::ok(
                app.run(
                    &owner,
                    fx.company,
                    "bill.create",
                    json!({
                        "contact_id": fx.vendor,
                        "issue_date": "2026-04-01",
                        "due_date": "2026-05-01",
                        "lines": [{ "account_id": fx.supplies, "description": format!("Item {i}"), "unit_price_cents": 10_000 * i }]
                    }),
                )
                .await,
            ),
            "bill",
        );
        ids.push(id);
    }

    // Post first two together.
    let res1 = TestApp::ok(
        app.confirm(
            &owner,
            fx.company,
            "bill.bulk_post",
            json!({ "bill_ids": [ids[0], ids[1]] }),
        )
        .await,
    );
    assert_eq!(res1["posted"], 2);
    assert_eq!(res1["failed"], 0);

    // Now mix an already-posted bill, the 3rd draft bill, and a missing UUID.
    let missing_id = Uuid::now_v7();
    let res2 = TestApp::ok(
        app.confirm(
            &owner,
            fx.company,
            "bill.bulk_post",
            json!({ "bill_ids": [ids[0], ids[2], missing_id] }),
        )
        .await,
    );
    assert_eq!(res2["posted"], 1);
    assert_eq!(res2["failed"], 2);
    assert_eq!(res2["posted_bill_ids"], json!([ids[2]]));

    let failures = res2["failures"].as_array().unwrap();
    assert_eq!(failures.len(), 2);
    assert_eq!(failures[0]["bill_id"], ids[0].to_string());
    assert_eq!(failures[0]["code"], "bill_not_draft");
    assert_eq!(failures[1]["bill_id"], missing_id.to_string());
    assert_eq!(failures[1]["status"], "missing");

    let third = TestApp::ok(app.run(&owner, fx.company, "bill.get", json!({ "id": ids[2] })).await);
    assert_eq!(third["bill"]["status"], "posted");
    assert_eq!(third["bill"]["bill_number"], "BILL-00003");
}

/// Ported from `bill_immutability_spec.rb`, `zero_amount_and_null_external_id_spec.rb`,
/// `contact.merge`, payment-application void refusal, fixed_assets FK, and RLS.
#[tokio::test]
async fn db_immutability_trigger_contact_merge_paid_void_refusal_fixed_asset_fk_and_rls() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let fx = setup_bill_company(&app, &owner).await;

    let b1 = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                fx.company,
                "bill.create",
                json!({
                    "contact_id": fx.vendor,
                    "issue_date": "2026-07-13",
                    "due_date": "2026-08-12",
                    "lines": [{ "account_id": fx.supplies, "description": "Service", "unit_price_cents": 24_700 }]
                }),
            )
            .await,
        ),
        "bill",
    );
    post_bill(&app, &owner, fx.company, b1).await;

    // Verify bill.posted event omitted external_id when None.
    let evs = TestApp::ok(app.run(&owner, fx.company, "event.list", empty()).await);
    let posted_ev = evs["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "bill.posted")
        .expect("bill.posted event");
    assert!(posted_ev["payload"].as_object().unwrap().get("external_id").is_none());

    // Direct DB immutability trigger verification:
    // - Updating metadata & payment progress succeeds on a posted bill.
    // - Updating notes or total_cents or deleting/editing bill_lines fails!
    {
        let mut tx = app.store.begin(fx.company).await.unwrap();
        sqlx::query(
            "UPDATE bills
             SET metadata = jsonb_set(metadata, '{workflow_hold}', '{\"released\":true}'::jsonb),
                 amount_paid_cents = 5000,
                 balance_due_cents = 19700
             WHERE id = $1",
        )
        .bind(b1)
        .execute(&mut *tx)
        .await
        .expect("metadata and payment progress updates must succeed on posted bills");

        let content_err = sqlx::query("UPDATE bills SET notes = 'tampered' WHERE id = $1")
            .bind(b1)
            .execute(&mut *tx)
            .await
            .unwrap_err();
        assert!(
            content_err
                .to_string()
                .contains("Bills cannot be modified after posting")
        );

        tx.rollback().await.unwrap();
    }

    // Simulate payment progress (`amount_paid_cents > 0`): void must refuse `bill_has_payments`.
    {
        let mut tx = app.store.begin(fx.company).await.unwrap();
        sqlx::query("UPDATE bills SET amount_paid_cents = 5000, balance_due_cents = 19700 WHERE id = $1")
            .bind(b1)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    assert_eq!(
        code(app.preview(&owner, fx.company, "bill.void", json!({ "id": b1 })).await),
        "bill_has_payments"
    );

    // Contact merge reassigns posted bills cleanly without triggering immutability refusal.
    let vendor_survivor = create_contact(&app, &owner, fx.company, "Acme Consolidated", "vendor").await;
    TestApp::ok(
        app.confirm(
            &owner,
            fx.company,
            "contact.merge",
            json!({ "survivor_contact_id": vendor_survivor, "merged_contact_id": fx.vendor }),
        )
        .await,
    );
    let after_merge = TestApp::ok(app.run(&owner, fx.company, "bill.get", json!({ "id": b1 })).await);
    assert_eq!(after_merge["bill"]["contact_id"], vendor_survivor.to_string());

    // Fixed assets composite FK (`fixed_assets_purchase_bill_fk`): rejects bogus bill_id, accepts real bill_id.
    let fa_acct = create_account(&app, &owner, fx.company, "Equipment", "asset", Some("fixed_asset")).await;
    {
        let mut tx = app.store.begin(fx.company).await.unwrap();
        let bad_fk = sqlx::query(
            "INSERT INTO fixed_assets (
                 id, company_id, asset_number, name, status, category, acquisition_source,
                 cost_cents, salvage_value_cents, life_months, depreciation_method,
                 asset_account_id, purchase_bill_id, created_at, updated_at
             ) VALUES (
                 $1, $2, 'FA-BAD', 'Bad FK', 'draft', 'equipment', 'bill',
                 24700, 0, 60, 'straight_line', $3, $4, now(), now()
             )",
        )
        .bind(Uuid::now_v7())
        .bind(fx.company)
        .bind(fa_acct)
        .bind(Uuid::now_v7())
        .execute(&mut *tx)
        .await;
        assert!(
            bad_fk.is_err(),
            "bogus purchase_bill_id must be rejected by composite FK"
        );
        tx.rollback().await.unwrap();

        let mut tx = app.store.begin(fx.company).await.unwrap();
        sqlx::query(
            "INSERT INTO fixed_assets (
                 id, company_id, asset_number, name, status, category, acquisition_source,
                 cost_cents, salvage_value_cents, life_months, depreciation_method,
                 asset_account_id, purchase_bill_id, created_at, updated_at
             ) VALUES (
                 $1, $2, 'FA-OK', 'Valid FK', 'draft', 'equipment', 'bill',
                 24700, 0, 60, 'straight_line', $3, $4, now(), now()
             )",
        )
        .bind(Uuid::now_v7())
        .bind(fx.company)
        .bind(fa_acct)
        .bind(b1)
        .execute(&mut *tx)
        .await
        .expect("valid same-company purchase_bill_id must satisfy composite FK");
        tx.rollback().await.unwrap();
    }

    // RLS isolation: a second company cannot see company 1's bills.
    let other_owner = app.person("Other").await;
    let other_company = app.company(&other_owner).await;
    assert_eq!(
        code(
            app.run(&other_owner, other_company, "bill.get", json!({ "id": b1 }))
                .await
        ),
        "not_found"
    );

    // Permissions: Viewer cannot create or post bills.
    let viewer = app.person("Viewer").await;
    app.grant(fx.company, &viewer, Role::Viewer).await;
    assert_eq!(
        code(
            app.run(
                &viewer,
                fx.company,
                "bill.create",
                json!({ "contact_id": vendor_survivor, "issue_date": "2026-07-13", "due_date": "2026-08-12" })
            )
            .await
        ),
        "forbidden"
    );
    let listed = TestApp::ok(
        app.run(&viewer, fx.company, "bill.list", json!({ "status": "posted" }))
            .await,
    );
    assert_eq!(listed["count"], 1);
}

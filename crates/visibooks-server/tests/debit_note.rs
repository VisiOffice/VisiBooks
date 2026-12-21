//! Integration tests for vendor debit notes (issue #90):
//! - Draft CRUD, filtering, RLS isolation, permissions, shared gapless DN- numbering
//! - Ported from Rails `spec/services/books/debit_notes/post_tax_spec.rb`
//! - Ported from Rails `spec/services/books/debit_notes/post_inventory_spec.rb`
//! - Ported from Rails `spec/services/books/ap_tieout_spec.rb`
//! - Ported from Rails `spec/services/books/period_lock_void_spec.rb`
//! - Shared payable-bill rule with vendor payments, append-only unapply history,
//!   contact merge, cash-basis reporting, and contact statements.

mod common;

use chrono::{TimeZone, Utc};
use common::{TestApp, code, empty};
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::invariants::{CHECK_INVENTORY_TIES_TO_ITS_MOVEMENTS, CHECK_SUBLEDGER_MATCHES_CONTROL};
use visibooks_domain::permissions::{Permission, Role};
use visibooks_server::Actor;

fn id_of(val: &Value, key: &str) -> Uuid {
    val[key]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("missing {key}.id in {val}"))
        .parse()
        .unwrap()
}

async fn create_account(app: &TestApp, actor: &Actor, company: Uuid, input: Value) -> Uuid {
    let v = TestApp::ok(app.run(actor, company, "account.create", input).await);
    id_of(&v, "account")
}

async fn create_vendor(app: &TestApp, actor: &Actor, company: Uuid, name: &str) -> Uuid {
    let v = TestApp::ok(
        app.run(
            actor,
            company,
            "contact.create",
            json!({ "name": name, "contact_type": "vendor" }),
        )
        .await,
    );
    id_of(&v, "contact")
}

struct ApFixture {
    company: Uuid,
    vendor: Uuid,
    ap: Uuid,
    expense: Uuid,
    inventory: Uuid,
    cogs: Uuid,
    input_tax: Uuid,
    tax_expense: Uuid,
}

async fn setup_ap_company(app: &TestApp, owner: &Actor) -> ApFixture {
    let company = app.company(owner).await;
    app.open_books(owner, company, "2026-01-01").await;

    let ap = create_account(
        app,
        owner,
        company,
        json!({ "number": "2000", "name": "Accounts Payable", "account_type": "liability", "sub_type": "accounts_payable" }),
    )
    .await;
    let expense = create_account(
        app,
        owner,
        company,
        json!({ "number": "6100", "name": "Operating Expense", "account_type": "expense", "sub_type": "other_expense" }),
    )
    .await;
    let inventory = create_account(
        app,
        owner,
        company,
        json!({ "number": "1200", "name": "Inventory", "account_type": "asset", "sub_type": "inventory" }),
    )
    .await;
    let cogs = create_account(
        app,
        owner,
        company,
        json!({ "number": "5000", "name": "Cost of Goods Sold", "account_type": "expense", "sub_type": "cogs" }),
    )
    .await;
    let input_tax = create_account(
        app,
        owner,
        company,
        json!({ "number": "1350", "name": "Input Tax Receivable", "account_type": "asset", "sub_type": "other_asset" }),
    )
    .await;
    let tax_expense = create_account(
        app,
        owner,
        company,
        json!({ "number": "6800", "name": "Tax Expense", "account_type": "expense", "sub_type": "tax" }),
    )
    .await;
    let clearing = create_account(
        app,
        owner,
        company,
        json!({ "number": "1090", "name": "Payment Clearing", "account_type": "asset", "sub_type": "cash" }),
    )
    .await;

    TestApp::ok(
        app.run(
            owner,
            company,
            "settings.update",
            json!({
                "ap_account_id": ap,
                "payment_clearing_account_id": clearing,
                "segmentation_enabled": true,
            }),
        )
        .await,
    );

    let vendor = create_vendor(app, owner, company, "Acme Supply Co").await;

    ApFixture {
        company,
        vendor,
        ap,
        expense,
        inventory,
        cogs,
        input_tax,
        tax_expense,
    }
}

async fn account_debit_minus_credit(app: &TestApp, actor: &Actor, company: Uuid, account: Uuid, as_of: &str) -> i64 {
    let tb = TestApp::ok(
        app.run(actor, company, "report.trial_balance", json!({ "as_of": as_of }))
            .await,
    );
    assert_eq!(tb["in_balance"], true, "trial balance must balance: {tb}");
    tb["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["account_id"] == account.to_string())
        .map(|a| a["debit_total"].as_i64().unwrap() - a["credit_total"].as_i64().unwrap())
        .unwrap_or(0)
}

async fn assert_books_tie(app: &TestApp, actor: &Actor, company: Uuid, as_of: &str) {
    let tb = TestApp::ok(
        app.run(actor, company, "report.trial_balance", json!({ "as_of": as_of }))
            .await,
    );
    assert_eq!(tb["in_balance"], true, "trial balance out of balance: {tb}");

    let inv = TestApp::ok(app.run(actor, company, "ledger.check_invariants", empty()).await);
    assert_eq!(inv["ok"], true, "invariants not ok: {inv}");
    let passed = inv["passed"].as_array().unwrap();
    assert!(
        passed.contains(&json!("trial_balance_ties")),
        "expected trial_balance_ties to pass: {inv}"
    );
    assert!(
        passed.contains(&json!(CHECK_SUBLEDGER_MATCHES_CONTROL)),
        "expected subledger_matches_control to pass: {inv}"
    );
    assert!(
        passed.contains(&json!(CHECK_INVENTORY_TIES_TO_ITS_MOVEMENTS)),
        "expected inventory_ties_to_its_movements to pass: {inv}"
    );
}

async fn post_bill_with_lines(
    app: &TestApp,
    owner: &Actor,
    company: Uuid,
    vendor: Uuid,
    issue_date: &str,
    due_date: &str,
    lines: Value,
) -> Value {
    let created = TestApp::ok(
        app.run(
            owner,
            company,
            "bill.create",
            json!({
                "contact_id": vendor,
                "issue_date": issue_date,
                "due_date": due_date,
                "lines": lines,
            }),
        )
        .await,
    );
    let bill_id = id_of(&created, "bill");
    TestApp::ok(app.confirm(owner, company, "bill.post", json!({ "id": bill_id })).await)
}

async fn create_draft_dn(
    app: &TestApp,
    actor: &Actor,
    company: Uuid,
    vendor: Uuid,
    issue_date: &str,
    lines: Value,
) -> Value {
    TestApp::ok(
        app.run(
            actor,
            company,
            "debit_note.create",
            json!({
                "contact_id": vendor,
                "issue_date": issue_date,
                "lines": lines,
            }),
        )
        .await,
    )
}

async fn create_job_segment(app: &TestApp, owner: &Actor, company: Uuid, code_str: &str, name: &str) -> Uuid {
    let st = TestApp::ok(
        app.run(
            owner,
            company,
            "segment_type.create",
            json!({ "code": "job", "name": "Job" }),
        )
        .await,
    );
    let st_id = id_of(&st, "segment_type");
    let seg = TestApp::ok(
        app.run(
            owner,
            company,
            "segment.create",
            json!({ "segment_type_id": st_id, "code": code_str, "name": name }),
        )
        .await,
    );
    id_of(&seg, "segment")
}

// ── 1. CRUD, immutability, shared sequence, permissions, and RLS ──────────────

#[tokio::test]
async fn debit_note_crud_sequence_permissions_and_rls() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 15, 12, 0, 0).unwrap());

    let owner = app.person("Owner").await;
    let viewer = app.person("Viewer").await;
    let other_owner = app.person("OtherOwner").await;
    let fx = setup_ap_company(&app, &owner).await;
    let fx2 = setup_ap_company(&app, &other_owner).await;

    app.grant(fx.company, &viewer, Role::Viewer).await;
    let (agent, _key) = app
        .agent(fx.company, &owner, &[Permission::Read, Permission::Prepare])
        .await;

    // Viewer cannot create.
    assert_eq!(
        code(
            app.run(
                &viewer,
                fx.company,
                "debit_note.create",
                json!({
                    "contact_id": fx.vendor,
                    "issue_date": "2026-03-10",
                    "lines": [{ "account_id": fx.expense, "unit_price_cents": 10_000 }]
                }),
            )
            .await
        ),
        "forbidden"
    );

    // Line missing both account and item is refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                fx.company,
                "debit_note.create",
                json!({
                    "contact_id": fx.vendor,
                    "issue_date": "2026-03-10",
                    "lines": [{ "description": "Missing target", "unit_price_cents": 10_000 }]
                }),
            )
            .await
        ),
        "line_missing_account"
    );

    // Agent can create & update drafts, but cannot post or delete (person_only).
    let created = create_draft_dn(
        &app,
        &agent,
        fx.company,
        fx.vendor,
        "2026-03-10",
        json!([{ "account_id": fx.expense, "description": "Price error", "quantity": "2.5", "unit_price_cents": 10_001 }]),
    )
    .await;
    let dn_id = id_of(&created, "debit_note");
    assert_eq!(created["debit_note"]["status"], "draft");
    assert_eq!(created["debit_note"]["subtotal_cents"], 25_003);
    assert_eq!(created["debit_note"]["total_cents"], 25_003);
    assert_eq!(created["debit_note"]["balance_remaining_cents"], 25_003);

    // Update draft.
    let updated = TestApp::ok(
        app.run(
            &agent,
            fx.company,
            "debit_note.update",
            json!({
                "id": dn_id,
                "reason": "Overbilled",
                "lines": [{ "account_id": fx.expense, "description": "Price error fixed", "quantity": "1", "unit_price_cents": 20_000 }]
            }),
        )
        .await,
    );
    assert_eq!(updated["debit_note"]["total_cents"], 20_000);
    assert_eq!(updated["debit_note"]["reason"], "Overbilled");

    // Agent cannot post or delete.
    assert_eq!(
        code(
            app.preview(&agent, fx.company, "debit_note.post", json!({ "id": dn_id }))
                .await
        ),
        "person_only"
    );
    assert_eq!(
        code(
            app.preview(&agent, fx.company, "debit_note.delete", json!({ "id": dn_id }))
                .await
        ),
        "person_only"
    );

    // Previewing post rolls back the sequence counter so commit still gets DN-00001.
    let preview = TestApp::ok(
        app.preview(&owner, fx.company, "debit_note.post", json!({ "id": dn_id }))
            .await,
    );
    assert_eq!(preview["debit_note"]["debit_note_number"], "DN-00001");
    assert_eq!(preview["preview"], true);

    // Post a bill first to confirm bills and debit notes share the same bill_sequences row independently.
    let bill = post_bill_with_lines(
        &app,
        &owner,
        fx.company,
        fx.vendor,
        "2026-03-05",
        "2026-04-04",
        json!([{ "account_id": fx.expense, "description": "Supply", "unit_price_cents": 50_000 }]),
    )
    .await;
    assert_eq!(bill["bill"]["bill_number"], "BILL-00001");

    // Now commit debit_note.post -> still gets DN-00001 (gapless!).
    let posted = TestApp::ok(
        app.confirm(&owner, fx.company, "debit_note.post", json!({ "id": dn_id }))
            .await,
    );
    assert_eq!(posted["debit_note"]["debit_note_number"], "DN-00001");
    assert_eq!(posted["debit_note"]["status"], "posted");

    // Posted debit note cannot be updated or deleted.
    assert_eq!(
        code(
            app.run(
                &owner,
                fx.company,
                "debit_note.update",
                json!({ "id": dn_id, "notes": "Cannot edit" }),
            )
            .await
        ),
        "debit_note_not_draft"
    );
    assert_eq!(
        code(
            app.confirm(&owner, fx.company, "debit_note.delete", json!({ "id": dn_id }))
                .await
        ),
        "debit_note_not_draft"
    );

    // RLS isolation: other company cannot read or see this debit note.
    assert_eq!(
        code(
            app.run(&other_owner, fx2.company, "debit_note.get", json!({ "id": dn_id }))
                .await
        ),
        "not_found"
    );
    let other_list = TestApp::ok(app.run(&other_owner, fx2.company, "debit_note.list", empty()).await);
    assert_eq!(other_list["count"], 0);

    // Draft delete works on a separate draft.
    let draft2 = create_draft_dn(
        &app,
        &owner,
        fx.company,
        fx.vendor,
        "2026-03-11",
        json!([{ "account_id": fx.expense, "unit_price_cents": 5_000 }]),
    )
    .await;
    let draft2_id = id_of(&draft2, "debit_note");
    let del = TestApp::ok(
        app.confirm(&owner, fx.company, "debit_note.delete", json!({ "id": draft2_id }))
            .await,
    );
    assert_eq!(del["deleted"], true);

    assert_books_tie(&app, &owner, fx.company, "2026-03-31").await;
}

// ── 2. Port of spec/services/books/debit_notes/post_tax_spec.rb ───────────────

#[tokio::test]
async fn post_tax_routing_matches_rails_spec() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 20, 12, 0, 0).unwrap());

    let owner = app.person("Owner").await;
    let fx = setup_ap_company(&app, &owner).await;

    let recoverable = TestApp::ok(
        app.run(
            &owner,
            fx.company,
            "tax_rate.create",
            json!({
                "name": "VAT Purchases 20%",
                "rate_millipercent": 20_000,
                "kind": "purchase",
                "recoverable": true,
                "reclaimable_account_id": fx.input_tax,
            }),
        )
        .await,
    );
    let rec_rate_id = id_of(&recoverable, "tax_rate");

    let non_recoverable = TestApp::ok(
        app.run(
            &owner,
            fx.company,
            "tax_rate.create",
            json!({
                "name": "Sales Tax 8.25%",
                "rate_millipercent": 8_250,
                "kind": "purchase",
                "recoverable": false,
            }),
        )
        .await,
    );
    let non_rec_rate_id = id_of(&non_recoverable, "tax_rate");

    let sales_rate = TestApp::ok(
        app.run(
            &owner,
            fx.company,
            "tax_rate.create",
            json!({
                "name": "VAT Sales 20%",
                "rate_millipercent": 20_000,
                "kind": "sales",
            }),
        )
        .await,
    );
    let sales_rate_id = id_of(&sales_rate, "tax_rate");

    // 1. Refuses a sales tax rate on a debit note line.
    assert_eq!(
        code(
            app.run(
                &owner,
                fx.company,
                "debit_note.create",
                json!({
                    "contact_id": fx.vendor,
                    "issue_date": "2026-03-10",
                    "lines": [{
                        "account_id": fx.expense,
                        "description": "Bad rate",
                        "unit_price_cents": 1_000,
                        "tax_rate_id": sales_rate_id,
                    }]
                }),
            )
            .await
        ),
        "tax_rate_not_for_purchases"
    );

    // 2. Reclaimable tax credits Input Tax Receivable (reduces reclaimable balance from bill).
    post_bill_with_lines(
        &app,
        &owner,
        fx.company,
        fx.vendor,
        "2026-03-04",
        "2026-04-03",
        json!([{
            "account_id": fx.expense,
            "description": "Software licence",
            "unit_price_cents": 500_000,
            "tax_rate_id": rec_rate_id,
        }]),
    )
    .await;
    assert_eq!(
        account_debit_minus_credit(&app, &owner, fx.company, fx.input_tax, "2026-03-31").await,
        100_000
    );

    let dn1 = create_draft_dn(
        &app,
        &owner,
        fx.company,
        fx.vendor,
        "2026-03-10",
        json!([{
            "account_id": fx.expense,
            "description": "Returned licence",
            "unit_price_cents": 100_000,
            "tax_rate_id": rec_rate_id,
        }]),
    )
    .await;
    let dn1_id = id_of(&dn1, "debit_note");
    let posted1 = TestApp::ok(
        app.confirm(&owner, fx.company, "debit_note.post", json!({ "id": dn1_id }))
            .await,
    );
    assert_eq!(posted1["debit_note"]["tax_cents"], 20_000);
    assert_eq!(posted1["debit_note"]["total_cents"], 120_000);
    // Input Tax Receivable drops from 100,000 to 80,000.
    assert_eq!(
        account_debit_minus_credit(&app, &owner, fx.company, fx.input_tax, "2026-03-31").await,
        80_000
    );

    // 3. Non-recoverable tax credits Tax Expense, never touching Input Tax Receivable.
    let dn2 = create_draft_dn(
        &app,
        &owner,
        fx.company,
        fx.vendor,
        "2026-03-12",
        json!([{
            "account_id": fx.expense,
            "description": "Returned supplies",
            "unit_price_cents": 100_000,
            "tax_rate_id": non_rec_rate_id,
        }]),
    )
    .await;
    let dn2_id = id_of(&dn2, "debit_note");
    let posted2 = TestApp::ok(
        app.confirm(&owner, fx.company, "debit_note.post", json!({ "id": dn2_id }))
            .await,
    );
    assert_eq!(posted2["debit_note"]["tax_cents"], 8_250);
    assert_eq!(
        account_debit_minus_credit(&app, &owner, fx.company, fx.tax_expense, "2026-03-31").await,
        -8_250
    );
    // Input Tax Receivable unchanged at 80,000.
    assert_eq!(
        account_debit_minus_credit(&app, &owner, fx.company, fx.input_tax, "2026-03-31").await,
        80_000
    );

    // 4. No tax posts clean 2-line entry.
    let dn3 = create_draft_dn(
        &app,
        &owner,
        fx.company,
        fx.vendor,
        "2026-03-14",
        json!([{
            "account_id": fx.expense,
            "description": "Untaxed rebate",
            "unit_price_cents": 50_000,
        }]),
    )
    .await;
    let dn3_id = id_of(&dn3, "debit_note");
    let posted3 = TestApp::ok(
        app.confirm(&owner, fx.company, "debit_note.post", json!({ "id": dn3_id }))
            .await,
    );
    assert_eq!(posted3["debit_note"]["tax_cents"], 0);
    assert_eq!(posted3["debit_note"]["total_cents"], 50_000);
    assert_eq!(posted3["journal_entry"]["lines"].as_array().unwrap().len(), 2);

    assert_books_tie(&app, &owner, fx.company, "2026-03-31").await;
}

// ── 3. Port of spec/services/books/debit_notes/post_inventory_spec.rb ─────────

#[tokio::test]
async fn post_inventory_returns_shelf_valuation_cogs_tax_chronology_and_reversal() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 4, 25, 12, 0, 0).unwrap());

    let owner = app.person("Owner").await;

    // ── Case A: Ordinary return, price difference (gain & loss), and multi-line same item ──
    {
        let fx = setup_ap_company(&app, &owner).await;
        let item = TestApp::ok(
            app.run(
                &owner,
                fx.company,
                "inventory_item.create",
                json!({ "name": "3-ton condenser", "sku": "CD-3T" }),
            )
            .await,
        );
        let item_id = id_of(&item, "item");

        // Receive 5 @ 100,000 and 5 @ 140,000 -> shelf holds 10 @ 1,200,000 ($1,200 avg).
        post_bill_with_lines(
            &app,
            &owner,
            fx.company,
            fx.vendor,
            "2026-03-02",
            "2026-04-01",
            json!([{ "item_id": item_id, "quantity": "5", "unit_price_cents": 100_000 }]),
        )
        .await;
        post_bill_with_lines(
            &app,
            &owner,
            fx.company,
            fx.vendor,
            "2026-03-20",
            "2026-04-19",
            json!([{ "item_id": item_id, "quantity": "5", "unit_price_cents": 140_000 }]),
        )
        .await;

        // Return 1 @ 140,000 (vendor credits $1,400; shelf avg is $1,200 -> Cr COGS $200).
        let dn1 = create_draft_dn(
            &app,
            &owner,
            fx.company,
            fx.vendor,
            "2026-04-01",
            json!([{ "item_id": item_id, "quantity": "1", "unit_price_cents": 140_000 }]),
        )
        .await;
        TestApp::ok(
            app.confirm(
                &owner,
                fx.company,
                "debit_note.post",
                json!({ "id": id_of(&dn1, "debit_note") }),
            )
            .await,
        );

        assert_eq!(
            account_debit_minus_credit(&app, &owner, fx.company, fx.inventory, "2026-04-30").await,
            1_080_000
        );
        assert_eq!(
            account_debit_minus_credit(&app, &owner, fx.company, fx.ap, "2026-04-30").await,
            -1_060_000
        );
        assert_eq!(
            account_debit_minus_credit(&app, &owner, fx.company, fx.cogs, "2026-04-30").await,
            -20_000
        );

        // Return 1 @ 100,000 (credit is short by $200 -> Dr COGS $200; COGS nets back to 0).
        let dn2 = create_draft_dn(
            &app,
            &owner,
            fx.company,
            fx.vendor,
            "2026-04-02",
            json!([{ "item_id": item_id, "quantity": "1", "unit_price_cents": 100_000 }]),
        )
        .await;
        TestApp::ok(
            app.confirm(
                &owner,
                fx.company,
                "debit_note.post",
                json!({ "id": id_of(&dn2, "debit_note") }),
            )
            .await,
        );
        assert_eq!(
            account_debit_minus_credit(&app, &owner, fx.company, fx.inventory, "2026-04-30").await,
            960_000
        );
        assert_eq!(
            account_debit_minus_credit(&app, &owner, fx.company, fx.cogs, "2026-04-30").await,
            0
        );

        // Two lines on the same debit note returning 5 + 5 = 10 against 8 remaining on shelf:
        // only 8 come off shelf, 2 go to COGS (never drives shelf negative!).
        let dn3 = create_draft_dn(
            &app,
            &owner,
            fx.company,
            fx.vendor,
            "2026-04-05",
            json!([
                { "item_id": item_id, "quantity": "5", "unit_price_cents": 120_000 },
                { "item_id": item_id, "quantity": "5", "unit_price_cents": 120_000 }
            ]),
        )
        .await;
        TestApp::ok(
            app.confirm(
                &owner,
                fx.company,
                "debit_note.post",
                json!({ "id": id_of(&dn3, "debit_note") }),
            )
            .await,
        );

        let oh = TestApp::ok(
            app.run(&owner, fx.company, "inventory_item.get", json!({ "id": item_id }))
                .await,
        );
        assert_eq!(oh["on_hand"]["quantity"], "0");
        assert_eq!(oh["on_hand"]["value_cents"], 0);
        assert_eq!(
            account_debit_minus_credit(&app, &owner, fx.company, fx.inventory, "2026-04-30").await,
            0
        );
        assert_eq!(
            account_debit_minus_credit(&app, &owner, fx.company, fx.cogs, "2026-04-30").await,
            -240_000
        );

        assert_books_tie(&app, &owner, fx.company, "2026-04-30").await;
    }

    // ── Case B: Goods already issued to job (empty/partial shelf), chronology refusal, and twin costing ──
    {
        let fx = setup_ap_company(&app, &owner).await;
        let job = create_job_segment(&app, &owner, fx.company, "J-1", "Baker Street").await;
        let item = TestApp::ok(
            app.run(
                &owner,
                fx.company,
                "inventory_item.create",
                json!({ "name": "Coil", "sku": "CL-1" }),
            )
            .await,
        );
        let item_id = id_of(&item, "item");

        post_bill_with_lines(
            &app,
            &owner,
            fx.company,
            fx.vendor,
            "2026-03-02",
            "2026-04-01",
            json!([{ "item_id": item_id, "quantity": "2", "unit_price_cents": 120_000 }]),
        )
        .await;
        TestApp::ok(
            app.run(
                &owner,
                fx.company,
                "inventory_item.issue",
                json!({ "item_id": item_id, "segment_id": job, "quantity": "1", "occurred_on": "2026-03-20" }),
            )
            .await,
        );

        // Backdated return before the 2026-03-20 issue is refused.
        let backdated = create_draft_dn(
            &app,
            &owner,
            fx.company,
            fx.vendor,
            "2026-03-10",
            json!([{ "item_id": item_id, "quantity": "1", "unit_price_cents": 120_000 }]),
        )
        .await;
        let backdated_id = id_of(&backdated, "debit_note");
        assert_eq!(
            code(
                app.preview(&owner, fx.company, "debit_note.post", json!({ "id": backdated_id }))
                    .await
            ),
            "backdated_outbound"
        );

        // Split return of 2 after the issue: 1 off shelf, 1 off job -> Inventory 0, COGS 0, AP 0.
        let split = create_draft_dn(
            &app,
            &owner,
            fx.company,
            fx.vendor,
            "2026-04-08",
            json!([{ "item_id": item_id, "quantity": "2", "unit_price_cents": 120_000 }]),
        )
        .await;
        TestApp::ok(
            app.confirm(
                &owner,
                fx.company,
                "debit_note.post",
                json!({ "id": id_of(&split, "debit_note") }),
            )
            .await,
        );
        assert_eq!(
            account_debit_minus_credit(&app, &owner, fx.company, fx.inventory, "2026-04-30").await,
            0
        );
        assert_eq!(
            account_debit_minus_credit(&app, &owner, fx.company, fx.cogs, "2026-04-30").await,
            0
        );
        assert_eq!(
            account_debit_minus_credit(&app, &owner, fx.company, fx.ap, "2026-04-30").await,
            0
        );

        // Twin test: 7 units holding 702c — returning 3 values identically to issuing 3.
        let item_a = id_of(
            &TestApp::ok(
                app.run(
                    &owner,
                    fx.company,
                    "inventory_item.create",
                    json!({ "name": "Twin A", "sku": "TW-A" }),
                )
                .await,
            ),
            "item",
        );
        let item_b = id_of(
            &TestApp::ok(
                app.run(
                    &owner,
                    fx.company,
                    "inventory_item.create",
                    json!({ "name": "Twin B", "sku": "TW-B" }),
                )
                .await,
            ),
            "item",
        );
        for iid in [item_a, item_b] {
            post_bill_with_lines(
                &app,
                &owner,
                fx.company,
                fx.vendor,
                "2026-03-06",
                "2026-04-05",
                json!([
                    { "item_id": iid, "quantity": "5", "unit_price_cents": 100 },
                    { "item_id": iid, "quantity": "2", "unit_price_cents": 101 }
                ]),
            )
            .await;
        }
        let dn_twin = create_draft_dn(
            &app,
            &owner,
            fx.company,
            fx.vendor,
            "2026-04-08",
            json!([{ "item_id": item_a, "quantity": "3", "unit_price_cents": 100 }]),
        )
        .await;
        let ret_posted = TestApp::ok(
            app.confirm(
                &owner,
                fx.company,
                "debit_note.post",
                json!({ "id": id_of(&dn_twin, "debit_note") }),
            )
            .await,
        );
        let issue_res = TestApp::ok(
            app.run(
                &owner,
                fx.company,
                "inventory_item.issue",
                json!({ "item_id": item_b, "segment_id": job, "quantity": "3", "occurred_on": "2026-04-08" }),
            )
            .await,
        );
        assert_eq!(
            ret_posted["inventory_movements"][0]["value_cents"],
            issue_res["movement"]["value_cents"]
        );

        assert_books_tie(&app, &owner, fx.company, "2026-04-30").await;
    }

    // ── Case C: Tax on returned stock (capitalized vs reclaimable), cash-basis refusal, and double-reversal guard ──
    {
        let fx = setup_ap_company(&app, &owner).await;
        let non_rec = id_of(
            &TestApp::ok(
                app.run(
                    &owner,
                    fx.company,
                    "tax_rate.create",
                    json!({ "name": "Sales tax 10%", "rate_millipercent": 10_000, "kind": "purchase", "recoverable": false }),
                )
                .await,
            ),
            "tax_rate",
        );
        let rec = id_of(
            &TestApp::ok(
                app.run(
                    &owner,
                    fx.company,
                    "tax_rate.create",
                    json!({
                        "name": "VAT 10%",
                        "rate_millipercent": 10_000,
                        "kind": "purchase",
                        "recoverable": true,
                        "reclaimable_account_id": fx.input_tax,
                    }),
                )
                .await,
            ),
            "tax_rate",
        );
        let item = id_of(
            &TestApp::ok(
                app.run(
                    &owner,
                    fx.company,
                    "inventory_item.create",
                    json!({ "name": "Unit", "sku": "U-1" }),
                )
                .await,
            ),
            "item",
        );

        // Non-recoverable tax capitalizes into goods on bill and returns with goods on debit note (Tax Expense == 0).
        post_bill_with_lines(
            &app,
            &owner,
            fx.company,
            fx.vendor,
            "2026-03-06",
            "2026-04-05",
            json!([{ "item_id": item, "quantity": "10", "unit_price_cents": 120_000, "tax_rate_id": non_rec }]),
        )
        .await;
        let dn_cap = create_draft_dn(
            &app,
            &owner,
            fx.company,
            fx.vendor,
            "2026-04-08",
            json!([{ "item_id": item, "quantity": "1", "unit_price_cents": 120_000, "tax_rate_id": non_rec }]),
        )
        .await;
        let dn_cap_id = id_of(&dn_cap, "debit_note");
        let posted_cap = TestApp::ok(
            app.confirm(&owner, fx.company, "debit_note.post", json!({ "id": dn_cap_id }))
                .await,
        );
        assert_eq!(
            account_debit_minus_credit(&app, &owner, fx.company, fx.tax_expense, "2026-04-30").await,
            0
        );
        assert_eq!(
            account_debit_minus_credit(&app, &owner, fx.company, fx.inventory, "2026-04-30").await,
            1_320_000 - 132_000
        );

        // Reversing the debit note's JE from the register puts stock back; then voiding the note does NOT double-reverse!
        let je_id = posted_cap["journal_entry"]["id"].as_str().unwrap();
        TestApp::ok(
            app.confirm(&owner, fx.company, "journal.reverse", json!({ "id": je_id }))
                .await,
        );
        let oh_after_rev = TestApp::ok(
            app.run(&owner, fx.company, "inventory_item.get", json!({ "id": item }))
                .await,
        );
        assert_eq!(oh_after_rev["on_hand"]["quantity"], "10");
        assert_eq!(oh_after_rev["on_hand"]["value_cents"], 1_320_000);

        let voided = TestApp::ok(
            app.confirm(&owner, fx.company, "debit_note.void", json!({ "id": dn_cap_id }))
                .await,
        );
        assert_eq!(voided["debit_note"]["status"], "void");
        assert_eq!(voided["reversed_movement_count"], 0);
        let oh_after_void = TestApp::ok(
            app.run(&owner, fx.company, "inventory_item.get", json!({ "id": item }))
                .await,
        );
        assert_eq!(oh_after_void["on_hand"]["quantity"], "10");
        assert_eq!(oh_after_void["on_hand"]["value_cents"], 1_320_000);

        // Recoverable tax on returned item credits Input Tax Receivable, not inventory.
        let item2 = id_of(
            &TestApp::ok(
                app.run(
                    &owner,
                    fx.company,
                    "inventory_item.create",
                    json!({ "name": "VAT Unit", "sku": "U-2" }),
                )
                .await,
            ),
            "item",
        );
        post_bill_with_lines(
            &app,
            &owner,
            fx.company,
            fx.vendor,
            "2026-03-06",
            "2026-04-05",
            json!([{ "item_id": item2, "quantity": "10", "unit_price_cents": 120_000, "tax_rate_id": rec }]),
        )
        .await;
        let dn_rec = create_draft_dn(
            &app,
            &owner,
            fx.company,
            fx.vendor,
            "2026-04-08",
            json!([{ "item_id": item2, "quantity": "1", "unit_price_cents": 120_000, "tax_rate_id": rec }]),
        )
        .await;
        TestApp::ok(
            app.confirm(
                &owner,
                fx.company,
                "debit_note.post",
                json!({ "id": id_of(&dn_rec, "debit_note") }),
            )
            .await,
        );
        assert_eq!(
            account_debit_minus_credit(&app, &owner, fx.company, fx.input_tax, "2026-04-30").await,
            120_000 - 12_000
        );

        // Cash-basis books refuse item lines on debit note post.
        TestApp::ok(
            app.run(
                &owner,
                fx.company,
                "settings.update",
                json!({ "default_basis": "cash" }),
            )
            .await,
        );
        let dn_cash = create_draft_dn(
            &app,
            &owner,
            fx.company,
            fx.vendor,
            "2026-04-09",
            json!([{ "item_id": item2, "quantity": "1", "unit_price_cents": 120_000 }]),
        )
        .await;
        assert_eq!(
            code(
                app.preview(
                    &owner,
                    fx.company,
                    "debit_note.post",
                    json!({ "id": id_of(&dn_cash, "debit_note") })
                )
                .await
            ),
            "inventory_requires_accrual"
        );

        assert_books_tie(&app, &owner, fx.company, "2026-04-30").await;
    }
}

// ── 4. Port of spec/services/books/ap_tieout_spec.rb + apply/unapply/merge/cash-basis ──

#[tokio::test]
async fn apply_unapply_ap_tieout_cash_basis_statement_and_contact_merge() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 1, 25, 12, 0, 0).unwrap());

    let owner = app.person("Owner").await;
    let fx = setup_ap_company(&app, &owner).await;
    let other_vendor = create_vendor(&app, &owner, fx.company, "Other Vendor").await;

    // Bill 1: $1,000; Bill 2: $500; Draft bill; Void bill; Other vendor bill.
    let bill1 = post_bill_with_lines(
        &app,
        &owner,
        fx.company,
        fx.vendor,
        "2026-01-10",
        "2026-02-10",
        json!([{ "account_id": fx.expense, "description": "Bill 1", "unit_price_cents": 100_000 }]),
    )
    .await;
    let bill1_id = id_of(&bill1, "bill");

    let bill2 = post_bill_with_lines(
        &app,
        &owner,
        fx.company,
        fx.vendor,
        "2026-01-20",
        "2026-02-20",
        json!([{ "account_id": fx.expense, "description": "Bill 2", "unit_price_cents": 50_000 }]),
    )
    .await;
    let bill2_id = id_of(&bill2, "bill");

    let draft_bill = TestApp::ok(
        app.run(
            &owner,
            fx.company,
            "bill.create",
            json!({
                "contact_id": fx.vendor,
                "issue_date": "2026-01-20",
                "due_date": "2026-02-20",
                "lines": [{ "account_id": fx.expense, "unit_price_cents": 10_000 }]
            }),
        )
        .await,
    );
    let draft_bill_id = id_of(&draft_bill, "bill");

    let other_bill = post_bill_with_lines(
        &app,
        &owner,
        fx.company,
        other_vendor,
        "2026-01-20",
        "2026-02-20",
        json!([{ "account_id": fx.expense, "unit_price_cents": 10_000 }]),
    )
    .await;
    let other_bill_id = id_of(&other_bill, "bill");

    // Post debit note of $200 — BEFORE applying, AP tie-out MUST STILL PASS (unapplied DN subtracted!).
    let dn = create_draft_dn(
        &app,
        &owner,
        fx.company,
        fx.vendor,
        "2026-01-22",
        json!([{ "account_id": fx.expense, "description": "Damaged goods", "unit_price_cents": 20_000 }]),
    )
    .await;
    let dn_id = id_of(&dn, "debit_note");

    // Refuses applying draft debit note.
    assert_eq!(
        code(
            app.run(
                &owner,
                fx.company,
                "debit_note.apply",
                json!({ "id": dn_id, "applications": [{ "bill_id": bill2_id, "amount_cents": 20_000 }] }),
            )
            .await
        ),
        "debit_note_not_posted"
    );

    TestApp::ok(
        app.confirm(&owner, fx.company, "debit_note.post", json!({ "id": dn_id }))
            .await,
    );

    // Shared payable-bill rule refusals: draft bill, wrong vendor, amount > note, amount > bill.
    assert_eq!(
        code(
            app.run(
                &owner,
                fx.company,
                "debit_note.apply",
                json!({ "id": dn_id, "applications": [{ "bill_id": draft_bill_id, "amount_cents": 5_000 }] }),
            )
            .await
        ),
        "bill_not_payable"
    );
    // Remove the draft bill so AP tie-out checks clean posted books (unapplied debit note subtracted!).
    TestApp::ok(
        app.confirm(&owner, fx.company, "bill.delete", json!({ "id": draft_bill_id }))
            .await,
    );
    assert_books_tie(&app, &owner, fx.company, "2026-01-31").await;
    assert_eq!(
        code(
            app.run(
                &owner,
                fx.company,
                "debit_note.apply",
                json!({ "id": dn_id, "applications": [{ "bill_id": other_bill_id, "amount_cents": 5_000 }] }),
            )
            .await
        ),
        "different_vendor"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                fx.company,
                "debit_note.apply",
                json!({ "id": dn_id, "applications": [{ "bill_id": bill2_id, "amount_cents": 25_000 }] }),
            )
            .await
        ),
        "exceeds_debit_note"
    );

    // Pay $600 against bill1 with GL clearing posted so AP ties cleanly.
    let vp = TestApp::ok(
        app.run(
            &owner,
            fx.company,
            "vendor_payment.record",
            json!({
                "contact_id": fx.vendor,
                "paid_at": "2026-01-23",
                "amount_cents": 60_000,
                "method": "ach",
            }),
        )
        .await,
    );
    let vp_id = id_of(&vp, "vendor_payment");
    TestApp::ok(
        app.run(
            &owner,
            fx.company,
            "vendor_payment.apply",
            json!({
                "vendor_payment_id": vp_id,
                "applications": [{ "bill_id": bill1_id, "amount_cents": 60_000 }],
                "post_gl": true,
            }),
        )
        .await,
    );

    // Apply debit note $200 to bill2.
    let applied = TestApp::ok(
        app.run(
            &owner,
            fx.company,
            "debit_note.apply",
            json!({
                "id": dn_id,
                "applications": [{ "bill_id": bill2_id, "amount_cents": 20_000 }],
                "applied_on": "2026-01-25",
            }),
        )
        .await,
    );
    assert_eq!(applied["debit_note"]["amount_applied_cents"], 20_000);
    assert_eq!(applied["debit_note"]["balance_remaining_cents"], 0);
    assert_eq!(applied["bills"][0]["amount_paid_cents"], 20_000);
    assert_eq!(applied["bills"][0]["balance_due_cents"], 30_000);
    let app_id = applied["applications"][0]["id"].as_str().unwrap().to_owned();

    // Vendor payment trying to over-apply bill2 (> $300 remaining) is refused via shared balance!
    let vp2 = TestApp::ok(
        app.run(
            &owner,
            fx.company,
            "vendor_payment.record",
            json!({
                "contact_id": fx.vendor,
                "paid_at": "2026-01-25",
                "amount_cents": 40_000,
                "method": "check",
            }),
        )
        .await,
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                fx.company,
                "vendor_payment.apply",
                json!({
                    "vendor_payment_id": id_of(&vp2, "vendor_payment"),
                    "applications": [{ "bill_id": bill2_id, "amount_cents": 35_000 }],
                }),
            )
            .await
        ),
        "exceeds_bill_balance"
    );
    // Void the unused vp2 so contact statement reflects clean open bills ($700).
    TestApp::ok(
        app.confirm(
            &owner,
            fx.company,
            "vendor_payment.void",
            json!({ "id": id_of(&vp2, "vendor_payment") }),
        )
        .await,
    );

    // Voiding bill2 while debit note is applied is refused with `bill_has_debit_notes`.
    assert_eq!(
        code(
            app.preview(&owner, fx.company, "bill.void", json!({ "id": bill2_id }))
                .await
        ),
        "bill_has_debit_notes"
    );

    // Voiding debit note while applied is refused with `debit_note_has_applications`.
    assert_eq!(
        code(
            app.preview(&owner, fx.company, "debit_note.void", json!({ "id": dn_id }))
                .await
        ),
        "debit_note_has_applications"
    );

    // AP Aging total == GL AP balance ($400 + $300 + $100 other_vendor = $800).
    let aging = TestApp::ok(
        app.run(&owner, fx.company, "report.ap_aging", json!({ "as_of": "2026-01-31" }))
            .await,
    );
    let gl_ap = -account_debit_minus_credit(&app, &owner, fx.company, fx.ap, "2026-01-31").await;
    assert_eq!(aging["grand_total"], 80_000);
    assert_eq!(gl_ap, 80_000);
    assert_books_tie(&app, &owner, fx.company, "2026-01-31").await;

    // Historical AP aging as of 2026-01-24 (before the 2026-01-25 debit note application) shows bill2 at $500!
    let aging_jan24 = TestApp::ok(
        app.run(&owner, fx.company, "report.ap_aging", json!({ "as_of": "2026-01-24" }))
            .await,
    );
    assert_eq!(aging_jan24["grand_total"], 100_000);

    // Cash-basis trial balance balances cleanly with debit note application included.
    let cb_tb = TestApp::ok(
        app.run(
            &owner,
            fx.company,
            "report.trial_balance",
            json!({ "as_of": "2026-01-31", "basis": "cash" }),
        )
        .await,
    );
    assert_eq!(cb_tb["in_balance"], true, "cash-basis TB must balance: {cb_tb}");

    // Contact statement AP section includes the debit note line and ties closing balance to aging net balance!
    let stmt = TestApp::ok(
        app.run(
            &owner,
            fx.company,
            "report.contact_statement",
            json!({ "contact_id": fx.vendor, "from": "2026-01-01", "to": "2026-01-31", "include_ap": true }),
        )
        .await,
    );
    let ap_sec = &stmt["ap"];
    assert_eq!(ap_sec["closing_balance_cents"], 70_000);
    assert_eq!(ap_sec["aging"]["net_balance_cents"], 70_000);
    assert!(
        ap_sec["lines"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["type"] == "debit_note" && l["amount_cents"] == 20_000)
    );

    // Unapply preserves append-only voided history and restores bill2 balance to $500 and note remaining to $200.
    let unapplied = TestApp::ok(
        app.run(
            &owner,
            fx.company,
            "debit_note.unapply",
            json!({ "application_id": app_id, "reason": "wrong bill" }),
        )
        .await,
    );
    assert_eq!(unapplied["debit_note"]["amount_applied_cents"], 0);
    assert_eq!(unapplied["debit_note"]["balance_remaining_cents"], 20_000);
    assert_eq!(unapplied["debit_note"]["applications"].as_array().unwrap().len(), 0);
    assert_eq!(
        unapplied["debit_note"]["application_history"].as_array().unwrap().len(),
        1
    );
    assert_eq!(
        unapplied["debit_note"]["application_history"][0]["void_reason"],
        "wrong bill"
    );
    assert_eq!(unapplied["bill"]["balance_due_cents"], 50_000);

    // Applying a $500 debit note in full to bill2 settles bill2 and emits `paid_bills` with `paid_via: "debit_note"`.
    let dn_full = create_draft_dn(
        &app,
        &owner,
        fx.company,
        fx.vendor,
        "2026-01-25",
        json!([{ "account_id": fx.expense, "unit_price_cents": 50_000 }]),
    )
    .await;
    let dn_full_id = id_of(&dn_full, "debit_note");
    TestApp::ok(
        app.confirm(&owner, fx.company, "debit_note.post", json!({ "id": dn_full_id }))
            .await,
    );
    let full_apply = TestApp::ok(
        app.run(
            &owner,
            fx.company,
            "debit_note.apply",
            json!({ "id": dn_full_id, "applications": [{ "bill_id": bill2_id, "amount_cents": 50_000 }] }),
        )
        .await,
    );
    assert_eq!(full_apply["paid_bills"].as_array().unwrap().len(), 1);
    assert_eq!(full_apply["paid_bills"][0]["paid_via"], "debit_note");
    assert_eq!(full_apply["paid_bills"][0]["debit_note_id"], dn_full_id.to_string());
    assert_eq!(full_apply["bills"][0]["payment_status"], "closed");

    assert_books_tie(&app, &owner, fx.company, "2026-01-31").await;

    // Contact merge moves debit_notes.contact_id cleanly onto surviving vendor.
    let dup_vendor = create_vendor(&app, &owner, fx.company, "Acme Supply Duplicate").await;
    let dup_dn = create_draft_dn(
        &app,
        &owner,
        fx.company,
        dup_vendor,
        "2026-01-25",
        json!([{ "account_id": fx.expense, "unit_price_cents": 1_000 }]),
    )
    .await;
    let dup_dn_id = id_of(&dup_dn, "debit_note");
    TestApp::ok(
        app.confirm(&owner, fx.company, "debit_note.post", json!({ "id": dup_dn_id }))
            .await,
    );
    TestApp::ok(
        app.confirm(
            &owner,
            fx.company,
            "contact.merge",
            json!({ "survivor_contact_id": fx.vendor, "merged_contact_id": dup_vendor }),
        )
        .await,
    );
    let after_merge = TestApp::ok(
        app.run(&owner, fx.company, "debit_note.get", json!({ "id": dup_dn_id }))
            .await,
    );
    assert_eq!(after_merge["debit_note"]["contact_id"], fx.vendor.to_string());
    assert_books_tie(&app, &owner, fx.company, "2026-01-31").await;
}

// ── 5. Port of spec/services/books/period_lock_void_spec.rb ───────────────────

#[tokio::test]
async fn period_lock_void_reversal_for_debit_note() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 1, 25, 12, 0, 0).unwrap());

    let owner = app.person("Owner").await;
    let fx = setup_ap_company(&app, &owner).await;

    // Create March period too.
    TestApp::ok(
        app.run(
            &owner,
            fx.company,
            "period.create",
            json!({ "name": "March 2026", "start_date": "2026-03-01", "end_date": "2026-03-31" }),
        )
        .await,
    );

    // Post bill + debit note in January.
    post_bill_with_lines(
        &app,
        &owner,
        fx.company,
        fx.vendor,
        "2026-01-15",
        "2026-02-15",
        json!([{ "account_id": fx.expense, "unit_price_cents": 100_000 }]),
    )
    .await;

    let dn = create_draft_dn(
        &app,
        &owner,
        fx.company,
        fx.vendor,
        "2026-01-20",
        json!([{ "account_id": fx.expense, "unit_price_cents": 30_000 }]),
    )
    .await;
    let dn_id = id_of(&dn, "debit_note");
    TestApp::ok(
        app.confirm(&owner, fx.company, "debit_note.post", json!({ "id": dn_id }))
            .await,
    );

    // Close January period.
    let periods = TestApp::ok(app.run(&owner, fx.company, "period.list", empty()).await);
    let jan_id = periods["periods"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["start_date"] == "2026-01-01")
        .expect("Jan period")["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let mar_id = periods["periods"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["start_date"] == "2026-03-01")
        .expect("Mar period")["id"]
        .as_str()
        .unwrap()
        .to_owned();
    TestApp::ok(
        app.run(&owner, fx.company, "period.close", json!({ "id": jan_id }))
            .await,
    );

    // Void debit note on March 5 -> reversal JE lands in March period dated 2026-03-05.
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 5, 12, 0, 0).unwrap());
    let voided = TestApp::ok(
        app.confirm(&owner, fx.company, "debit_note.void", json!({ "id": dn_id }))
            .await,
    );
    assert_eq!(voided["debit_note"]["status"], "void");
    assert_eq!(voided["debit_note"]["balance_remaining_cents"], 0);

    let rev_je_id = voided["reversal_entry_id"].as_str().unwrap();
    let rev_je = TestApp::ok(
        app.run(&owner, fx.company, "journal.get", json!({ "id": rev_je_id }))
            .await,
    );
    assert_eq!(rev_je["journal_entry"]["period_id"], mar_id);
    assert_eq!(rev_je["journal_entry"]["entry_date"], "2026-03-05");
    assert_eq!(rev_je["journal_entry"]["entry_type"], "reversing");

    // GL AP as of Jan 31 is 70,000 (100,000 bill - 30,000 debit note);
    // GL AP as of Mar 5 is 100,000 (reversal restored AP).
    assert_eq!(
        -account_debit_minus_credit(&app, &owner, fx.company, fx.ap, "2026-01-31").await,
        70_000
    );
    assert_eq!(
        -account_debit_minus_credit(&app, &owner, fx.company, fx.ap, "2026-03-05").await,
        100_000
    );

    assert_books_tie(&app, &owner, fx.company, "2026-03-31").await;
}

#[tokio::test]
async fn apply_refuses_a_bill_in_another_currency() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 1, 25, 12, 0, 0).unwrap());

    let owner = app.person("Owner").await;
    let fx = setup_ap_company(&app, &owner).await;

    let usd_bill = post_bill_with_lines(
        &app,
        &owner,
        fx.company,
        fx.vendor,
        "2026-01-10",
        "2026-02-10",
        json!([{ "account_id": fx.expense, "description": "USD bill", "unit_price_cents": 50_000 }]),
    )
    .await;
    let usd_bill_id = id_of(&usd_bill, "bill");

    let eur_dn = TestApp::ok(
        app.run(
            &owner,
            fx.company,
            "debit_note.create",
            json!({
                "contact_id": fx.vendor,
                "issue_date": "2026-01-22",
                "currency": "EUR",
                "lines": [{ "account_id": fx.expense, "description": "Price correction", "unit_price_cents": 10_000 }],
            }),
        )
        .await,
    );
    let eur_dn_id = id_of(&eur_dn, "debit_note");
    TestApp::ok(
        app.confirm(&owner, fx.company, "debit_note.post", json!({ "id": eur_dn_id }))
            .await,
    );

    assert_eq!(
        code(
            app.run(
                &owner,
                fx.company,
                "debit_note.apply",
                json!({ "id": eur_dn_id, "applications": [{ "bill_id": usd_bill_id, "amount_cents": 5_000 }] }),
            )
            .await
        ),
        "currency_mismatch"
    );
}

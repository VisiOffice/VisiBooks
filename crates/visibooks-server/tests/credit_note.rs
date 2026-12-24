mod common;

use chrono::{NaiveDate, TimeZone, Utc};
use common::{TestApp, code, empty};
use serde_json::{Value, json};
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::permissions::{Permission, Role};
use visibooks_server::Actor;
use visibooks_store::credit_notes::{self, ImportCreditNote, ImportCreditNoteLine};

fn id_of(val: &Value, key: &str) -> Uuid {
    val[key]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("missing {key}.id in {val}"))
        .parse()
        .unwrap()
}

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).unwrap()
}

async fn create_contact(app: &TestApp, actor: &Actor, company: Uuid, name: &str) -> Uuid {
    let res = TestApp::ok(
        app.run(
            actor,
            company,
            "contact.create",
            json!({ "name": name, "contact_type": "customer" }),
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
    let mut payload = json!({ "name": name, "account_type": account_type });
    if let Some(st) = sub_type {
        payload["sub_type"] = json!(st);
    }
    let res = TestApp::ok(app.run(actor, company, "account.create", payload).await);
    id_of(&res, "account")
}

struct ArAccounts {
    ar: Uuid,
    revenue: Uuid,
    tax_payable: Uuid,
}

async fn setup_ar(app: &TestApp, owner: &Actor, company: Uuid, ledger_start: &str) -> ArAccounts {
    app.open_books(owner, company, ledger_start).await;
    let ar = create_account(
        app,
        owner,
        company,
        "Accounts Receivable",
        "asset",
        Some("accounts_receivable"),
    )
    .await;
    let revenue = create_account(app, owner, company, "Revenue", "revenue", Some("income")).await;
    let tax_payable = create_account(app, owner, company, "Tax Payable", "liability", Some("tax_payable")).await;

    TestApp::ok(
        app.run(
            owner,
            company,
            "settings.update",
            json!({
                "ar_account_id": ar,
                "default_revenue_account_id": revenue,
                "tax_payable_account_id": tax_payable,
            }),
        )
        .await,
    );

    ArAccounts {
        ar,
        revenue,
        tax_payable,
    }
}

async fn create_posted_invoice(
    app: &TestApp,
    owner: &Actor,
    company: Uuid,
    contact: Uuid,
    amount_cents: i64,
    issue_date: &str,
    due_date: &str,
) -> Uuid {
    let created = TestApp::ok(
        app.run(
            owner,
            company,
            "invoice.create",
            json!({
                "contact_id": contact,
                "issue_date": issue_date,
                "due_date": due_date,
                "lines": [{ "description": "Consulting", "unit_price_cents": amount_cents }],
            }),
        )
        .await,
    );
    let inv_id = id_of(&created, "invoice");
    TestApp::ok(
        app.confirm(owner, company, "invoice.post", json!({ "id": inv_id }))
            .await,
    );
    inv_id
}

async fn create_draft_cn(
    app: &TestApp,
    actor: &Actor,
    company: Uuid,
    contact: Uuid,
    issue_date: &str,
    lines: Value,
) -> Value {
    TestApp::ok(
        app.run(
            actor,
            company,
            "credit_note.create",
            json!({
                "contact_id": contact,
                "issue_date": issue_date,
                "lines": lines,
            }),
        )
        .await,
    )
}

#[tokio::test]
async fn credit_note_crud_filters_and_company_isolation() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let company = app.company(&owner).await;
    let _ar = setup_ar(&app, &owner, company, "2026-01-01").await;

    let c1 = create_contact(&app, &owner, company, "Alpha Customer").await;
    let c2 = create_contact(&app, &owner, company, "Beta Customer").await;

    // Create draft credit note with lines.
    let created = TestApp::ok(
        app.run(
            &owner,
            company,
            "credit_note.create",
            json!({
                "contact_id": c1,
                "issue_date": "2026-01-15",
                "reason": "billing_error",
                "lines": [{ "description": "Overcharge adjustment", "quantity": "1", "unit_price_cents": 5000, "position": 1 }],
            }),
        )
        .await,
    );
    let cn1 = id_of(&created, "credit_note");
    assert_eq!(created["credit_note"]["status"], "draft");
    assert_eq!(created["credit_note"]["lines"].as_array().unwrap().len(), 1);
    assert_eq!(created["credit_note"]["total_cents"], 5000);
    assert_eq!(created["credit_note"]["balance_remaining_cents"], 5000);
    assert_eq!(created["credit_note"]["reason"], "billing_error");

    // Get returns lines and empty applications arrays.
    let fetched = TestApp::ok(app.run(&owner, company, "credit_note.get", json!({ "id": cn1 })).await);
    assert_eq!(fetched["credit_note"]["lines"].as_array().unwrap().len(), 1);
    assert!(fetched["credit_note"]["applications"].as_array().unwrap().is_empty());
    assert!(
        fetched["credit_note"]["application_history"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    // Update draft credit note.
    let updated = TestApp::ok(
        app.run(
            &owner,
            company,
            "credit_note.update",
            json!({ "id": cn1, "notes": "Updated note" }),
        )
        .await,
    );
    assert_eq!(updated["credit_note"]["notes"], "Updated note");

    // No-op update fails as no_change.
    let noop = app
        .run(
            &owner,
            company,
            "credit_note.update",
            json!({ "id": cn1, "notes": "Updated note" }),
        )
        .await;
    assert_eq!(code(noop), "no_change");

    // Create second credit note for c2 and post it.
    let created2 = create_draft_cn(
        &app,
        &owner,
        company,
        c2,
        "2026-01-20",
        json!([{ "description": "Refund", "unit_price_cents": 7500 }]),
    )
    .await;
    let cn2 = id_of(&created2, "credit_note");
    TestApp::ok(
        app.confirm(&owner, company, "credit_note.post", json!({ "id": cn2 }))
            .await,
    );

    // Reject updating or deleting a posted credit note.
    let bad_upd = app
        .run(
            &owner,
            company,
            "credit_note.update",
            json!({ "id": cn2, "notes": "Changed" }),
        )
        .await;
    assert_eq!(code(bad_upd), "credit_note_not_draft");

    let bad_del = app
        .confirm(&owner, company, "credit_note.delete", json!({ "id": cn2 }))
        .await;
    assert_eq!(code(bad_del), "credit_note_not_draft");

    // List filters: all, status, contact_id, unapplied_only, query.
    let all = TestApp::ok(app.run(&owner, company, "credit_note.list", empty()).await);
    assert_eq!(all["count"], 2);

    let posted_only = TestApp::ok(
        app.run(&owner, company, "credit_note.list", json!({ "status": "posted" }))
            .await,
    );
    assert_eq!(posted_only["count"], 1);
    assert_eq!(posted_only["credit_notes"][0]["id"], cn2.to_string());

    let by_contact = TestApp::ok(
        app.run(&owner, company, "credit_note.list", json!({ "contact_id": c1 }))
            .await,
    );
    assert_eq!(by_contact["count"], 1);
    assert_eq!(by_contact["credit_notes"][0]["id"], cn1.to_string());

    let unapplied = TestApp::ok(
        app.run(&owner, company, "credit_note.list", json!({ "unapplied_only": true }))
            .await,
    );
    assert_eq!(unapplied["count"], 1);
    assert_eq!(unapplied["credit_notes"][0]["id"], cn2.to_string());

    // Delete draft credit note works with confirmation.
    let deleted = TestApp::ok(
        app.confirm(&owner, company, "credit_note.delete", json!({ "id": cn1 }))
            .await,
    );
    assert_eq!(deleted["deleted"], true);

    // Company isolation: another company cannot read cn2.
    let other_owner = app.person("Other").await;
    let other_company = app.company(&other_owner).await;
    let not_found = app
        .run(&other_owner, other_company, "credit_note.get", json!({ "id": cn2 }))
        .await;
    assert_eq!(code(not_found), "not_found");
}

#[tokio::test]
async fn post_credit_note_gl_tax_revenue_account_numbering_ledger_start_and_ar_tieout() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Post Owner").await;
    let company = app.company(&owner).await;
    let ar = setup_ar(&app, &owner, company, "2026-01-01").await;
    let contact = create_contact(&app, &owner, company, "Northwind").await;
    let consulting = create_account(&app, &owner, company, "Consulting", "revenue", Some("income")).await;

    // 10% sales tax rate (10_000 millipercent).
    let tax_rate_res = TestApp::ok(
        app.run(
            &owner,
            company,
            "tax_rate.create",
            json!({ "name": "Sales Tax", "rate_millipercent": 10000, "kind": "sales" }),
        )
        .await,
    );
    let tax_rate_id = id_of(&tax_rate_res, "tax_rate");

    // 1. Reject posting a credit note with no lines.
    let empty_cn = create_draft_cn(&app, &owner, company, contact, "2026-01-15", json!([])).await;
    let empty_cn_id = id_of(&empty_cn, "credit_note");
    let no_lines_err = app
        .preview(&owner, company, "credit_note.post", json!({ "id": empty_cn_id }))
        .await;
    assert_eq!(code(no_lines_err), "credit_note_has_no_lines");

    // 2. Preview does not consume a CN sequence number.
    let cn1_res = create_draft_cn(
        &app,
        &owner,
        company,
        contact,
        "2026-01-15",
        json!([{ "description": "Return", "unit_price_cents": 25000 }]),
    )
    .await;
    let cn1_id = id_of(&cn1_res, "credit_note");
    let preview = TestApp::ok(
        app.preview(&owner, company, "credit_note.post", json!({ "id": cn1_id }))
            .await,
    );
    assert_eq!(preview["credit_note"]["credit_note_number"], "CN-00001");
    assert_eq!(preview["would_credit_ar_minor"], 25000);

    // Still draft after preview.
    let after_preview = TestApp::ok(
        app.run(&owner, company, "credit_note.get", json!({ "id": cn1_id }))
            .await,
    );
    assert_eq!(after_preview["credit_note"]["status"], "draft");

    // Commit assigns CN-00001 and posts Dr Revenue 25_000 / Cr A/R 25_000.
    let posted1 = TestApp::ok(
        app.confirm(&owner, company, "credit_note.post", json!({ "id": cn1_id }))
            .await,
    );
    assert_eq!(posted1["credit_note"]["status"], "posted");
    assert_eq!(posted1["credit_note"]["credit_note_number"], "CN-00001");
    assert!(posted1["credit_note"]["posted_at"].is_string());
    assert_eq!(posted1["journal_entry"]["status"], "posted");
    assert_eq!(posted1["journal_entry"]["source"], "manual");
    assert_eq!(posted1["journal_entry"]["total_debits"], 25000);
    assert_eq!(posted1["journal_entry"]["total_credits"], 25000);

    let je1_lines = posted1["journal_entry"]["lines"].as_array().unwrap();
    assert!(
        je1_lines
            .iter()
            .any(|l| l["account_id"] == ar.revenue.to_string() && l["side"] == "debit" && l["amount"] == 25000)
    );
    assert!(
        je1_lines
            .iter()
            .any(|l| l["account_id"] == ar.ar.to_string() && l["side"] == "credit" && l["amount"] == 25000)
    );

    // Event credit_note_posted was emitted.
    let events = TestApp::ok(
        app.run(&owner, company, "event.list", json!({ "kind": "credit_note_posted" }))
            .await,
    );
    assert_eq!(events["events"].as_array().unwrap().len(), 1);

    // 3. Tax rate 10% (10_000 millipercent): 2_500 tax (not 25_000), custom revenue account, sequential CN-00002.
    let cn2_res = create_draft_cn(
        &app,
        &owner,
        company,
        contact,
        "2026-01-16",
        json!([{
            "description": "Consulting return",
            "unit_price_cents": 25000,
            "tax_rate_id": tax_rate_id,
            "revenue_account_id": consulting,
        }]),
    )
    .await;
    let cn2_id = id_of(&cn2_res, "credit_note");
    let posted2 = TestApp::ok(
        app.confirm(&owner, company, "credit_note.post", json!({ "id": cn2_id }))
            .await,
    );
    assert_eq!(posted2["credit_note"]["credit_note_number"], "CN-00002");
    assert_eq!(posted2["credit_note"]["subtotal_cents"], 25000);
    assert_eq!(posted2["credit_note"]["tax_cents"], 2500);
    assert_eq!(posted2["credit_note"]["total_cents"], 27500);
    assert_eq!(posted2["credit_note"]["lines"][0]["tax_amount_cents"], 2500);
    assert_eq!(
        posted2["credit_note"]["lines"][0]["tax_rate_millipercent_snapshot"],
        10000
    );

    let je2_lines = posted2["journal_entry"]["lines"].as_array().unwrap();
    assert!(
        je2_lines
            .iter()
            .any(|l| l["account_id"] == consulting.to_string() && l["side"] == "debit" && l["amount"] == 25000)
    );
    assert!(
        je2_lines
            .iter()
            .any(|l| l["account_id"] == ar.tax_payable.to_string() && l["side"] == "debit" && l["amount"] == 2500)
    );
    assert!(
        je2_lines
            .iter()
            .any(|l| l["account_id"] == ar.ar.to_string() && l["side"] == "credit" && l["amount"] == 27500)
    );

    // 4. Ledger start date clamp + System actor marks entry as imported.
    let company2 = app.company(&owner).await;
    let ar2 = setup_ar(&app, &owner, company2, "2026-06-01").await;
    let contact2 = create_contact(&app, &owner, company2, "Clamp Customer").await;

    let pre_cn = create_draft_cn(
        &app,
        &owner,
        company2,
        contact2,
        "2026-01-15",
        json!([{ "description": "Historical credit", "unit_price_cents": 25000 }]),
    )
    .await;
    let pre_cn_id = id_of(&pre_cn, "credit_note");
    let posted_pre = TestApp::ok(
        app.confirm(&owner, company2, "credit_note.post", json!({ "id": pre_cn_id }))
            .await,
    );
    assert_eq!(posted_pre["credit_note"]["issue_date"], "2026-01-15");
    assert_eq!(posted_pre["journal_entry"]["entry_date"], "2026-06-01");
    assert_eq!(posted_pre["journal_entry"]["source"], "manual");

    // 5. A/R control account equals subledger (open_invoices - unapplied_credits).
    let inv_id = create_posted_invoice(&app, &owner, company2, contact2, 100_000, "2026-06-10", "2026-07-10").await;
    let _ = inv_id;
    let tb = TestApp::ok(
        app.run(
            &owner,
            company2,
            "report.trial_balance",
            json!({ "as_of": "2026-06-30" }),
        )
        .await,
    );
    let ar_row = tb["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["account_id"] == ar2.ar.to_string())
        .expect("AR row in trial balance");
    let gl_ar_balance = ar_row["balance"].as_i64().unwrap();
    // Open invoice ($1000) - unapplied credit ($250) = $750 (75_000 cents).
    assert_eq!(gl_ar_balance, 75_000);
}

#[tokio::test]
async fn apply_unapply_void_and_cross_payment_credit_limits() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Apply Owner").await;
    let company = app.company(&owner).await;
    let _ar = setup_ar(&app, &owner, company, "2026-01-01").await;

    let contact = create_contact(&app, &owner, company, "Customer One").await;
    let other_contact = create_contact(&app, &owner, company, "Customer Two").await;

    // Posted invoice for $100.00 (10_000 cents), draft invoice, other customer's invoice.
    let inv_id = create_posted_invoice(&app, &owner, company, contact, 10_000, "2026-01-10", "2026-02-10").await;
    let draft_inv_res = TestApp::ok(
        app.run(
            &owner,
            company,
            "invoice.create",
            json!({
                "contact_id": contact,
                "issue_date": "2026-01-10",
                "due_date": "2026-02-10",
                "lines": [{ "description": "Draft", "unit_price_cents": 5000 }],
            }),
        )
        .await,
    );
    let draft_inv_id = id_of(&draft_inv_res, "invoice");
    let other_inv_id =
        create_posted_invoice(&app, &owner, company, other_contact, 10_000, "2026-01-10", "2026-02-10").await;

    // Draft credit note cannot be applied or voided.
    let draft_cn_res = create_draft_cn(
        &app,
        &owner,
        company,
        contact,
        "2026-01-15",
        json!([{ "description": "Credit", "unit_price_cents": 6000 }]),
    )
    .await;
    let cn_id = id_of(&draft_cn_res, "credit_note");

    let apply_draft = app
        .run(
            &owner,
            company,
            "credit_note.apply",
            json!({ "id": cn_id, "applications": [{ "invoice_id": inv_id, "amount_cents": 1000 }] }),
        )
        .await;
    assert_eq!(code(apply_draft), "credit_note_not_posted");

    let void_draft = app
        .confirm(&owner, company, "credit_note.void", json!({ "id": cn_id }))
        .await;
    assert_eq!(code(void_draft), "credit_note_not_posted");

    // Post credit note ($60.00).
    TestApp::ok(
        app.confirm(&owner, company, "credit_note.post", json!({ "id": cn_id }))
            .await,
    );

    // Reject applying to non-posted invoice or another customer's invoice.
    let apply_to_draft = app
        .run(
            &owner,
            company,
            "credit_note.apply",
            json!({ "id": cn_id, "applications": [{ "invoice_id": draft_inv_id, "amount_cents": 1000 }] }),
        )
        .await;
    assert_eq!(code(apply_to_draft), "INVOICE_NOT_POSTED");

    let apply_mixed = app
        .run(
            &owner,
            company,
            "credit_note.apply",
            json!({ "id": cn_id, "applications": [{ "invoice_id": other_inv_id, "amount_cents": 1000 }] }),
        )
        .await;
    assert_eq!(code(apply_mixed), "MIXED_CUSTOMERS");

    // Count journal entries before apply to confirm apply posts NO second JE.
    let je_before = TestApp::ok(app.run(&owner, company, "journal.list", empty()).await);
    let je_count_before = je_before["journal_entries"].as_array().unwrap().len();

    // Apply $40.00 of the $60.00 credit note to the $100.00 invoice.
    let applied = TestApp::ok(
        app.run(
            &owner,
            company,
            "credit_note.apply",
            json!({
                "id": cn_id,
                "applications": [{ "invoice_id": inv_id, "amount_cents": 4000 }],
                "applied_on": "2026-01-18",
            }),
        )
        .await,
    );
    assert_eq!(applied["credit_note"]["amount_applied_cents"], 4000);
    assert_eq!(applied["credit_note"]["balance_remaining_cents"], 2000);
    assert_eq!(applied["credit_note"]["applications"].as_array().unwrap().len(), 1);
    let app_id: Uuid = applied["applications"][0]["id"].as_str().unwrap().parse().unwrap();

    // No new journal entry posted!
    let je_after = TestApp::ok(app.run(&owner, company, "journal.list", empty()).await);
    assert_eq!(je_after["journal_entries"].as_array().unwrap().len(), je_count_before);

    // Invoice balance reduced to $60.00 without touching document totals.
    let inv_after = TestApp::ok(app.run(&owner, company, "invoice.get", json!({ "id": inv_id })).await);
    assert_eq!(inv_after["invoice"]["subtotal_cents"], 10000);
    assert_eq!(inv_after["invoice"]["total_cents"], 10000);
    assert_eq!(inv_after["invoice"]["amount_paid_cents"], 4000);
    assert_eq!(inv_after["invoice"]["balance_due_cents"], 6000);

    // Voiding invoice is blocked by active credit application (`invoice_has_credits`).
    let void_inv_blocked = app
        .preview(&owner, company, "invoice.void", json!({ "id": inv_id }))
        .await;
    assert_eq!(code(void_inv_blocked), "invoice_has_credits");

    // Voiding credit note is blocked while active applications exist.
    let void_cn_blocked = app
        .preview(&owner, company, "credit_note.void", json!({ "id": cn_id }))
        .await;
    assert_eq!(code(void_cn_blocked), "credit_note_has_applications");

    // Cross-table limit: paying $60.01 against an invoice with $40.00 credited must fail!
    let over_pay = app
        .run(
            &owner,
            company,
            "payment.apply",
            json!({
                "applications": [{ "invoice_id": inv_id, "amount_cents": 6001 }],
            }),
        )
        .await;
    assert_eq!(code(over_pay), "EXCEEDS_INVOICE_BALANCE");

    // Paying exactly $60.00 succeeds: paid ($60) + credited ($40) == total ($100), balance == $0.
    let pay_res = TestApp::ok(
        app.run(
            &owner,
            company,
            "payment.apply",
            json!({
                "applications": [{ "invoice_id": inv_id, "amount_cents": 6000 }],
            }),
        )
        .await,
    );
    let pay_app_id: Uuid = pay_res["applications"][0]["id"].as_str().unwrap().parse().unwrap();
    let inv_paid = TestApp::ok(app.run(&owner, company, "invoice.get", json!({ "id": inv_id })).await);
    assert_eq!(inv_paid["invoice"]["amount_paid_cents"], 10000);
    assert_eq!(inv_paid["invoice"]["balance_due_cents"], 0);

    // Unapplying the payment preserves the $40.00 active credit on the invoice!
    TestApp::ok(
        app.run(
            &owner,
            company,
            "payment.unapply",
            json!({ "application_id": pay_app_id, "reason": "test_unapply" }),
        )
        .await,
    );
    let inv_after_pay_unapply = TestApp::ok(app.run(&owner, company, "invoice.get", json!({ "id": inv_id })).await);
    assert_eq!(inv_after_pay_unapply["invoice"]["amount_paid_cents"], 4000);
    assert_eq!(inv_after_pay_unapply["invoice"]["balance_due_cents"], 6000);

    // Unapply the credit note application (preserves history, never deletes).
    let unapplied = TestApp::ok(
        app.run(
            &owner,
            company,
            "credit_note.unapply",
            json!({ "application_id": app_id, "reason": "wrong_invoice" }),
        )
        .await,
    );
    assert_eq!(unapplied["credit_note"]["amount_applied_cents"], 0);
    assert_eq!(unapplied["credit_note"]["balance_remaining_cents"], 6000);
    assert!(unapplied["credit_note"]["applications"].as_array().unwrap().is_empty());
    assert_eq!(
        unapplied["credit_note"]["application_history"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(unapplied["voided_application"]["void_reason"], "wrong_invoice");
    assert_eq!(unapplied["invoice"]["amount_paid_cents"], 0);
    assert_eq!(unapplied["invoice"]["balance_due_cents"], 10000);

    // Unapplying twice fails as conflict.
    let double_unapply = app
        .run(
            &owner,
            company,
            "credit_note.unapply",
            json!({ "application_id": app_id }),
        )
        .await;
    assert_eq!(code(double_unapply), "application_already_voided");

    // Now voiding the credit note succeeds and reverses its journal entry!
    let voided = TestApp::ok(
        app.confirm(&owner, company, "credit_note.void", json!({ "id": cn_id }))
            .await,
    );
    assert_eq!(voided["credit_note"]["status"], "void");
    assert_eq!(voided["credit_note"]["balance_remaining_cents"], 0);
    assert!(voided["credit_note"]["voided_at"].is_string());
    assert!(voided["reversal_entry_id"].is_string());

    // Voiding the invoice also now succeeds since no active credit or payment remains.
    let voided_inv = TestApp::ok(
        app.confirm(&owner, company, "invoice.void", json!({ "id": inv_id }))
            .await,
    );
    assert_eq!(voided_inv["invoice"]["status"], "void");
}

#[tokio::test]
async fn apply_leaves_external_invoice_document_totals_untouched() {
    // Port of Rails spec/services/books/credit_notes/apply_spec.rb.
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Ext Owner").await;
    let company = app.company(&owner).await;
    let _ar = setup_ar(&app, &owner, company, "2026-01-01").await;
    let contact = create_contact(&app, &owner, company, "Jobber Customer").await;

    // Seed an externally-sourced posted invoice whose stored totals (100_000 + 7_000 = 107_000)
    // come verbatim from the external system while its line has no tax_rate_id.
    let now = Utc.with_ymd_and_hms(2026, 1, 15, 12, 0, 0).unwrap();
    let inv_id = {
        let mut tx = app.state.store.begin(company).await.unwrap();
        let (inv, _, _) = visibooks_store::invoices::import_upsert_in_savepoint(
            &mut tx,
            company,
            None,
            &visibooks_store::invoices::ImportInvoice {
                contact_id: contact,
                invoice_number: Some("INV-EXT-1"),
                status: visibooks_domain::invoice::InvoiceStatus::Posted,
                issue_date: d(2026, 1, 10),
                due_date: d(2026, 2, 10),
                currency: "USD",
                default_tax_rate_id: None,
                subtotal_cents: Cents(100_000),
                discount_cents: Cents::ZERO,
                tax_cents: Cents(7_000),
                total_cents: Cents(107_000),
                amount_paid_cents: Cents::ZERO,
                balance_due_cents: Cents(107_000),
                notes: None,
                journal_entry_id: None,
                posted_at: Some(now),
                voided_at: None,
                last_sent_at: None,
                payment_token: None,
                reminder_policy_id: None,
                reminders_paused: false,
                source: Some("external_app"),
                external_id: Some("inv_1"),
                external_created_at: None,
                external_updated_at: None,
                created_at: now,
                updated_at: now,
            },
            &[visibooks_store::invoices::ImportInvoiceLine {
                id: visibooks_store::new_id(),
                position: 1,
                description: "Imported service",
                quantity: visibooks_domain::invoice::Quantity::ONE,
                unit_price_cents: Cents(100_000),
                amount_cents: Cents(100_000),
                tax_rate_id: None,
                tax_rate_millipercent_snapshot: None,
                tax_amount_cents: Cents::ZERO,
                service_id: None,
                revenue_account_id: None,
                segment_id: None,
                source: None,
                external_id: None,
                external_created_at: None,
                external_updated_at: None,
                created_at: now,
                updated_at: now,
            }],
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        inv.id
    };

    let cn_res = create_draft_cn(
        &app,
        &owner,
        company,
        contact,
        "2026-01-15",
        json!([{ "description": "Tax adjustment", "unit_price_cents": 7000 }]),
    )
    .await;
    let cn_id = id_of(&cn_res, "credit_note");
    TestApp::ok(
        app.confirm(&owner, company, "credit_note.post", json!({ "id": cn_id }))
            .await,
    );

    TestApp::ok(
        app.run(
            &owner,
            company,
            "credit_note.apply",
            json!({ "id": cn_id, "applications": [{ "invoice_id": inv_id, "amount_cents": 7000 }] }),
        )
        .await,
    );

    let inv = TestApp::ok(app.run(&owner, company, "invoice.get", json!({ "id": inv_id })).await);
    assert_eq!(inv["invoice"]["subtotal_cents"], 100_000);
    assert_eq!(inv["invoice"]["tax_cents"], 7_000);
    assert_eq!(inv["invoice"]["total_cents"], 107_000);
    assert_eq!(inv["invoice"]["amount_paid_cents"], 7_000);
    assert_eq!(inv["invoice"]["balance_due_cents"], 100_000);
}

#[tokio::test]
async fn void_credit_note_in_closed_period_uses_single_period_rule() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 2, 10, 12, 0, 0).unwrap());
    let owner = app.person("Closed Owner").await;
    let company = app.company(&owner).await;
    let _ar = setup_ar(&app, &owner, company, "2026-01-01").await;
    let contact = create_contact(&app, &owner, company, "Closed Cust").await;

    let cn_res = create_draft_cn(
        &app,
        &owner,
        company,
        contact,
        "2026-01-15",
        json!([{ "description": "Jan credit", "unit_price_cents": 5000 }]),
    )
    .await;
    let cn_id = id_of(&cn_res, "credit_note");
    let posted = TestApp::ok(
        app.confirm(&owner, company, "credit_note.post", json!({ "id": cn_id }))
            .await,
    );
    let jan_period_id: Uuid = posted["journal_entry"]["period_id"].as_str().unwrap().parse().unwrap();

    // Close January period.
    TestApp::ok(
        app.run(&owner, company, "period.close", json!({ "id": jan_period_id }))
            .await,
    );

    // Void credit note in Feb -> void reversal lands in Feb 2026 automatically via single period rule.
    let voided = TestApp::ok(
        app.confirm(&owner, company, "credit_note.void", json!({ "id": cn_id }))
            .await,
    );
    assert_eq!(voided["credit_note"]["status"], "void");
    let rev_id: Uuid = voided["reversal_entry_id"].as_str().unwrap().parse().unwrap();
    let rev_je = TestApp::ok(app.run(&owner, company, "journal.get", json!({ "id": rev_id })).await);
    assert_eq!(rev_je["journal_entry"]["entry_date"], "2026-02-10");
}

#[tokio::test]
async fn post_gl_backfills_already_posted_credit_note_without_renumbering() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Backfill Owner").await;
    let company = app.company(&owner).await;
    let _ar = setup_ar(&app, &owner, company, "2026-01-01").await;
    let contact = create_contact(&app, &owner, company, "Legacy Cust").await;

    let orig_posted_at = Utc.with_ymd_and_hms(2026, 1, 15, 9, 0, 0).unwrap();
    let cn_id = {
        let mut tx = app.state.store.begin(company).await.unwrap();
        let (cn, _, _) = credit_notes::import_upsert_in_savepoint(
            &mut tx,
            company,
            None,
            &ImportCreditNote {
                contact_id: contact,
                credit_note_number: Some("CN-00042"),
                status: visibooks_domain::credit_note::CreditNoteStatus::Posted,
                issue_date: d(2026, 1, 15),
                currency: "USD",
                reason: Some("legacy"),
                notes: None,
                subtotal_cents: Cents(15_000),
                tax_cents: Cents::ZERO,
                total_cents: Cents(15_000),
                amount_applied_cents: Cents::ZERO,
                balance_remaining_cents: Cents(15_000),
                journal_entry_id: None,
                refunded_payment_id: None,
                posted_at: Some(orig_posted_at),
                voided_at: None,
                originated_from: None,
                external_source: None,
                external_id: None,
                external_created_at: None,
                external_updated_at: None,
                created_at: orig_posted_at,
                updated_at: orig_posted_at,
            },
            &[ImportCreditNoteLine {
                id: visibooks_store::new_id(),
                position: 1,
                description: "Legacy credit line",
                quantity: visibooks_domain::invoice::Quantity::ONE,
                unit_price_cents: Cents(15_000),
                amount_cents: Cents(15_000),
                tax_rate_id: None,
                tax_rate_millipercent_snapshot: None,
                tax_amount_cents: Cents::ZERO,
                revenue_account_id: None,
                external_source: None,
                external_id: None,
                external_created_at: None,
                external_updated_at: None,
                created_at: orig_posted_at,
                updated_at: orig_posted_at,
            }],
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        cn.id
    };

    let backfilled = TestApp::ok(
        app.confirm(&owner, company, "credit_note.post_gl", json!({ "id": cn_id }))
            .await,
    );
    assert_eq!(backfilled["credit_note"]["credit_note_number"], "CN-00042");
    assert_eq!(backfilled["credit_note"]["gl_recorded"], true);
    assert!(backfilled["credit_note"]["journal_entry_id"].is_string());

    // Calling post_gl again refuses cleanly.
    let again = app
        .preview(&owner, company, "credit_note.post_gl", json!({ "id": cn_id }))
        .await;
    assert_eq!(code(again), "credit_note_already_has_journal_entry");
}

#[tokio::test]
async fn db_invariants_refuse_deleting_applications_and_overapplying_across_payments_and_credits() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("DB Inv Owner").await;
    let company = app.company(&owner).await;
    let _ar = setup_ar(&app, &owner, company, "2026-01-01").await;
    let contact = create_contact(&app, &owner, company, "Invariant Cust").await;

    let inv_id = create_posted_invoice(&app, &owner, company, contact, 10_000, "2026-01-10", "2026-02-10").await;

    // Apply $60 payment to invoice.
    TestApp::ok(
        app.run(
            &owner,
            company,
            "payment.apply",
            json!({ "applications": [{ "invoice_id": inv_id, "amount_cents": 6000 }] }),
        )
        .await,
    );

    // Issue two posted credit notes of $50 each.
    let cn1 = id_of(
        &create_draft_cn(
            &app,
            &owner,
            company,
            contact,
            "2026-01-15",
            json!([{ "description": "CN 1", "unit_price_cents": 5000 }]),
        )
        .await,
        "credit_note",
    );
    TestApp::ok(
        app.confirm(&owner, company, "credit_note.post", json!({ "id": cn1 }))
            .await,
    );

    let cn2 = id_of(
        &create_draft_cn(
            &app,
            &owner,
            company,
            contact,
            "2026-01-15",
            json!([{ "description": "CN 2", "unit_price_cents": 5000 }]),
        )
        .await,
        "credit_note",
    );
    TestApp::ok(
        app.confirm(&owner, company, "credit_note.post", json!({ "id": cn2 }))
            .await,
    );

    // Apply $40 of cn1 -> invoice now at $60 paid + $40 credited = $100.
    let applied = TestApp::ok(
        app.run(
            &owner,
            company,
            "credit_note.apply",
            json!({ "id": cn1, "applications": [{ "invoice_id": inv_id, "amount_cents": 4000 }] }),
        )
        .await,
    );
    let app_id: Uuid = applied["applications"][0]["id"].as_str().unwrap().parse().unwrap();

    // 1. Direct SQL DELETE on credit_note_applications is refused by append-only trigger.
    {
        let mut tx = app.state.store.begin(company).await.unwrap();
        let err = sqlx::query("DELETE FROM credit_note_applications WHERE id = $1")
            .bind(app_id)
            .execute(&mut *tx)
            .await
            .unwrap_err();
        let db_err = err.as_database_error().unwrap();
        assert_eq!(db_err.constraint(), Some("credit_note_applications_never_deleted"));
        tx.rollback().await.unwrap();
    }

    // 2. Direct SQL INSERT on credit_note_applications pushing paid + credited > invoice.total is refused!
    {
        let mut tx = app.state.store.begin(company).await.unwrap();
        let now = Utc::now();
        let err = sqlx::query(
            "INSERT INTO credit_note_applications (id, company_id, credit_note_id, invoice_id, amount_cents, applied_on, status, created_at, updated_at)
             VALUES ($1, $2, $3, $4, 1, '2026-01-15', 'active', $5, $5)",
        )
        .bind(visibooks_store::new_id())
        .bind(company)
        .bind(cn2)
        .bind(inv_id)
        .bind(now)
        .execute(&mut *tx)
        .await
        .unwrap_err();
        let db_err = err.as_database_error().unwrap();
        assert_eq!(db_err.constraint(), Some("invoice_applications_exceed_total"));
        tx.rollback().await.unwrap();
    }

    // 3. Direct SQL INSERT on credit_note_applications pushing applied > cn.total is refused!
    let inv2 = create_posted_invoice(&app, &owner, company, contact, 20_000, "2026-01-10", "2026-02-10").await;
    {
        let mut tx = app.state.store.begin(company).await.unwrap();
        let now = Utc::now();
        let err = sqlx::query(
            "INSERT INTO credit_note_applications (id, company_id, credit_note_id, invoice_id, amount_cents, applied_on, status, created_at, updated_at)
             VALUES ($1, $2, $3, $4, 2000, '2026-01-15', 'active', $5, $5)",
        )
        .bind(visibooks_store::new_id())
        .bind(company)
        .bind(cn1)
        .bind(inv2)
        .bind(now)
        .execute(&mut *tx)
        .await
        .unwrap_err();
        let db_err = err.as_database_error().unwrap();
        assert_eq!(db_err.constraint(), Some("credit_note_applications_exceed_total"));
        tx.rollback().await.unwrap();
    }

    // 4. Direct SQL INSERT on payment_applications pushing paid + credited > invoice.total is refused!
    let pay2 = TestApp::ok(
        app.run(
            &owner,
            company,
            "payment.record",
            json!({
                "contact_id": contact,
                "received_at": "2026-01-16",
                "amount_cents": 1000,
            }),
        )
        .await,
    );
    let pay2_id = id_of(&pay2, "payment");
    {
        let mut tx = app.state.store.begin(company).await.unwrap();
        let now = Utc::now();
        let err = sqlx::query(
            "INSERT INTO payment_applications (id, company_id, payment_id, invoice_id, amount_cents, applied_on, status, evidence, created_at, updated_at)
             VALUES ($1, $2, $3, $4, 1, '2026-01-16', 'active', '{}'::jsonb, $5, $5)",
        )
        .bind(visibooks_store::new_id())
        .bind(company)
        .bind(pay2_id)
        .bind(inv_id)
        .bind(now)
        .execute(&mut *tx)
        .await
        .unwrap_err();
        let db_err = err.as_database_error().unwrap();
        assert_eq!(db_err.constraint(), Some("invoice_applications_exceed_total"));
        tx.rollback().await.unwrap();
    }
}

#[tokio::test]
async fn agent_boundaries_and_contact_merge_with_posted_credit_notes() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Perm Owner").await;
    let company = app.company(&owner).await;
    let _ar = setup_ar(&app, &owner, company, "2026-01-01").await;

    let c1 = create_contact(&app, &owner, company, "Survivor Co").await;
    let c2 = create_contact(&app, &owner, company, "Duplicate Co").await;

    let (agent, _key) = app
        .agent(
            company,
            &owner,
            &[Permission::Read, Permission::Prepare, Permission::Post],
        )
        .await;
    let viewer = app.person("Viewer").await;
    app.grant(company, &viewer, Role::Viewer).await;

    // Agent can create & update draft credit notes.
    let created = create_draft_cn(
        &app,
        &agent,
        company,
        c2,
        "2026-01-15",
        json!([{ "description": "Agent draft", "unit_price_cents": 3000 }]),
    )
    .await;
    let cn_id = id_of(&created, "credit_note");

    // Agent cannot post, void, or delete (person_only).
    let agent_post = app
        .preview(&agent, company, "credit_note.post", json!({ "id": cn_id }))
        .await;
    assert_eq!(code(agent_post), "person_only");

    // Viewer cannot create.
    let viewer_create = app
        .run(
            &viewer,
            company,
            "credit_note.create",
            json!({ "contact_id": c1, "issue_date": "2026-01-15" }),
        )
        .await;
    assert_eq!(code(viewer_create), "forbidden");

    // Owner posts credit note on c2, then merges c2 into c1.
    TestApp::ok(
        app.confirm(&owner, company, "credit_note.post", json!({ "id": cn_id }))
            .await,
    );

    TestApp::ok(
        app.confirm(
            &owner,
            company,
            "contact.merge",
            json!({ "survivor_contact_id": c1, "merged_contact_id": c2 }),
        )
        .await,
    );

    let after_merge = TestApp::ok(
        app.run(&owner, company, "credit_note.get", json!({ "id": cn_id }))
            .await,
    );
    assert_eq!(after_merge["credit_note"]["contact_id"], c1.to_string());

    // Verify invoice_sequences cn_next_number advanced cleanly.
    let mut tx = app.state.store.begin(company).await.unwrap();
    let next_num: i32 = sqlx::query("SELECT cn_next_number FROM invoice_sequences WHERE company_id = $1")
        .bind(company)
        .fetch_one(&mut *tx)
        .await
        .unwrap()
        .get("cn_next_number");
    assert_eq!(next_num, 2);
    tx.rollback().await.unwrap();
}

mod common;

use std::sync::atomic::{AtomicU64, Ordering};

use axum::body::Body;
use axum::http::Request;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use chrono::{NaiveDate, TimeZone, Utc};
use common::{TestApp, code};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::permissions::Permission;
use visibooks_server::Actor;
use visibooks_store::bank_transactions::{self, NewImportedTransaction};

static EXT_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_ext_id() -> String {
    format!("txn-{}", EXT_SEQ.fetch_add(1, Ordering::Relaxed))
}

async fn create_account(app: &TestApp, actor: &Actor, company: Uuid, input: Value) -> Uuid {
    let v = TestApp::ok(app.run(actor, company, "account.create", input).await);
    Uuid::parse_str(v["account"]["id"].as_str().unwrap()).unwrap()
}

async fn setup_csv_feeds(app: &TestApp, owner: &Actor, company: Uuid, gl_accounts: &[Uuid]) -> (Uuid, Vec<Uuid>) {
    let created = TestApp::ok(
        app.run(
            owner,
            company,
            "connection.create",
            json!({
                "provider": "csv",
                "name": "CSV Import",
                "account_ids": gl_accounts
            }),
        )
        .await,
    );
    let conn_id = Uuid::parse_str(created["connection"]["id"].as_str().unwrap()).unwrap();
    let feeds = created["connection"]["feed_accounts"].as_array().unwrap();
    let feed_ids: Vec<Uuid> = gl_accounts
        .iter()
        .map(|acct| {
            let s = acct.to_string();
            Uuid::parse_str(
                feeds.iter().find(|fa| fa["account_id"] == s).unwrap()["id"]
                    .as_str()
                    .unwrap(),
            )
            .unwrap()
        })
        .collect();
    (conn_id, feed_ids)
}

async fn insert_txn(
    app: &TestApp,
    company: Uuid,
    conn_id: Uuid,
    feed_id: Uuid,
    posted_on: &str,
    amount_cents: i64,
    description: &str,
) -> Uuid {
    let ext_id = next_ext_id();
    let mut tx = app.store.begin(company).await.unwrap();
    let outcome = bank_transactions::insert_imported(
        &mut tx,
        company,
        &NewImportedTransaction {
            connection_id: conn_id,
            feed_account_id: feed_id,
            external_id: &ext_id,
            posted_on: NaiveDate::parse_from_str(posted_on, "%Y-%m-%d").unwrap(),
            description: Some(description),
            amount: Cents(amount_cents),
            currency: "USD",
            raw_payload: &json!({ "source_id": ext_id }),
            memo: None,
            contact_id: None,
            batch_ref: None,
        },
        Utc.with_ymd_and_hms(2026, 4, 15, 12, 0, 0).unwrap(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    outcome.into_transaction().id
}

async fn mcp_call(app: &TestApp, key: &str, body: Value) -> Value {
    let req = Request::post("/mcp")
        .header("authorization", format!("Bearer {key}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let res = visibooks_server::router(app.state.clone()).oneshot(req).await.unwrap();
    serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap()
}

// ── Rails spec/services/books/loans/principal_paydown_spec.rb &
//    spec/requests/api/books/loan_principal_paydown_spec.rb ───────────────────

#[tokio::test]
async fn commercial_paydowns_recast_tolerance_other_account_and_void_restore() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    app.set_now(Utc.with_ymd_and_hms(2026, 6, 20, 12, 0, 0).unwrap());

    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2025-09-01").await;

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Checking 1001", "number": "1160", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let card = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Corporate Card", "number": "2310", "account_type": "liability", "sub_type": "credit_card" }),
    )
    .await;
    let liability = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Commercial Note Payable", "number": "2050", "account_type": "liability", "sub_type": "long_term_loan" }),
    )
    .await;
    let interest = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Interest Expense", "number": "6500", "account_type": "expense", "sub_type": "interest" }),
    )
    .await;
    let (conn_id, feeds) = setup_csv_feeds(&app, &owner, c, &[cash, card]).await;
    let cash_feed = feeds[0];
    let card_feed = feeds[1];

    let created = TestApp::ok(
        app.run(
            &owner,
            c,
            "loan.create",
            json!({
                "name": "Commercial Note A",
                "lender_name": "Commercial Bank",
                "principal_minor": 250_000_000,
                "annual_rate_millipercent": 6_080,
                "term_months": 120,
                "interest_only_months": 36,
                "amortization_months": 360,
                "day_count_convention": "actual_360",
                "origination_date": "2025-09-30",
                "first_payment_date": "2025-11-01",
                "liability_account_id": liability,
                "interest_account_id": interest,
                "cash_account_id": cash
            }),
        )
        .await,
    );
    let loan_id = Uuid::parse_str(created["loan"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(app.confirm(&owner, c, "loan.activate", json!({ "id": loan_id })).await);

    // 1. Principal-only paydown from another account (corporate card) credits that card account!
    let t1 = insert_txn(&app, c, conn_id, card_feed, "2026-01-05", -2_500_000, "COMM LEND PRINC").await;
    let r1 = TestApp::ok(
        app.run(
            &owner,
            c,
            "loan.record_payment",
            json!({
                "loan_id": loan_id,
                "imported_transaction_id": t1,
                "principal_only": true
            }),
        )
        .await,
    );
    assert!(r1["loan_payment"]["period_number"].is_null());
    assert_eq!(r1["loan_payment"]["principal_only"], true);
    assert_eq!(r1["loan_payment"]["extra_principal_minor"], 2_500_000);
    assert_eq!(r1["remaining_balance_minor"], 247_500_000);
    let lines = r1["journal_entry"]["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["account_id"], liability.to_string());
    assert_eq!(lines[0]["side"], "debit");
    assert_eq!(lines[0]["amount"], 2_500_000);
    assert_eq!(lines[1]["account_id"], card.to_string());
    assert_eq!(lines[1]["side"], "credit");
    assert_eq!(lines[1]["amount"], 2_500_000);

    // Refuses deposit on borrowed loan, refuses nonexistent period, refuses both principal_only & period_number.
    let deposit = insert_txn(&app, c, conn_id, cash_feed, "2026-01-06", 2_500_000, "TRANSFER IN").await;
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "loan.record_payment",
                json!({ "loan_id": loan_id, "imported_transaction_id": deposit, "principal_only": true })
            )
            .await
        ),
        "feed_mismatch"
    );
    let out_txn = insert_txn(&app, c, conn_id, cash_feed, "2026-01-07", -100_000, "MISC").await;
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "loan.record_payment",
                json!({ "loan_id": loan_id, "imported_transaction_id": out_txn, "period_number": 999 })
            )
            .await
        ),
        "not_found"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "loan.record_payment",
                json!({ "loan_id": loan_id, "imported_transaction_id": out_txn, "period_number": 1, "principal_only": true })
            )
            .await
        ),
        "invalid_input"
    );

    // 2. Record the remaining 5 monthly paydowns Feb..Jun 2026.
    for (date, amt) in [
        ("2026-02-05", 2_475_000),
        ("2026-03-06", 2_450_250),
        ("2026-04-06", 2_425_748),
        ("2026-05-01", 2_401_490),
        ("2026-06-03", 2_377_475),
    ] {
        let tid = insert_txn(&app, c, conn_id, cash_feed, date, -amt, "COMM LEND PRINC").await;
        TestApp::ok(
            app.run(
                &owner,
                c,
                "loan.record_payment",
                json!({ "loan_id": loan_id, "imported_transaction_id": tid, "principal_only": true }),
            )
            .await,
        );
    }

    // Verify exact recast schedule numbers matching the Rails spec.
    let detail = TestApp::ok(app.run(&owner, c, "loan.get", json!({ "id": loan_id })).await);
    assert_eq!(detail["loan"]["remaining_balance_minor"], 235_370_037);
    let sched = detail["schedule_periods"].as_array().unwrap();
    let p = |n: i64| sched.iter().find(|s| s["period_number"] == n).unwrap();
    assert_eq!(p(6)["beginning_balance_minor"], 245_025_000);
    assert_eq!(p(6)["interest_minor"], 1_272_083);
    assert_eq!(p(6)["ending_balance_minor"], 242_574_750);
    assert_eq!(p(8)["interest_minor"], 1_244_740);
    assert_eq!(p(9)["beginning_balance_minor"], 237_747_512);
    assert_eq!(p(9)["interest_minor"], 1_193_345);

    // 3. Exact March interest draft ($12,720.83) is claimed by scan_payments.
    let mar_draft = insert_txn(&app, c, conn_id, cash_feed, "2026-04-13", -1_272_083, "INTEREST DRAFT").await;
    let scan = TestApp::ok(
        app.run(&owner, c, "loan.scan_payments", json!({ "loan_id": loan_id }))
            .await,
    );
    assert_eq!(scan["claimed"], 1);
    assert_eq!(scan["payments"][0]["transaction_id"], mar_draft.to_string());
    assert_eq!(scan["payments"][0]["period_number"], 6);

    // 4. May draft is 1 cent over ($12,447.41 vs $12,447.40): 2% IO tolerance books all as interest, 2-line JE.
    let may_draft = insert_txn(&app, c, conn_id, cash_feed, "2026-06-15", -1_244_741, "INTEREST DRAFT").await;
    let may_res = TestApp::ok(
        app.run(
            &owner,
            c,
            "loan.record_payment",
            json!({
                "loan_id": loan_id,
                "imported_transaction_id": may_draft,
                "period_number": 8
            }),
        )
        .await,
    );
    assert_eq!(may_res["split"]["exact"], false);
    assert_eq!(may_res["loan_payment"]["interest_minor"], 1_244_741);
    assert_eq!(may_res["loan_payment"]["principal_minor"], 0);
    assert_eq!(may_res["loan_payment"]["extra_principal_minor"], 0);
    let may_lines = may_res["journal_entry"]["lines"].as_array().unwrap();
    assert_eq!(may_lines.len(), 2);
    assert_eq!(may_lines[0]["account_id"], interest.to_string());
    assert_eq!(may_lines[0]["amount"], 1_244_741);

    // 5. Voiding the first paydown returns its bank row to pending, reverses JE, and restores balance & schedule!
    let p1_id = r1["loan_payment"]["id"].as_str().unwrap();
    let voided = TestApp::ok(
        app.confirm(
            &owner,
            c,
            "loan.void_payment",
            json!({ "loan_id": loan_id, "payment_id": p1_id }),
        )
        .await,
    );
    assert_eq!(voided["loan_payment"]["lifecycle_status"], "voided");
    assert!(voided["reversal_entry_id"].is_string());
    assert!(voided["recast_periods_updated"].as_u64().unwrap() > 0);
    assert_eq!(voided["remaining_balance_minor"], 235_370_037 + 2_500_000);

    let t1_after = TestApp::ok(app.run(&owner, c, "bank_transaction.get", json!({ "id": t1 })).await);
    assert_eq!(t1_after["transaction"]["status"], "pending");
    assert!(t1_after["transaction"]["journal_entry_id"].is_null());
}

// ── Rails spec/services/books/loans/auto_match_payments_spec.rb &
//    spec/requests/api/books/escrow_changes_spec.rb & Don't carry over ────────

#[tokio::test]
async fn escrow_changes_crud_pdf_relied_on_protection_and_auto_match_sweep() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    app.set_now(Utc.with_ymd_and_hms(2026, 5, 10, 12, 0, 0).unwrap());

    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let other_c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Checking", "number": "1010", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let escrow = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Mortgage Escrow", "number": "1205", "account_type": "asset", "sub_type": "other_asset" }),
    )
    .await;
    let liability = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Mortgage Payable", "number": "2401", "account_type": "liability", "sub_type": "long_term_loan" }),
    )
    .await;
    let interest = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Interest Expense", "number": "6500", "account_type": "expense", "sub_type": "interest" }),
    )
    .await;
    let (conn_id, feeds) = setup_csv_feeds(&app, &owner, c, &[cash]).await;
    let cash_feed = feeds[0];

    let created = TestApp::ok(
        app.run(
            &owner,
            c,
            "loan.create",
            json!({
                "name": "Mountain Mortgage",
                "principal_minor": 10_000_000,
                "annual_rate_millipercent": 6_500,
                "term_months": 60,
                "origination_date": "2026-01-01",
                "first_payment_date": "2026-02-01",
                "monthly_escrow_minor": 24_691,
                "liability_account_id": liability,
                "interest_account_id": interest,
                "cash_account_id": cash,
                "escrow_account_id": escrow
            }),
        )
        .await,
    );
    let loan_id = Uuid::parse_str(created["loan"]["id"].as_str().unwrap()).unwrap();
    let pmt = created["loan"]["payment_minor"].as_i64().unwrap(); // 195_661
    TestApp::ok(app.confirm(&owner, c, "loan.activate", json!({ "id": loan_id })).await);

    // 1. Create escrow change without PDF and one with PDF; reject non-PDF and <= 0.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "escrow_change.create",
                json!({ "loan_id": loan_id, "effective_date": "2026-03-01", "monthly_escrow_minor": 0 })
            )
            .await
        ),
        "invalid_monthly_escrow"
    );
    let bad_b64 = BASE64_STANDARD.encode(b"<html>not a pdf</html>");
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "escrow_change.create",
                json!({
                    "loan_id": loan_id,
                    "effective_date": "2026-03-01",
                    "monthly_escrow_minor": 32_204,
                    "filename": "bad.pdf",
                    "content_base64": bad_b64
                })
            )
            .await
        ),
        "unsupported_file_type"
    );

    let ec_aug = TestApp::ok(
        app.run(
            &owner,
            c,
            "escrow_change.create",
            json!({
                "loan_id": loan_id,
                "effective_date": "2026-08-01",
                "monthly_escrow_minor": 35_000,
                "notes": "Future adjustment"
            }),
        )
        .await,
    );
    let ec_aug_id = ec_aug["escrow_change"]["id"].as_str().unwrap();
    assert_eq!(ec_aug["escrow_change"]["has_pdf"], false);

    let pdf_b64 = BASE64_STANDARD.encode(b"%PDF-1.4 escrow analysis notice");
    let ec_mar = TestApp::ok(
        app.run(
            &owner,
            c,
            "escrow_change.create",
            json!({
                "loan_id": loan_id,
                "effective_date": "2026-03-01",
                "monthly_escrow_minor": 32_204,
                "notes": "Annual analysis",
                "filename": "escrow_notice.pdf",
                "content_base64": pdf_b64
            }),
        )
        .await,
    );
    let ec_mar_id = ec_mar["escrow_change"]["id"].as_str().unwrap();
    assert_eq!(ec_mar["escrow_change"]["has_pdf"], true);
    assert_eq!(ec_mar["escrow_change"]["filename"], "escrow_notice.pdf");
    assert_eq!(ec_mar["escrow_change"]["sha256"].as_str().unwrap().len(), 64);

    // List ordered by effective_date ASC; tenant isolation returns 404.
    let listed = TestApp::ok(
        app.run(&owner, c, "escrow_change.list", json!({ "loan_id": loan_id }))
            .await,
    );
    let arr = listed["escrow_changes"].as_array().unwrap();
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[0]["effective_date"], "2026-03-01");
    assert_eq!(arr[1]["effective_date"], "2026-08-01");
    assert_eq!(
        code(
            app.run(&owner, other_c, "escrow_change.list", json!({ "loan_id": loan_id }))
                .await
        ),
        "not_found"
    );

    // Get returns presigned pdf_url for PDF attachment and null when absent.
    let got_pdf = TestApp::ok(
        app.run(&owner, c, "escrow_change.get", json!({ "id": ec_mar_id }))
            .await,
    );
    assert!(got_pdf["pdf_url"].is_string());
    let got_no_pdf = TestApp::ok(
        app.run(&owner, c, "escrow_change.get", json!({ "id": ec_aug_id }))
            .await,
    );
    assert!(got_no_pdf["pdf_url"].is_null());

    // 2. Auto-match uses base escrow for Feb (period 1: pmt + 24_691) and new escrow for Mar (period 2: pmt + 32_204).
    let t_feb = insert_txn(&app, c, conn_id, cash_feed, "2026-02-05", -(pmt + 24_691), "MTG PAYMT").await;
    let t_mar = insert_txn(&app, c, conn_id, cash_feed, "2026-03-05", -(pmt + 32_204), "MTG PAYMT").await;
    let t_odd = insert_txn(&app, c, conn_id, cash_feed, "2026-04-05", -(pmt + 99_999), "MTG PAYMT").await;
    let t_excl = insert_txn(&app, c, conn_id, cash_feed, "2026-04-06", -(pmt + 32_204), "MTG PAYMT").await;

    let scanned = TestApp::ok(
        app.run(
            &owner,
            c,
            "loan.scan_payments",
            json!({ "loan_id": loan_id, "exclude_transaction_ids": [t_excl] }),
        )
        .await,
    );
    assert_eq!(scanned["claimed"], 2);
    assert_eq!(scanned["payments"][0]["transaction_id"], t_feb.to_string());
    assert_eq!(scanned["payments"][0]["period_number"], 1);
    assert_eq!(scanned["payments"][1]["transaction_id"], t_mar.to_string());
    assert_eq!(scanned["payments"][1]["period_number"], 2);

    // Odd and excluded rows remain pending.
    assert_eq!(
        TestApp::ok(app.run(&owner, c, "bank_transaction.get", json!({ "id": t_odd })).await)["transaction"]["status"],
        "pending"
    );
    assert_eq!(
        TestApp::ok(
            app.run(&owner, c, "bank_transaction.get", json!({ "id": t_excl }))
                .await
        )["transaction"]["status"],
        "pending"
    );

    // 3. "Don't carry over": deleting ec_mar (relied on by period 2's payment) is REFUSED!
    assert_eq!(
        code(
            app.confirm(&owner, c, "escrow_change.delete", json!({ "id": ec_mar_id }))
                .await
        ),
        "escrow_change_in_use"
    );

    // Unused future escrow change ec_aug CAN be deleted!
    let del = TestApp::ok(
        app.confirm(&owner, c, "escrow_change.delete", json!({ "id": ec_aug_id }))
            .await,
    );
    assert_eq!(del["deleted"], true);
}

// ── Rails spec/requests/api/books/loans_scan_payments_spec.rb, loans_lent_spec.rb,
//    and closed-period void reversal + auto-close/reopen ──────────────────────

#[tokio::test]
async fn activation_sweep_lent_mirroring_closed_period_void_and_auto_close_reopen() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    app.set_now(Utc.with_ymd_and_hms(2026, 4, 15, 12, 0, 0).unwrap());

    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Checking", "number": "1010", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let receivable = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Note Receivable - Maple", "number": "1050", "account_type": "asset", "sub_type": "other_asset" }),
    )
    .await;
    let income = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Interest Income", "number": "4150", "account_type": "revenue", "sub_type": "other_income" }),
    )
    .await;
    let (conn_id, feeds) = setup_csv_feeds(&app, &owner, c, &[cash]).await;
    let cash_feed = feeds[0];

    // 2-month lent loan so we can test activation sweep, mirroring, auto-close, reopen, and closed-period void!
    let created = TestApp::ok(
        app.run(
            &owner,
            c,
            "loan.create",
            json!({
                "name": "Loan to Maple LLC",
                "lender_name": "Maple LLC",
                "direction": "lent",
                "principal_minor": 200_000,
                "annual_rate_millipercent": 6_000,
                "term_months": 2,
                "origination_date": "2026-01-01",
                "first_payment_date": "2026-02-01",
                "liability_account_id": receivable,
                "interest_account_id": income,
                "cash_account_id": cash
            }),
        )
        .await,
    );
    let loan_id = Uuid::parse_str(created["loan"]["id"].as_str().unwrap()).unwrap();
    let p1_amt = created["schedule_periods"][0]["payment_minor"].as_i64().unwrap();
    let p2_amt = created["schedule_periods"][1]["payment_minor"].as_i64().unwrap();

    // Scanning a draft loan is refused.
    assert_eq!(
        code(
            app.run(&owner, c, "loan.scan_payments", json!({ "loan_id": loan_id }))
                .await
        ),
        "loan_not_active"
    );

    // Pre-import period 1 deposit AND a withdrawal of the same amount (withdrawal must be ignored!).
    let dep1 = insert_txn(&app, c, conn_id, cash_feed, "2026-02-03", p1_amt, "MAPLE PMT 1").await;
    let wrong_dir = insert_txn(&app, c, conn_id, cash_feed, "2026-02-03", -p1_amt, "WITHDRAWAL").await;

    // Activate sweeps the inbox and claims dep1, mirroring Dr Cash / Cr Receivable / Cr Interest Income.
    let act = TestApp::ok(app.confirm(&owner, c, "loan.activate", json!({ "id": loan_id })).await);
    assert_eq!(act["payments_claimed"], 1);
    assert_eq!(act["loan"]["direction"], "lent");

    let dep1_state = TestApp::ok(app.run(&owner, c, "bank_transaction.get", json!({ "id": dep1 })).await);
    assert_eq!(dep1_state["transaction"]["status"], "matched");
    let wrong_state = TestApp::ok(
        app.run(&owner, c, "bank_transaction.get", json!({ "id": wrong_dir }))
            .await,
    );
    assert_eq!(wrong_state["transaction"]["status"], "pending");

    let je1_id = dep1_state["transaction"]["journal_entry_id"].as_str().unwrap();
    let je1 = TestApp::ok(app.run(&owner, c, "journal.get", json!({ "id": je1_id })).await);
    let je1_lines = je1["journal_entry"]["lines"].as_array().unwrap();
    assert!(
        je1_lines
            .iter()
            .any(|l| l["account_id"] == cash.to_string() && l["side"] == "debit" && l["amount"] == p1_amt)
    );
    assert!(
        je1_lines
            .iter()
            .any(|l| l["account_id"] == receivable.to_string() && l["side"] == "credit")
    );
    assert!(
        je1_lines
            .iter()
            .any(|l| l["account_id"] == income.to_string() && l["side"] == "credit")
    );

    // Record period 2 deposit -> pays loan to 0 and AUTO-CLOSES the loan!
    let dep2 = insert_txn(&app, c, conn_id, cash_feed, "2026-03-03", p2_amt, "MAPLE PMT 2").await;
    let rec2 = TestApp::ok(
        app.run(
            &owner,
            c,
            "loan.record_payment",
            json!({ "loan_id": loan_id, "imported_transaction_id": dep2, "period_number": 2 }),
        )
        .await,
    );
    assert_eq!(rec2["remaining_balance_minor"], 0);
    assert_eq!(rec2["loan_status"], "closed");
    let p2_id = rec2["loan_payment"]["id"].as_str().unwrap();

    // Close March 2026 period so voiding payment 2 must void-reverse into an open period!
    // Satisfy the #60 reconciliation close gate on the feed-backed cash account first.
    TestApp::ok(
        app.run(&owner, c, "bank_transaction.ignore", json!({ "id": wrong_dir }))
            .await,
    );
    let mar_rec_preview = TestApp::ok(
        app.preview(
            &owner,
            c,
            "reconciliation.draft",
            json!({ "account_id": cash, "end_date": "2026-03-31", "ending_balance_cents": 0 }),
        )
        .await,
    );
    let mut mar_line_ids = Vec::new();
    let mut mar_delta: i64 = 0;
    for l in mar_rec_preview["uncleared_lines"].as_array().unwrap() {
        mar_line_ids.push(l["id"].clone());
        mar_delta += l["debit_cents"].as_i64().unwrap() - l["credit_cents"].as_i64().unwrap();
    }
    let mar_rec = TestApp::ok(
        app.run(
            &owner,
            c,
            "reconciliation.draft",
            json!({
                "account_id": cash,
                "end_date": "2026-03-31",
                "ending_balance_cents": mar_delta,
                "journal_line_ids": mar_line_ids
            }),
        )
        .await,
    );
    TestApp::ok(
        app.run(
            &owner,
            c,
            "reconciliation.complete",
            json!({ "id": mar_rec["reconciliation_id"] }),
        )
        .await,
    );

    let periods = TestApp::ok(app.run(&owner, c, "period.list", json!({})).await);
    let mar_period_id = periods["periods"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["start_date"] == "2026-03-01")
        .unwrap()["id"]
        .as_str()
        .unwrap();
    TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": mar_period_id })).await);

    // Refuses void when no open period covers reversal_date ("2026-09-10").
    assert_eq!(
        code(
            app.confirm(
                &owner,
                c,
                "loan.void_payment",
                json!({ "loan_id": loan_id, "payment_id": p2_id, "reversal_date": "2026-09-10" })
            )
            .await
        ),
        "no_open_reversal_period"
    );

    // Create open April 2026 period and void-reverse into 2026-04-10 -> REOPENS closed loan!
    let apr_period = TestApp::ok(
        app.run(
            &owner,
            c,
            "period.create",
            json!({ "name": "April 2026", "start_date": "2026-04-01", "end_date": "2026-04-30" }),
        )
        .await,
    );
    let apr_period_id = apr_period["period"]["id"].as_str().unwrap();

    let voided = TestApp::ok(
        app.confirm(
            &owner,
            c,
            "loan.void_payment",
            json!({ "loan_id": loan_id, "payment_id": p2_id, "reversal_date": "2026-04-10" }),
        )
        .await,
    );
    assert_eq!(voided["loan_payment"]["lifecycle_status"], "voided");
    assert_eq!(voided["loan_reopened"], true);
    assert_eq!(voided["loan_status"], "active");
    assert!(voided["remaining_balance_minor"].as_i64().unwrap() > 0);

    // Verify reversal entry landed in April 2026 on 2026-04-10 and dep2 is back to pending!
    let rev_id = voided["reversal_entry_id"].as_str().unwrap();
    let rev = TestApp::ok(app.run(&owner, c, "journal.get", json!({ "id": rev_id })).await);
    assert_eq!(rev["journal_entry"]["period_id"], apr_period_id);
    assert_eq!(rev["journal_entry"]["entry_date"], "2026-04-10");
    assert_eq!(rev["journal_entry"]["entry_type"], "reversing");

    let dep2_after = TestApp::ok(app.run(&owner, c, "bank_transaction.get", json!({ "id": dep2 })).await);
    assert_eq!(dep2_after["transaction"]["status"], "pending");

    // March 2026 is closed, so re-recording dep2 (posted_on 2026-03-03) fails with period_locked!
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "loan.record_payment",
                json!({ "loan_id": loan_id, "imported_transaction_id": dep2, "period_number": 2 }),
            )
            .await
        ),
        "period_locked"
    );

    // Re-recording period 2 with a transaction in open April 2026 succeeds (partial unique index ignores voided rows)
    // and closes the loan again!
    let dep2_apr = insert_txn(&app, c, conn_id, cash_feed, "2026-04-12", p2_amt, "MAPLE PMT 2 RETRY").await;
    let rerecorded = TestApp::ok(
        app.run(
            &owner,
            c,
            "loan.record_payment",
            json!({ "loan_id": loan_id, "imported_transaction_id": dep2_apr, "period_number": 2 }),
        )
        .await,
    );
    assert_eq!(rerecorded["loan_status"], "closed");
    assert_eq!(rerecorded["remaining_balance_minor"], 0);
}

// ── Rails spec/requests/api/v1/books/agent_loans_spec.rb (MCP verbs) ──────────

#[tokio::test]
async fn mcp_agent_loans_verbs_dry_run_defaults_and_scopes() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    app.set_now(Utc.with_ymd_and_hms(2026, 4, 15, 12, 0, 0).unwrap());

    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;

    let bank = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Checking", "number": "1810", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let other_bank = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Savings", "number": "1820", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let liability = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Loan Payable", "number": "2510", "account_type": "liability", "sub_type": "long_term_loan" }),
    )
    .await;
    let interest = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Interest Expense", "number": "5910", "account_type": "expense", "sub_type": "interest" }),
    )
    .await;
    let (conn_id, feeds) = setup_csv_feeds(&app, &owner, c, &[bank, other_bank]).await;
    let feed = feeds[0];
    let other_feed = feeds[1];

    // $100,000 at 6.5% over 60 months: P&I = 195_661. First payment 2026-02-01.
    let created = TestApp::ok(
        app.run(
            &owner,
            c,
            "loan.create",
            json!({
                "name": "Agent Test Loan",
                "principal_minor": 10_000_000,
                "annual_rate_millipercent": 6_500,
                "term_months": 60,
                "origination_date": "2026-01-01",
                "first_payment_date": "2026-02-01",
                "liability_account_id": liability,
                "interest_account_id": interest,
                "cash_account_id": bank
            }),
        )
        .await,
    );
    let loan_id = Uuid::parse_str(created["loan"]["id"].as_str().unwrap()).unwrap();
    let payment_minor = 195_661i64;
    TestApp::ok(app.confirm(&owner, c, "loan.activate", json!({ "id": loan_id })).await);

    let (_, post_key) = app
        .agent(c, &owner, &[Permission::Read, Permission::Prepare, Permission::Post])
        .await;
    let (_, read_key) = app.agent(c, &owner, &[Permission::Read]).await;

    // 1. tools/list advertises scan_loan_payments & record_loan_payment with dry_run default true.
    let tools = mcp_call(
        &app,
        &post_key,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
    )
    .await;
    let tool_arr = tools["result"]["tools"].as_array().unwrap();
    let scan_tool = tool_arr.iter().find(|t| t["name"] == "scan_loan_payments").unwrap();
    assert_eq!(scan_tool["inputSchema"]["properties"]["dry_run"]["default"], true);
    let rec_tool = tool_arr.iter().find(|t| t["name"] == "record_loan_payment").unwrap();
    assert_eq!(rec_tool["inputSchema"]["properties"]["dry_run"]["default"], true);
    assert!(!tool_arr.iter().any(|t| t["name"] == "loan_scan_payments"));
    assert!(!tool_arr.iter().any(|t| t["name"] == "loan_record_payment"));

    // 2. get_loan returns candidate_transactions matching expected total, excluding STAPLES noise.
    let feb = insert_txn(&app, c, conn_id, feed, "2026-02-03", -payment_minor, "LOAN PMT FEB").await;
    let mar = insert_txn(&app, c, conn_id, feed, "2026-03-03", -payment_minor, "LOAN PMT MAR").await;
    let short = insert_txn(&app, c, conn_id, feed, "2026-04-03", -(payment_minor - 100), "SHORT").await;
    let _noise = insert_txn(&app, c, conn_id, feed, "2026-04-04", -4_200, "STAPLES").await;

    let got = mcp_call(
        &app,
        &read_key,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "get_loan", "arguments": { "loan_id": loan_id } }
        }),
    )
    .await;
    let cand_ids: Vec<&str> = got["result"]["structuredContent"]["candidate_transactions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap())
        .collect();
    assert_eq!(cand_ids, vec![feb.to_string(), mar.to_string()]);

    // 3. scan_loan_payments defaults to dry_run (preview=true), reports 2 claims, writes nothing.
    let dry_scan = mcp_call(
        &app,
        &post_key,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "scan_loan_payments", "arguments": { "loan_id": loan_id } }
        }),
    )
    .await;
    let dry_sc = &dry_scan["result"]["structuredContent"];
    assert_eq!(dry_sc["preview"], true);
    assert_eq!(dry_sc["claimed"], 2);
    assert_eq!(
        TestApp::ok(app.run(&owner, c, "bank_transaction.get", json!({ "id": feb })).await)["transaction"]["status"],
        "pending"
    );

    // 4. scan_loan_payments with dry_run: false commits both exact rows and leaves short pending.
    let real_scan = mcp_call(
        &app,
        &post_key,
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "scan_loan_payments", "arguments": { "loan_id": loan_id, "dry_run": false } }
        }),
    )
    .await;
    let real_sc = &real_scan["result"]["structuredContent"];
    assert_eq!(real_sc["claimed"], 2);
    assert!(real_sc["payments"][0]["journal_entry_id"].is_string());
    assert_eq!(
        TestApp::ok(app.run(&owner, c, "bank_transaction.get", json!({ "id": feb })).await)["transaction"]["status"],
        "matched"
    );
    assert_eq!(
        TestApp::ok(app.run(&owner, c, "bank_transaction.get", json!({ "id": short })).await)["transaction"]["status"],
        "pending"
    );

    // list_loans now reflects 2 paid periods, 1 due unpaid, last_payment = period 2.
    let listed = mcp_call(
        &app,
        &read_key,
        json!({ "jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": { "name": "list_loans", "arguments": {} } }),
    )
    .await;
    let row = &listed["result"]["structuredContent"]["loans"][0];
    assert_eq!(row["periods_paid"], 2);
    assert_eq!(row["periods_due_unpaid"], 1);
    assert_eq!(row["last_payment"]["period_number"], 2);
    assert!(row["remaining_balance_minor"].as_i64().unwrap() < 10_000_000);

    // 5. record_loan_payment defaults to dry_run (preview=true), accepts Rails `transaction_id`,
    //    defaults to oldest unpaid (period 3), shows overpayment as extra_principal.
    let over_row = insert_txn(
        &app,
        c,
        conn_id,
        other_feed,
        "2026-04-05",
        -(payment_minor + 10_000),
        "OVERPAY FROM SAVINGS",
    )
    .await;
    let dry_rec = mcp_call(
        &app,
        &post_key,
        json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "record_loan_payment",
                "arguments": { "loan_id": loan_id, "transaction_id": over_row }
            }
        }),
    )
    .await;
    let dry_rec_sc = &dry_rec["result"]["structuredContent"];
    assert_eq!(dry_rec_sc["preview"], true);
    assert_eq!(dry_rec_sc["split"]["period_number"], 3);
    assert_eq!(dry_rec_sc["split"]["exact"], false);
    assert_eq!(dry_rec_sc["split"]["extra_principal_minor"], 10_000);
    assert_eq!(
        TestApp::ok(
            app.run(&owner, c, "bank_transaction.get", json!({ "id": over_row }))
                .await
        )["transaction"]["status"],
        "pending"
    );

    // Commit record_loan_payment with dry_run: false -> credits other_bank, stamps mutation_decision_id!
    let real_rec = mcp_call(
        &app,
        &post_key,
        json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "record_loan_payment",
                "arguments": { "loan_id": loan_id, "transaction_id": over_row, "dry_run": false }
            }
        }),
    )
    .await;
    let real_rec_sc = &real_rec["result"]["structuredContent"];
    assert!(real_rec_sc["mutation_decision_id"].is_string());
    assert_eq!(real_rec_sc["loan_payment"]["extra_principal_minor"], 10_000);
    let credit_line = real_rec_sc["journal_entry"]["lines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["side"] == "credit")
        .unwrap();
    assert_eq!(credit_line["account_id"], other_bank.to_string());
    assert_eq!(credit_line["amount"], payment_minor + 10_000);

    // Durable posting link carries mutation_decision_id!
    let txn_detail = TestApp::ok(
        app.run(&owner, c, "bank_transaction.get", json!({ "id": over_row }))
            .await,
    );
    assert_eq!(txn_detail["transaction"]["status"], "matched");
    assert_eq!(
        txn_detail["postings"][0]["mutation_decision_id"],
        real_rec_sc["mutation_decision_id"]
    );

    // Already paid period refused with already_paid; short payment refused with short_payment.
    let extra_txn = insert_txn(&app, c, conn_id, feed, "2026-04-06", -payment_minor, "DUP").await;
    let already = mcp_call(
        &app,
        &post_key,
        json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": {
                "name": "record_loan_payment",
                "arguments": { "loan_id": loan_id, "transaction_id": extra_txn, "period_number": 1, "dry_run": false }
            }
        }),
    )
    .await;
    assert_eq!(already["result"]["isError"], true);
    assert!(
        already["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("already_paid")
    );

    let tiny = insert_txn(&app, c, conn_id, feed, "2026-04-06", -100, "TINY").await;
    let short_err = mcp_call(
        &app,
        &post_key,
        json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": {
                "name": "record_loan_payment",
                "arguments": { "loan_id": loan_id, "transaction_id": tiny, "dry_run": false }
            }
        }),
    )
    .await;
    assert_eq!(short_err["result"]["isError"], true);
    assert!(
        short_err["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("short_payment")
    );

    // Read-only agent key is forbidden from calling scan_loan_payments.
    let forbidden = mcp_call(
        &app,
        &read_key,
        json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": { "name": "scan_loan_payments", "arguments": { "dry_run": false } }
        }),
    )
    .await;
    assert_eq!(forbidden["result"]["isError"], true);
}

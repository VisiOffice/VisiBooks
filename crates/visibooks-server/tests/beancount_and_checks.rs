//! Integration tests for issue #287:
//! - Part 1: Beancount ledger export (`ledger_export.create` with `format: "beancount"`),
//!   deterministic bytes, round-trip parsing & validation with the in-repo Beancount reader.
//! - Part 2: Recorded balance checks from statements, CSV uploads, and feed syncs;
//!   `statement_balance_checks` invariant; `balance_check_mismatch` in `report.exceptions`;
//!   dismissal via `exception_dismissal.create`; forced RLS isolation.
//! - Part 3: Beancount-inspired invariant checks (`leaf_only_posting`, `unused_accounts`,
//!   `duplicate_transactions`, `one_currency_per_account`, `year_end_close_zeroes_pl`),
//!   all warnings that never block `period.close`.

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use chrono::{Duration, NaiveDate, TimeZone, Utc};
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::beancount::parse_and_validate_beancount;
use visibooks_domain::invariants::{
    CHECK_DUPLICATE_TRANSACTIONS, CHECK_LEAF_ONLY_POSTING, CHECK_ONE_CURRENCY_PER_ACCOUNT,
    CHECK_STATEMENT_BALANCE_CHECKS, CHECK_TRIAL_BALANCE_TIES, CHECK_UNUSED_ACCOUNTS, CHECK_YEAR_END_CLOSE_ZEROES_PL,
    SKIP_REASON_DISABLED_FOR_COMPANY,
};
use visibooks_domain::permissions::{Permission, Role};
use visibooks_store::balance_checks as store_balance_checks;

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).unwrap()
}

async fn get_http(app: &TestApp, uri: &str) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let req = Request::get(uri).body(Body::empty()).unwrap();
    let res = visibooks_server::router(app.state.clone()).oneshot(req).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let body = res.into_body().collect().await.unwrap().to_bytes().to_vec();
    (status, headers, body)
}

async fn create_account(app: &TestApp, actor: &visibooks_server::Actor, company: Uuid, payload: Value) -> Uuid {
    let res = TestApp::ok(app.run(actor, company, "account.create", payload).await);
    Uuid::parse_str(res["account"]["id"].as_str().unwrap()).unwrap()
}

async fn create_and_post(
    app: &TestApp,
    actor: &visibooks_server::Actor,
    company: Uuid,
    input: Value,
) -> (Uuid, Vec<Uuid>) {
    let created = TestApp::ok(app.run(actor, company, "journal.create", input).await);
    let id = Uuid::parse_str(created["journal_entry"]["id"].as_str().unwrap()).unwrap();
    let line_ids: Vec<Uuid> = created["journal_entry"]["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| Uuid::parse_str(l["id"].as_str().unwrap()).unwrap())
        .collect();
    TestApp::ok(app.run(actor, company, "journal.post", json!({ "id": id })).await);
    (id, line_ids)
}

fn find_failure<'a>(report: &'a Value, check: &str) -> Option<&'a Value> {
    report["failures"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["check"] == check)
}

// ── Part 1: Beancount export ─────────────────────────────────────────────────

#[tokio::test]
async fn beancount_export_round_trips_accounts_transactions_segments_reconciliations_and_is_deterministic() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let t0 = Utc.with_ymd_and_hms(2026, 3, 20, 12, 0, 0).unwrap();
    app.set_now(t0);

    let owner = app.person("Owner").await;
    let company = app.company(&owner).await;
    TestApp::ok(
        app.run(
            &owner,
            company,
            "company.rename",
            json!({ "name": "Cedar Workshop LLC" }),
        )
        .await,
    );
    app.open_books(&owner, company, "2026-01-01").await;

    // Accounts spanning all five Beancount roots, parent hierarchy, collision, and an inactive account.
    let bank_parent = create_account(
        &app,
        &owner,
        company,
        json!({ "number": "1000", "name": "Bank Accounts", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let checking = create_account(
        &app,
        &owner,
        company,
        json!({
            "number": "1010",
            "name": "Operating Checking",
            "account_type": "asset",
            "sub_type": "bank",
            "parent_id": bank_parent
        }),
    )
    .await;
    let card = create_account(
        &app,
        &owner,
        company,
        json!({ "number": "2100", "name": "Corporate Card", "account_type": "liability", "sub_type": "credit_card" }),
    )
    .await;
    let equity = create_account(
        &app,
        &owner,
        company,
        json!({ "number": "3000", "name": "Owner's Equity", "account_type": "equity", "sub_type": "owners_equity" }),
    )
    .await;
    let revenue = create_account(
        &app,
        &owner,
        company,
        json!({ "number": "4000", "name": "Design Services", "account_type": "revenue", "sub_type": "income" }),
    )
    .await;
    let expense = create_account(
        &app,
        &owner,
        company,
        json!({ "number": "5010", "name": "Shop Supplies", "account_type": "expense", "sub_type": "other_expense" }),
    )
    .await;
    let legacy = create_account(
        &app,
        &owner,
        company,
        json!({ "number": "5990", "name": "Retired Expense", "account_type": "expense", "sub_type": "other_expense" }),
    )
    .await;

    // Contact (payee) & line segment.
    let customer = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                company,
                "contact.create",
                json!({ "name": "Harbor Builders", "contact_type": "customer" }),
            )
            .await,
        )["contact"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let vendor = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                company,
                "contact.create",
                json!({ "name": "Metro Dumpster", "contact_type": "vendor" }),
            )
            .await,
        )["contact"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();

    // Enable segmentation so we can attach a line segment to the revenue line.
    TestApp::ok(
        app.run(
            &owner,
            company,
            "settings.update",
            json!({ "segmentation_enabled": true }),
        )
        .await,
    );

    let seg_type = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                company,
                "segment_type.create",
                json!({ "name": "Department", "code": "dept" }),
            )
            .await,
        )["segment_type"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let seg_ops = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                company,
                "segment.create",
                json!({ "segment_type_id": seg_type, "name": "Operations", "code": "OPS" }),
            )
            .await,
        )["segment"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();

    // 1. Capital contribution
    let (e_cap, cap_lines) = create_and_post(
        &app,
        &owner,
        company,
        json!({
            "entry_date": "2026-01-05",
            "memo": "Owner contribution",
            "lines": [
                { "account_id": checking, "side": "debit", "amount": 200_000 },
                { "account_id": equity, "side": "credit", "amount": 200_000 },
            ]
        }),
    )
    .await;

    // 2. Customer sale with payee + line segment
    let (e_sale, sale_lines) = create_and_post(
        &app,
        &owner,
        company,
        json!({
            "entry_date": "2026-01-15",
            "memo": "January design retainer",
            "contact_id": customer,
            "lines": [
                { "account_id": checking, "side": "debit", "amount": 75_050, "memo": "ACH deposit" },
                {
                    "account_id": revenue,
                    "side": "credit",
                    "amount": 75_050,
                    "segments": [{ "segment_type_id": seg_type, "segment_id": seg_ops }]
                },
            ]
        }),
    )
    .await;

    // 3. Reversed expense on retired account (so retired account nets to 0 and can be deactivated).
    let (e_mistake, _) = create_and_post(
        &app,
        &owner,
        company,
        json!({
            "entry_date": "2026-01-20",
            "memo": "Wrong account test",
            "contact_id": vendor,
            "lines": [
                { "account_id": legacy, "side": "debit", "amount": 10_000 },
                { "account_id": checking, "side": "credit", "amount": 10_000 },
            ]
        }),
    )
    .await;
    let rev_res = TestApp::ok(
        app.confirm(&owner, company, "journal.reverse", json!({ "id": e_mistake }))
            .await,
    );
    let e_reversal = Uuid::parse_str(rev_res["reversal"]["id"].as_str().unwrap()).unwrap();

    // Deactivate retired account.
    TestApp::ok(
        app.run(&owner, company, "account.deactivate", json!({ "id": legacy }))
            .await,
    );

    // 4. Credit card expense on Jan 31 (tests start-of-next-day balance assertion date).
    let (e_card, card_lines) = create_and_post(
        &app,
        &owner,
        company,
        json!({
            "entry_date": "2026-01-31",
            "memo": "Lumber and fasteners",
            "contact_id": vendor,
            "lines": [
                { "account_id": expense, "side": "debit", "amount": 18_425 },
                { "account_id": card, "side": "credit", "amount": 18_425 },
            ]
        }),
    )
    .await;

    // 5. Draft entry (must NOT appear in Beancount export).
    TestApp::ok(
        app.run(
            &owner,
            company,
            "journal.create",
            json!({
                "entry_date": "2026-02-05",
                "memo": "UNPOSTED SECRET DRAFT",
                "lines": [
                    { "account_id": expense, "side": "debit", "amount": 99_999 },
                    { "account_id": checking, "side": "credit", "amount": 99_999 },
                ]
            }),
        )
        .await,
    );

    // Complete reconciliations for both checking ($2,750.50) and credit card ($184.25 owed).
    let recon_chk = TestApp::ok(
        app.run(
            &owner,
            company,
            "reconciliation.create",
            json!({
                "account_id": checking,
                "start_date": "2026-01-01",
                "end_date": "2026-01-31",
                "ending_balance_cents": 275_050,
            }),
        )
        .await,
    );
    let recon_chk_id = Uuid::parse_str(recon_chk["reconciliation"]["id"].as_str().unwrap()).unwrap();
    for line_id in [cap_lines[0], sale_lines[0]] {
        TestApp::ok(
            app.run(
                &owner,
                company,
                "reconciliation.toggle_line",
                json!({ "id": recon_chk_id, "journal_line_id": line_id }),
            )
            .await,
        );
    }
    TestApp::ok(
        app.run(
            &owner,
            company,
            "reconciliation.complete",
            json!({ "id": recon_chk_id }),
        )
        .await,
    );

    let recon_cc = TestApp::ok(
        app.run(
            &owner,
            company,
            "reconciliation.create",
            json!({
                "account_id": card,
                "start_date": "2026-01-01",
                "end_date": "2026-01-31",
                "ending_balance_cents": 18_425,
            }),
        )
        .await,
    );
    let recon_cc_id = Uuid::parse_str(recon_cc["reconciliation"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.run(
            &owner,
            company,
            "reconciliation.toggle_line",
            json!({ "id": recon_cc_id, "journal_line_id": card_lines[1] }),
        )
        .await,
    );
    TestApp::ok(
        app.run(&owner, company, "reconciliation.complete", json!({ "id": recon_cc_id }))
            .await,
    );

    // Export as Beancount.
    let exp1 = TestApp::ok(
        app.run(
            &owner,
            company,
            "ledger_export.create",
            json!({ "format": "beancount" }),
        )
        .await,
    );
    assert_eq!(exp1["export"]["format"], "beancount");
    assert_eq!(exp1["export"]["format_version"], 1);
    assert_eq!(
        exp1["export"]["filename"],
        format!("visibooks-ledger-{company}-2026-03-20.beancount")
    );
    assert_eq!(exp1["balance_assertions_emitted"], 2);
    assert_eq!(exp1["balance_assertions_skipped"], 0);

    let url1 = exp1["download_url"].as_str().unwrap();
    let (status, headers, bytes1) = get_http(&app, url1).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers.get(header::CONTENT_TYPE).unwrap(), "text/plain; charset=utf-8");
    let text1 = std::str::from_utf8(&bytes1).expect("UTF-8 beancount");
    assert!(!text1.contains("UNPOSTED SECRET DRAFT"));
    assert_eq!(
        hex::encode(Sha256::digest(&bytes1)),
        exp1["export"]["sha256"].as_str().unwrap()
    );

    // Parse & validate round-trip with the in-repo Beancount reader.
    let parsed = parse_and_validate_beancount(text1).expect("exported beancount must pass validator");
    assert_eq!(parsed.options["title"], "Cedar Workshop LLC");
    assert_eq!(parsed.options["operating_currency"], "USD");
    assert_eq!(parsed.opens.len(), 7);
    assert_eq!(parsed.closes.len(), 1);
    assert_eq!(parsed.closes[0].account, "Expenses:Retired-Expense");
    assert_eq!(parsed.transactions.len(), 5);
    assert_eq!(parsed.balances.len(), 2);

    // Verify hierarchy, metadata, payee, narration, segments, and amounts.
    let sale_txn = parsed
        .transactions
        .iter()
        .find(|t| t.metadata["visibooks-id"] == e_sale.to_string())
        .expect("sale transaction exported");
    assert_eq!(sale_txn.payee.as_deref(), Some("Harbor Builders"));
    assert_eq!(sale_txn.narration, "January design retainer");
    assert!(sale_txn.metadata.contains_key("visibooks-number"));
    assert_eq!(sale_txn.postings[0].account, "Assets:Bank-Accounts:Operating-Checking");
    assert_eq!(sale_txn.postings[0].amount, Cents(75_050));
    assert_eq!(sale_txn.postings[0].currency, "USD");
    assert_eq!(sale_txn.postings[1].account, "Income:Design-Services");
    assert_eq!(sale_txn.postings[1].amount, Cents(-75_050));
    assert_eq!(sale_txn.postings[1].metadata["segment-dept"], "OPS");

    // Reversed entry and reversal are both included.
    assert!(
        parsed.transactions.iter().any(
            |t| t.metadata["visibooks-id"] == e_mistake.to_string() && t.metadata["visibooks-status"] == "reversed"
        )
    );
    assert!(
        parsed
            .transactions
            .iter()
            .any(|t| t.metadata["visibooks-id"] == e_reversal.to_string()
                && t.metadata["visibooks-reversal-of"] == e_mistake.to_string())
    );
    assert!(
        parsed
            .transactions
            .iter()
            .any(|t| t.metadata["visibooks-id"] == e_cap.to_string())
    );
    assert!(
        parsed
            .transactions
            .iter()
            .any(|t| t.metadata["visibooks-id"] == e_card.to_string())
    );

    // Balance assertions for both checking and credit card.
    let chk_bal = parsed
        .balances
        .iter()
        .find(|b| b.account == "Assets:Bank-Accounts:Operating-Checking")
        .unwrap();
    assert_eq!(chk_bal.date, d(2026, 2, 1));
    assert_eq!(chk_bal.amount, Cents(275_050));
    let cc_bal = parsed
        .balances
        .iter()
        .find(|b| b.account == "Liabilities:Corporate-Card")
        .unwrap();
    assert_eq!(cc_bal.date, d(2026, 2, 1));
    assert_eq!(cc_bal.amount, Cents(-18_425));

    // Determinism: advancing the clock and exporting the exact same books produces byte-identical output!
    app.set_now(t0 + Duration::days(5));
    let exp2 = TestApp::ok(
        app.run(
            &owner,
            company,
            "ledger_export.create",
            json!({ "format": "beancount" }),
        )
        .await,
    );
    let (_, _, bytes2) = get_http(&app, exp2["download_url"].as_str().unwrap()).await;
    assert_eq!(
        bytes1, bytes2,
        "same books must produce byte-identical .beancount output"
    );
    assert_eq!(exp1["export"]["sha256"], exp2["export"]["sha256"]);

    // ledger_export.list surfaces format and valid download URLs.
    let listed = TestApp::ok(app.run(&owner, company, "ledger_export.list", empty()).await);
    let items = listed["exports"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["format"], "beancount");
    let (list_status, list_headers, list_bytes) = get_http(&app, items[0]["download_url"].as_str().unwrap()).await;
    assert_eq!(list_status, StatusCode::OK);
    assert_eq!(
        list_headers.get(header::CONTENT_TYPE).unwrap(),
        "text/plain; charset=utf-8"
    );
    assert_eq!(list_bytes, bytes1);
}

// ── Part 2: Balance checks from statements, CSV uploads, and feed syncs ──────

#[tokio::test]
async fn balance_checks_record_never_post_surface_in_invariants_and_exceptions_and_dismiss() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let t0 = Utc.with_ymd_and_hms(2026, 4, 5, 12, 0, 0).unwrap();
    app.set_now(t0);

    let owner = app.person("Owner").await;
    let company_a = app.company(&owner).await;
    let company_b = app.company(&owner).await;
    app.open_books(&owner, company_a, "2026-01-01").await;
    app.open_books(&owner, company_b, "2026-01-01").await;

    let bank = create_account(
        &app,
        &owner,
        company_a,
        json!({ "number": "1010", "name": "Operating Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let equity = create_account(
        &app,
        &owner,
        company_a,
        json!({ "number": "3000", "name": "Owner Capital", "account_type": "equity", "sub_type": "owners_equity" }),
    )
    .await;
    let conn = TestApp::ok(
        app.run(
            &owner,
            company_a,
            "connection.create",
            json!({ "provider": "csv", "account_ids": [bank] }),
        )
        .await,
    );
    let feed_account_id = Uuid::parse_str(conn["connection"]["feed_accounts"][0]["id"].as_str().unwrap()).unwrap();

    // Post $1,000.00 into checking on March 10.
    create_and_post(
        &app,
        &owner,
        company_a,
        json!({
            "entry_date": "2026-03-10",
            "memo": "Opening capital",
            "lines": [
                { "account_id": bank, "side": "debit", "amount": 100_000 },
                { "account_id": equity, "side": "credit", "amount": 100_000 },
            ]
        }),
    )
    .await;

    let entries_before = TestApp::ok(app.run(&owner, company_a, "journal.list", empty()).await)["journal_entries"]
        .as_array()
        .unwrap()
        .len();

    // 1. Record a mismatching statement balance check ($1,250.00 expected vs $1,000.00 book).
    let rec = TestApp::ok(
        app.run(
            &owner,
            company_a,
            "balance_check.record",
            json!({
                "feed_account_id": feed_account_id,
                "check_date": "2026-03-31",
                "expected_cents": 125_000,
                "source": "statement",
                "note": "March PDF statement",
            }),
        )
        .await,
    );
    let check_id = Uuid::parse_str(rec["balance_check"]["id"].as_str().unwrap()).unwrap();
    assert_eq!(rec["created"], true);
    assert_eq!(rec["balance_check"]["matches"], false);
    assert_eq!(rec["balance_check"]["ledger_balance_cents"], 100_000);
    assert_eq!(rec["balance_check"]["difference_cents"], -25_000);

    // Checks are recorded, NEVER posted to the ledger.
    let entries_after = TestApp::ok(app.run(&owner, company_a, "journal.list", empty()).await)["journal_entries"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(entries_before, entries_after);

    // RLS isolation: company B sees zero balance checks.
    let b_list = TestApp::ok(app.run(&owner, company_b, "balance_check.list", empty()).await);
    assert_eq!(b_list["balance_checks"], json!([]));
    assert_eq!(
        code(
            app.run(&owner, company_b, "balance_check.get", json!({ "id": check_id }))
                .await
        ),
        "not_found"
    );

    // Invariant check reports Warning (does NOT make books `!ok` or block close).
    let inv = TestApp::ok(app.run(&owner, company_a, "ledger.check_invariants", empty()).await);
    assert_eq!(inv["ok"], true);
    let f = find_failure(&inv, CHECK_STATEMENT_BALANCE_CHECKS).expect("expected statement_balance_checks warning");
    assert_eq!(f["severity"], "warning");
    assert_eq!(f["evidence"]["mismatches"][0]["balance_check_id"], check_id.to_string());
    assert_eq!(f["evidence"]["mismatches"][0]["difference_minor"], -25_000);

    // Mismatch appears in report.exceptions as `balance_check_mismatch`.
    let exc = TestApp::ok(app.run(&owner, company_a, "report.exceptions", empty()).await);
    let exc_item = exc["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["category"] == "balance_check_mismatch")
        .expect("expected balance_check_mismatch in report.exceptions");
    assert_eq!(exc_item["severity"], "warning");
    assert_eq!(exc_item["resource_type"], "balance_check");
    assert_eq!(exc_item["resource_id"], check_id.to_string());
    assert_eq!(exc_item["amount_cents"], 25_000);

    // Person dismisses the mismatch through existing `exception_dismissal.create`.
    TestApp::ok(
        app.run(
            &owner,
            company_a,
            "exception_dismissal.create",
            json!({
                "category": "balance_check_mismatch",
                "action": "dismissed",
                "resource_type": "balance_check",
                "resource_id": check_id,
                "reason": "Deposit in transit cleared April 1",
            }),
        )
        .await,
    );
    let exc_after_dismiss = TestApp::ok(app.run(&owner, company_a, "report.exceptions", empty()).await);
    assert!(
        exc_after_dismiss["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|i| i["resource_id"] != check_id.to_string()),
        "dismissed balance check mismatch must not appear in report.exceptions"
    );

    // 2. Post the missing $250.00 on March 31 -> statement check now matches and invariant passes!
    create_and_post(
        &app,
        &owner,
        company_a,
        json!({
            "entry_date": "2026-03-31",
            "memo": "March 31 deposit",
            "lines": [
                { "account_id": bank, "side": "debit", "amount": 25_000 },
                { "account_id": equity, "side": "credit", "amount": 25_000 },
            ]
        }),
    )
    .await;
    let inv_clean = TestApp::ok(app.run(&owner, company_a, "ledger.check_invariants", empty()).await);
    assert!(find_failure(&inv_clean, CHECK_STATEMENT_BALANCE_CHECKS).is_none());

    // 3. Uploading a bank CSV with a running `balance` column automatically records a `csv_upload` balance check!
    let csv = "Date,Description,Amount,Balance\n2026-04-01,Office Coffee,-15.00,1235.00\n2026-04-02,Client Deposit,100.00,1335.00\n";
    let prev = TestApp::ok(
        app.run(
            &owner,
            company_a,
            "feed_csv_upload.preview",
            json!({
                "feed_account_id": feed_account_id,
                "filename": "april-checking.csv",
                "content_base64": BASE64.encode(csv),
            }),
        )
        .await,
    );
    let upload_id = Uuid::parse_str(prev["feed_csv_upload_id"].as_str().unwrap()).unwrap();
    let confirmed = TestApp::ok(
        app.run(
            &owner,
            company_a,
            "feed_csv_upload.confirm",
            json!({ "id": upload_id, "row_indices": [0, 1] }),
        )
        .await,
    );
    let csv_check_id = Uuid::parse_str(
        confirmed["recorded_balance_check_id"]
            .as_str()
            .expect("CSV with running balance should record a balance check"),
    )
    .unwrap();
    let csv_check = TestApp::ok(
        app.run(&owner, company_a, "balance_check.get", json!({ "id": csv_check_id }))
            .await,
    );
    assert_eq!(csv_check["balance_check"]["check_date"], "2026-04-02");
    assert_eq!(csv_check["balance_check"]["expected_cents"], 133_500);
    assert_eq!(csv_check["balance_check"]["source"], "csv_upload");
    assert_eq!(csv_check["balance_check"]["matches"], false);

    // 4. Feed sync helper records a `feed_sync` balance check cleanly.
    {
        let mut tx = app.store.begin(company_a).await.unwrap();
        let saved = store_balance_checks::record_from_feed_sync(
            &mut tx,
            company_a,
            feed_account_id,
            d(2026, 4, 3),
            Cents(125_000),
            t0,
        )
        .await
        .unwrap()
        .expect("mapped feed should record balance check");
        assert_eq!(saved.0.expected_cents, Cents(125_000));
        tx.commit().await.unwrap();
    }
}

// ── Part 3: Beancount-inspired invariant checks ──────────────────────────────

#[tokio::test]
async fn part3_beancount_validator_checks_warn_without_blocking_close() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let t0 = Utc.with_ymd_and_hms(2026, 1, 5, 12, 0, 0).unwrap();
    app.set_now(t0);

    let owner = app.person("Owner").await;
    let company = app.company(&owner).await;
    app.open_books(&owner, company, "2025-01-01").await;

    let bank = create_account(
        &app,
        &owner,
        company,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let ar = create_account(
        &app,
        &owner,
        company,
        json!({ "number": "1100", "name": "Accounts Receivable", "account_type": "asset", "sub_type": "accounts_receivable" }),
    )
    .await;
    TestApp::ok(
        app.run(&owner, company, "settings.update", json!({ "ar_account_id": ar }))
            .await,
    );
    let retained = create_account(
        &app,
        &owner,
        company,
        json!({ "number": "3200", "name": "Retained Earnings", "account_type": "equity", "sub_type": "retained_earnings" }),
    )
    .await;
    let rev = create_account(
        &app,
        &owner,
        company,
        json!({ "number": "4000", "name": "Consulting Revenue", "account_type": "revenue", "sub_type": "income" }),
    )
    .await;
    let parent_exp = create_account(
        &app,
        &owner,
        company,
        json!({ "number": "5000", "name": "Operating Expenses", "account_type": "expense", "sub_type": "other_expense" }),
    )
    .await;
    let _child_exp = create_account(
        &app,
        &owner,
        company,
        json!({
            "number": "5010",
            "name": "Software",
            "account_type": "expense",
            "sub_type": "software",
            "parent_id": parent_exp
        }),
    )
    .await;
    let dormant = create_account(
        &app,
        &owner,
        company,
        json!({ "number": "5090", "name": "Unused Travel", "account_type": "expense", "sub_type": "other_expense" }),
    )
    .await;

    // 1. leaf_only_posting: post directly to parent_exp (which has child_exp).
    create_and_post(
        &app,
        &owner,
        company,
        json!({
            "entry_date": "2026-01-10",
            "memo": "Direct posting on parent",
            "lines": [
                { "account_id": parent_exp, "side": "debit", "amount": 5_000 },
                { "account_id": bank, "side": "credit", "amount": 5_000 },
            ]
        }),
    )
    .await;

    // 2. duplicate_transactions: post two identical entries on the same date.
    for _ in 0..2 {
        create_and_post(
            &app,
            &owner,
            company,
            json!({
                "entry_date": "2026-01-12",
                "memo": "Duplicate deposit",
                "lines": [
                    { "account_id": bank, "side": "debit", "amount": 12_345 },
                    { "account_id": rev, "side": "credit", "amount": 12_345 },
                ]
            }),
        )
        .await;
    }

    // 3. one_currency_per_account: post one USD invoice and one EUR invoice into the same AR & Revenue accounts.
    let customer = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                company,
                "contact.create",
                json!({ "name": "Alder Systems", "contact_type": "customer" }),
            )
            .await,
        )["contact"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    for cur in ["USD", "EUR"] {
        let inv = TestApp::ok(
            app.run(
                &owner,
                company,
                "invoice.create",
                json!({
                    "contact_id": customer,
                    "issue_date": "2026-01-15",
                    "due_date": "2026-02-14",
                    "currency": cur,
                    "lines": [{ "description": "Retainer", "quantity": "1", "unit_price_cents": 20_000, "revenue_account_id": rev }],
                }),
            )
            .await,
        );
        let inv_id = Uuid::parse_str(inv["invoice"]["id"].as_str().unwrap()).unwrap();
        TestApp::ok(
            app.confirm(&owner, company, "invoice.post", json!({ "id": inv_id }))
                .await,
        );
    }
    let _ = ar;

    // 4. year_end_close_zeroes_pl: close 2025 cleanly, then post a backdated 2025 entry after close.
    create_and_post(
        &app,
        &owner,
        company,
        json!({
            "entry_date": "2025-12-15",
            "memo": "2025 sale",
            "lines": [
                { "account_id": bank, "side": "debit", "amount": 50_000 },
                { "account_id": rev, "side": "credit", "amount": 50_000 },
            ]
        }),
    )
    .await;
    let (agent, _key) = app
        .agent(company, &owner, &[Permission::Read, Permission::Prepare])
        .await;
    let close_prop = TestApp::ok(
        app.run(
            &agent,
            company,
            "proposal.create",
            json!({
                "kind": "closing_entry",
                "title": "Close FY2025",
                "rationale": "Close FY2025 P&L into retained earnings",
                "payload": {
                    "close_date": "2025-12-31",
                    "entry_date": "2026-01-01",
                    "splits": [{ "account_id": retained, "percent": "100" }],
                }
            }),
        )
        .await,
    );
    let close_prop_id = Uuid::parse_str(close_prop["proposal"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.run(&owner, company, "proposal.approve", json!({ "id": close_prop_id }))
            .await,
    );
    // Clean right after close!
    let inv_after_close = TestApp::ok(app.run(&owner, company, "ledger.check_invariants", empty()).await);
    assert!(
        find_failure(&inv_after_close, CHECK_YEAR_END_CLOSE_ZEROES_PL).is_none(),
        "clean FY2025 close must pass year_end_close_zeroes_pl"
    );

    // Backdate a 2025 adjusting entry after closing -> triggers year_end_close_zeroes_pl!
    create_and_post(
        &app,
        &owner,
        company,
        json!({
            "entry_date": "2025-12-28",
            "entry_type": "adjusting",
            "memo": "Late 2025 revenue",
            "lines": [
                { "account_id": bank, "side": "debit", "amount": 8_000 },
                { "account_id": rev, "side": "credit", "amount": 8_000 },
            ]
        }),
    )
    .await;

    // 5. unused_accounts: advance clock 95 days so `dormant` (and `child_exp`) are > 90 days old with 0 lines.
    //    `unused_accounts` is optional and off by default, so before opting in it is skipped with `disabled_for_company`.
    app.set_now(t0 + Duration::days(95));

    let inv_default = TestApp::ok(app.run(&owner, company, "ledger.check_invariants", empty()).await);
    assert_eq!(inv_default["ok"], true);
    assert_eq!(inv_default["critical_count"], 0);
    assert!(
        find_failure(&inv_default, CHECK_UNUSED_ACCOUNTS).is_none(),
        "unused_accounts must be off by default"
    );
    let skipped_unused = inv_default["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["check"] == CHECK_UNUSED_ACCOUNTS)
        .expect("unused_accounts should appear in skipped when disabled");
    assert_eq!(skipped_unused["reason"], SKIP_REASON_DISABLED_FOR_COMPANY);
    assert!(skipped_unused.get("issue").is_none());

    // Opt in to `unused_accounts` for this company -> warning now fires alongside the other 4 Part 3 checks.
    TestApp::ok(
        app.run(
            &owner,
            company,
            "settings.update",
            json!({ "enabled_optional_checks": [CHECK_UNUSED_ACCOUNTS] }),
        )
        .await,
    );

    let inv = TestApp::ok(app.run(&owner, company, "ledger.check_invariants", empty()).await);
    // All 5 Part 3 checks are warnings -> `ok` stays true (never critical / never blocks period.close).
    assert_eq!(inv["ok"], true);
    assert_eq!(inv["critical_count"], 0);

    for check in [
        CHECK_LEAF_ONLY_POSTING,
        CHECK_UNUSED_ACCOUNTS,
        CHECK_DUPLICATE_TRANSACTIONS,
        CHECK_ONE_CURRENCY_PER_ACCOUNT,
        CHECK_YEAR_END_CLOSE_ZEROES_PL,
    ] {
        let f = find_failure(&inv, check).unwrap_or_else(|| panic!("expected warning failure for {check}"));
        assert_eq!(f["severity"], "warning", "{check} must be warning severity");
    }

    // Confirm dormant account is listed in unused_accounts evidence.
    let unused_f = find_failure(&inv, CHECK_UNUSED_ACCOUNTS).unwrap();
    let unused_ids: Vec<&str> = unused_f["evidence"]["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["account_id"].as_str().unwrap())
        .collect();
    assert!(unused_ids.contains(&dormant.to_string().as_str()));

    // Verify these warning checks do NOT block `period.close`!
    let feb = TestApp::ok(
        app.run(
            &owner,
            company,
            "period.create",
            json!({ "name": "February 2026", "start_date": "2026-02-01", "end_date": "2026-02-28" }),
        )
        .await,
    );
    let feb_id = Uuid::parse_str(feb["period"]["id"].as_str().unwrap()).unwrap();
    let readiness = TestApp::ok(
        app.run(
            &owner,
            company,
            "report.close_readiness",
            json!({ "period_id": feb_id }),
        )
        .await,
    );
    assert_eq!(readiness["books_ok"], true);
    assert_eq!(readiness["ready"], true);
    let closed = TestApp::ok(app.run(&owner, company, "period.close", json!({ "id": feb_id })).await);
    assert_eq!(closed["period"]["status"], "closed");
}

#[tokio::test]
async fn balance_check_permissions_and_input_validation() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let viewer = app.person("Viewer").await;
    let company = app.company(&owner).await;
    app.grant(company, &viewer, Role::Viewer).await;

    let bank = create_account(
        &app,
        &owner,
        company,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;

    // Viewer cannot record, can list.
    assert_eq!(
        code(
            app.run(
                &viewer,
                company,
                "balance_check.record",
                json!({ "account_id": bank, "check_date": "2026-03-31", "expected_cents": 10_000 })
            )
            .await
        ),
        "forbidden"
    );
    TestApp::ok(app.run(&viewer, company, "balance_check.list", empty()).await);

    // Must provide account_id or feed_account_id.
    assert_eq!(
        code(
            app.run(
                &owner,
                company,
                "balance_check.record",
                json!({ "check_date": "2026-03-31", "expected_cents": 10_000 })
            )
            .await
        ),
        "invalid_input"
    );

    // Exact duplicate record returns no_change.
    TestApp::ok(
        app.run(
            &owner,
            company,
            "balance_check.record",
            json!({ "account_id": bank, "check_date": "2026-03-31", "expected_cents": 10_000 }),
        )
        .await,
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                company,
                "balance_check.record",
                json!({ "account_id": bank, "check_date": "2026-03-31", "expected_cents": 10_000 })
            )
            .await
        ),
        "no_change"
    );
}

// ── Issue #292: Optional invariant checks (unused_accounts off by default) ───

#[tokio::test]
async fn unused_accounts_optional_check_off_by_default_opt_in_and_guardrails() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let t0 = Utc.with_ymd_and_hms(2026, 1, 10, 12, 0, 0).unwrap();
    app.set_now(t0);

    let owner = app.person("Owner").await;
    let viewer = app.person("Viewer").await;
    let accountant = app.person("Accountant").await;
    let company_a = app.company(&owner).await;
    let company_b = app.company(&owner).await;
    app.grant(company_a, &viewer, Role::Viewer).await;
    app.grant(company_a, &accountant, Role::Accountant).await;
    app.open_books(&owner, company_a, "2026-01-01").await;
    app.open_books(&owner, company_b, "2026-01-01").await;

    let (agent, _key) = app
        .agent(
            company_a,
            &owner,
            &[Permission::Read, Permission::Prepare, Permission::Post],
        )
        .await;

    // Seed default-style unused accounts in both companies (including an unused expense account).
    let dormant_a = create_account(
        &app,
        &owner,
        company_a,
        json!({ "number": "5080", "name": "Unused Marketing", "account_type": "expense", "sub_type": "marketing" }),
    )
    .await;
    let _dormant_b = create_account(
        &app,
        &owner,
        company_b,
        json!({ "number": "5080", "name": "Unused Marketing", "account_type": "expense", "sub_type": "marketing" }),
    )
    .await;

    let mar_a = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                company_a,
                "period.create",
                json!({ "name": "March 2026", "start_date": "2026-03-01", "end_date": "2026-03-31" }),
            )
            .await,
        )["period"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let mar_b = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                company_b,
                "period.create",
                json!({ "name": "March 2026", "start_date": "2026-03-01", "end_date": "2026-03-31" }),
            )
            .await,
        )["period"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();

    // Advance 95 days so the unused leaf accounts exceed the 90-day threshold.
    app.set_now(t0 + Duration::days(95));

    // 1. Off by default: `settings.get` reports empty list; `ledger.check_invariants` skips
    //    `unused_accounts` with `disabled_for_company`; `report.close_readiness` scores 100.
    let initial_settings = TestApp::ok(app.run(&owner, company_a, "settings.get", empty()).await);
    assert_eq!(initial_settings["settings"]["enabled_optional_checks"], json!([]));

    let inv_off = TestApp::ok(app.run(&owner, company_a, "ledger.check_invariants", empty()).await);
    assert_eq!(inv_off["ok"], true);
    assert_eq!(inv_off["clean"], true);
    assert_eq!(inv_off["warning_count"], 0);
    assert!(find_failure(&inv_off, CHECK_UNUSED_ACCOUNTS).is_none());
    assert!(
        !inv_off["passed"]
            .as_array()
            .unwrap()
            .contains(&json!(CHECK_UNUSED_ACCOUNTS))
    );
    let skipped = inv_off["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["check"] == CHECK_UNUSED_ACCOUNTS)
        .expect("unused_accounts must be reported under skipped when disabled");
    assert_eq!(skipped["reason"], SKIP_REASON_DISABLED_FOR_COMPANY);
    assert!(skipped.get("issue").is_none());

    let cr_off = TestApp::ok(
        app.run(
            &owner,
            company_a,
            "report.close_readiness",
            json!({ "period_id": mar_a }),
        )
        .await,
    );
    assert_eq!(cr_off["books_ok"], true);
    assert_eq!(cr_off["ready"], true);
    assert_eq!(cr_off["readiness_score"], 100);
    assert_eq!(cr_off["warnings"], json!([]));
    assert!(
        !cr_off["summary"]["invariants_passed"]
            .as_array()
            .unwrap()
            .contains(&json!(CHECK_UNUSED_ACCOUNTS))
    );

    // 2. Agent keys and non-admin people are refused from enabling optional checks.
    assert_eq!(
        code(
            app.run(
                &agent,
                company_a,
                "settings.update",
                json!({ "enabled_optional_checks": [CHECK_UNUSED_ACCOUNTS] }),
            )
            .await
        ),
        "person_only"
    );
    for non_admin in [&viewer, &accountant] {
        assert_eq!(
            code(
                app.run(
                    non_admin,
                    company_a,
                    "settings.update",
                    json!({ "enabled_optional_checks": [CHECK_UNUSED_ACCOUNTS] }),
                )
                .await
            ),
            "forbidden"
        );
    }

    // 3. Unknown or non-optional check names are refused without writing events.
    let events_before_bad = TestApp::ok(app.run(&owner, company_a, "event.list", empty()).await)["events"]
        .as_array()
        .unwrap()
        .len();
    for bad_name in ["not_a_real_check", CHECK_TRIAL_BALANCE_TIES, "", " unused_accounts "] {
        assert_eq!(
            code(
                app.run(
                    &owner,
                    company_a,
                    "settings.update",
                    json!({ "enabled_optional_checks": [bad_name] }),
                )
                .await
            ),
            "unknown_optional_check",
            "expected unknown_optional_check for {bad_name:?}"
        );
    }
    let events_after_bad = TestApp::ok(app.run(&owner, company_a, "event.list", empty()).await)["events"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(events_before_bad, events_after_bad);

    // 4. Enabling `unused_accounts` for company A writes a `settings.updated` event,
    //    brings back the warning in both `ledger.check_invariants` and `report.close_readiness`,
    //    and drops the readiness score from 100 to 95.
    let enabled = TestApp::ok(
        app.run(
            &owner,
            company_a,
            "settings.update",
            json!({ "enabled_optional_checks": [CHECK_UNUSED_ACCOUNTS, CHECK_UNUSED_ACCOUNTS] }),
        )
        .await,
    );
    assert_eq!(
        enabled["settings"]["enabled_optional_checks"],
        json!([CHECK_UNUSED_ACCOUNTS])
    );
    assert_eq!(enabled["event_ids"].as_array().unwrap().len(), 1);

    let evs = TestApp::ok(app.run(&owner, company_a, "event.list", empty()).await);
    assert_eq!(evs["events"][0]["kind"], "settings.updated");
    assert_eq!(
        evs["events"][0]["payload"]["changes"]["enabled_optional_checks"],
        json!({ "from": [], "to": [CHECK_UNUSED_ACCOUNTS] })
    );

    // Re-applying the same setting is a no_change.
    assert_eq!(
        code(
            app.run(
                &owner,
                company_a,
                "settings.update",
                json!({ "enabled_optional_checks": [CHECK_UNUSED_ACCOUNTS] }),
            )
            .await
        ),
        "no_change"
    );

    let inv_on = TestApp::ok(app.run(&owner, company_a, "ledger.check_invariants", empty()).await);
    assert_eq!(inv_on["ok"], true);
    assert_eq!(inv_on["clean"], false);
    assert_eq!(inv_on["warning_count"], 1);
    let unused_f = find_failure(&inv_on, CHECK_UNUSED_ACCOUNTS).expect("expected unused_accounts warning");
    assert_eq!(unused_f["severity"], "warning");
    assert!(
        unused_f["evidence"]["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["account_id"] == dormant_a.to_string())
    );
    assert!(
        !inv_on["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["check"] == CHECK_UNUSED_ACCOUNTS)
    );

    let cr_on = TestApp::ok(
        app.run(
            &owner,
            company_a,
            "report.close_readiness",
            json!({ "period_id": mar_a }),
        )
        .await,
    );
    assert_eq!(cr_on["books_ok"], true);
    assert_eq!(cr_on["ready"], true);
    assert_eq!(cr_on["readiness_score"], 95);
    assert_eq!(cr_on["summary"]["invariant_warnings"], 1);
    assert!(
        cr_on["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["category"] == format!("invariant_{CHECK_UNUSED_ACCOUNTS}"))
    );

    // 5. Company B is isolated and still has `unused_accounts` off -> score stays 100.
    let cr_b = TestApp::ok(
        app.run(
            &owner,
            company_b,
            "report.close_readiness",
            json!({ "period_id": mar_b }),
        )
        .await,
    );
    assert_eq!(cr_b["readiness_score"], 100);
    assert_eq!(cr_b["warnings"], json!([]));

    // 6. Disabling `unused_accounts` again restores score 100 and skips it again.
    let disabled = TestApp::ok(
        app.run(
            &owner,
            company_a,
            "settings.update",
            json!({ "enabled_optional_checks": [] }),
        )
        .await,
    );
    assert_eq!(disabled["settings"]["enabled_optional_checks"], json!([]));

    let cr_restored = TestApp::ok(
        app.run(
            &owner,
            company_a,
            "report.close_readiness",
            json!({ "period_id": mar_a }),
        )
        .await,
    );
    assert_eq!(cr_restored["readiness_score"], 100);
    assert_eq!(cr_restored["warnings"], json!([]));

    // 7. When enabled on a company with NO unused accounts > 90 days, it passes and appears in `invariants_passed`.
    let company_c = app.company(&owner).await;
    app.open_books(&owner, company_c, "2026-01-01").await;
    let mar_c = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                company_c,
                "period.create",
                json!({ "name": "March 2026", "start_date": "2026-03-01", "end_date": "2026-03-31" }),
            )
            .await,
        )["period"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    TestApp::ok(
        app.run(
            &owner,
            company_c,
            "settings.update",
            json!({ "enabled_optional_checks": [CHECK_UNUSED_ACCOUNTS] }),
        )
        .await,
    );
    let inv_c = TestApp::ok(app.run(&owner, company_c, "ledger.check_invariants", empty()).await);
    assert_eq!(inv_c["clean"], true);
    assert!(
        inv_c["passed"]
            .as_array()
            .unwrap()
            .contains(&json!(CHECK_UNUSED_ACCOUNTS))
    );
    let cr_c = TestApp::ok(
        app.run(
            &owner,
            company_c,
            "report.close_readiness",
            json!({ "period_id": mar_c }),
        )
        .await,
    );
    assert_eq!(cr_c["readiness_score"], 100);
    assert!(
        cr_c["summary"]["invariants_passed"]
            .as_array()
            .unwrap()
            .contains(&json!(CHECK_UNUSED_ACCOUNTS))
    );
}

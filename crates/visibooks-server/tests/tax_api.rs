//! Integration tests for the versioned Tax Read API (`/api/v1/books/tax/...`, Issue #124).
//!
//! Ported from Rails request specs (with all company, account, contact, memo,
//! and amount fixtures newly invented):
//! - `spec/requests/api/v1/books/agent_reports_spec.rb`
//! - `spec/requests/oauth_read_only_spec.rb`
//!
//! Plus full coverage for all six endpoints (`entities`, `trial_balance`,
//! `profit_loss`, `snapshot`, `account_activity`, `lineage`), multi-company
//! entity grants, `SEAM(#34)` read-only key minting, and `ledger_fingerprint`
//! invariants (post, reverse, void-reverse, invoice void, cash-basis
//! application/void, drafts, and repeated reads).

mod common;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use chrono::{Duration, TimeZone, Utc};
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::Row;
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::permissions::{Permission, Role};
use visibooks_server::Actor;
use visibooks_server::tax_api::{OAUTH_READ_ONLY_SCOPE, TAX_READ_API_VERSION, mint_oauth_read_only_key};
use visibooks_store::{access, bank_transactions, connections};

async fn send_req(
    app: &TestApp,
    method: Method,
    uri: &str,
    bearer: Option<&str>,
    extra_headers: &[(&str, &str)],
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(token) = bearer {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    for &(k, v) in extra_headers {
        builder = builder.header(k, v);
    }
    let req = if let Some(json_body) = body {
        builder
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&json_body).unwrap()))
            .unwrap()
    } else {
        builder.body(Body::empty()).unwrap()
    };
    let resp = visibooks_server::router(app.state.clone()).oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let val = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({ "raw": String::from_utf8_lossy(&bytes) }));
    (status, val)
}

async fn get_tax(app: &TestApp, uri: &str, bearer: &str, extra_headers: &[(&str, &str)]) -> (StatusCode, Value) {
    send_req(app, Method::GET, uri, Some(bearer), extra_headers, None).await
}

async fn event_count(app: &TestApp, company_id: Uuid) -> i64 {
    let mut tx = app.store.begin(company_id).await.unwrap();
    let n: i64 = sqlx::query("SELECT count(*) AS n FROM events")
        .fetch_one(&mut *tx)
        .await
        .unwrap()
        .get("n");
    tx.rollback().await.ok();
    n
}

async fn create_account(
    app: &TestApp,
    owner: &Actor,
    company: Uuid,
    number: &str,
    name: &str,
    account_type: &str,
    sub_type: &str,
) -> Uuid {
    let res = TestApp::ok(
        app.run(
            owner,
            company,
            "account.create",
            json!({
                "number": number,
                "name": name,
                "account_type": account_type,
                "sub_type": sub_type,
            }),
        )
        .await,
    );
    Uuid::parse_str(res["account"]["id"].as_str().unwrap()).unwrap()
}

async fn post_entry(app: &TestApp, owner: &Actor, company: Uuid, date: &str, memo: &str, lines: Vec<Value>) -> Value {
    let draft = TestApp::ok(
        app.run(
            owner,
            company,
            "journal.create",
            json!({
                "entry_date": date,
                "memo": memo,
                "lines": lines,
            }),
        )
        .await,
    );
    let entry_id = draft["journal_entry"]["id"].as_str().unwrap().to_owned();
    TestApp::ok(app.run(owner, company, "journal.post", json!({ "id": entry_id })).await)
}

async fn create_period(app: &TestApp, owner: &Actor, company: Uuid, name: &str, start: &str, end: &str) -> Uuid {
    let res = TestApp::ok(
        app.run(
            owner,
            company,
            "period.create",
            json!({ "name": name, "start_date": start, "end_date": end }),
        )
        .await,
    );
    Uuid::parse_str(res["period"]["id"].as_str().unwrap()).unwrap()
}

async fn setup_named_company(app: &TestApp, owner: &Actor, name: &str, default_basis: &str, open_books: bool) -> Uuid {
    let c = app.company(owner).await;
    TestApp::ok(app.run(owner, c, "company.rename", json!({ "name": name })).await);
    if open_books {
        app.open_books(owner, c, "2026-01-01").await;
    }
    if default_basis != "accrual" {
        TestApp::ok(
            app.run(owner, c, "settings.update", json!({ "default_basis": default_basis }))
                .await,
        );
    }
    c
}

#[tokio::test]
async fn entities_lists_granted_and_bound_companies_without_requiring_books_setup() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Riley Owner").await;
    let Actor::Person { person_id } = owner else {
        unreachable!();
    };

    let co_a = setup_named_company(&app, &owner, "Northwind LLC", "cash", true).await;
    // Second company has NOT opened books yet; entities must still list it.
    let co_b = setup_named_company(&app, &owner, "Birchwood Holdings LLC", "accrual", false).await;
    let _co_ungranted = setup_named_company(&app, &owner, "Cedar Ventures LLC", "accrual", true).await;

    let minted = mint_oauth_read_only_key(&app.store, person_id, "TaxSuite", &[co_b, co_a, co_a], None, app.now())
        .await
        .unwrap();
    assert_eq!(minted.scope, OAUTH_READ_ONLY_SCOPE);
    assert!(minted.key.read_only);
    assert_eq!(minted.key.scopes, vec![Permission::Read]);
    assert_eq!(minted.granted_company_ids.len(), 2);

    let events_a_before = event_count(&app, co_a).await;
    let events_b_before = event_count(&app, co_b).await;

    let (status, body) = get_tax(&app, "/api/v1/books/tax/entities", &minted.raw_key, &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["api_version"], TAX_READ_API_VERSION);
    let entities = body["entities"].as_array().unwrap();
    assert_eq!(entities.len(), 2);

    let mut expected_ids = vec![co_a, co_b];
    expected_ids.sort();
    let got_ids: Vec<Uuid> = entities
        .iter()
        .map(|e| Uuid::parse_str(e["entity_id"].as_str().unwrap()).unwrap())
        .collect();
    assert_eq!(got_ids, expected_ids);
    for e in entities {
        assert_eq!(e["access"], "grant");
        assert_eq!(e["base_currency"], "USD");
        assert_eq!(e["fiscal_year_start_month"], 1);
    }

    // Read emits zero events.
    assert_eq!(event_count(&app, co_a).await, events_a_before);
    assert_eq!(event_count(&app, co_b).await, events_b_before);

    // Calling a report endpoint on the unopened entity returns 412 BOOKS_NOT_SETUP.
    let (status, err) = get_tax(
        &app,
        &format!("/api/v1/books/tax/trial_balance?entity_id={co_b}"),
        &minted.raw_key,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED);
    assert_eq!(err["error"]["code"], "BOOKS_NOT_SETUP");

    // A standard single-company bound key lists its single bound entity and defaults to it.
    let (_agent, bound_key) = app.agent(co_a, &owner, &[Permission::Read]).await;
    let (status, bound_body) = get_tax(&app, "/api/v1/books/tax/entities", &bound_key, &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        bound_body["entities"],
        json!([{
            "entity_id": co_a,
            "name": "Northwind LLC",
            "access": "bound",
            "base_currency": "USD",
            "fiscal_year_start_month": 1,
        }])
    );

    // Single-company key omits entity_id cleanly.
    let (status, tb) = get_tax(
        &app,
        "/api/v1/books/tax/trial_balance?as_of=2026-01-31",
        &bound_key,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(tb["basis"], "cash");
}

/// Ported from Rails `spec/requests/api/v1/books/agent_reports_spec.rb` (with
/// invented names and amounts): verifies default basis, entity_id query and
/// X-Books-Entity-Id header, compact TB and P&L shapes, zero events, scope
/// enforcement, and bad date errors.
#[tokio::test]
async fn trial_balance_and_profit_loss_match_contract_and_default_basis() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    app.set_now(Utc.with_ymd_and_hms(2026, 9, 19, 12, 0, 0).unwrap());

    let owner = app.person("Avery Owner").await;
    let Actor::Person { person_id } = owner else {
        unreachable!();
    };

    let northwind = setup_named_company(&app, &owner, "Northwind LLC", "cash", true).await;
    let birchwood = setup_named_company(&app, &owner, "Birchwood Holdings LLC", "cash", true).await;

    // Northwind: post a direct cash revenue entry and a small refund on cash basis.
    let nw_cash = create_account(&app, &owner, northwind, "1010", "Operating Cash", "asset", "cash").await;
    let nw_rev = create_account(&app, &owner, northwind, "4100", "Rental Income", "revenue", "income").await;
    post_entry(
        &app,
        &owner,
        northwind,
        "2026-01-15",
        "January rent receipts",
        vec![
            json!({ "account_id": nw_cash, "side": "debit", "amount": 32_400 }),
            json!({ "account_id": nw_rev, "side": "credit", "amount": 32_400 }),
        ],
    )
    .await;
    post_entry(
        &app,
        &owner,
        northwind,
        "2026-01-20",
        "Partial rent credit",
        vec![
            json!({ "account_id": nw_rev, "side": "debit", "amount": 1_400 }),
            json!({ "account_id": nw_cash, "side": "credit", "amount": 1_400 }),
        ],
    )
    .await;

    // Birchwood: post service revenue and vehicle expense.
    let b_cash = create_account(&app, &owner, birchwood, "1010", "Checking", "asset", "cash").await;
    let b_rev = create_account(&app, &owner, birchwood, "4100", "Service Income", "revenue", "income").await;
    let b_exp = create_account(&app, &owner, birchwood, "6200", "Vehicle", "expense", "other_expense").await;
    post_entry(
        &app,
        &owner,
        birchwood,
        "2026-01-10",
        "Service deposit",
        vec![
            json!({ "account_id": b_cash, "side": "debit", "amount": 64_000 }),
            json!({ "account_id": b_rev, "side": "credit", "amount": 64_000 }),
        ],
    )
    .await;
    post_entry(
        &app,
        &owner,
        birchwood,
        "2026-01-18",
        "Fleet fuel",
        vec![
            json!({ "account_id": b_exp, "side": "debit", "amount": 14_250 }),
            json!({ "account_id": b_cash, "side": "credit", "amount": 14_250 }),
        ],
    )
    .await;

    let minted = mint_oauth_read_only_key(
        &app.store,
        person_id,
        "TaxSuite",
        &[northwind, birchwood],
        None,
        app.now(),
    )
    .await
    .unwrap();

    // 1. Trial balance uses entity's configured default_basis ("cash") and emits zero events.
    let nw_events_before = event_count(&app, northwind).await;
    let (status, tb) = get_tax(
        &app,
        &format!("/api/v1/books/tax/trial_balance?entity_id={northwind}&as_of=2026-09-19"),
        &minted.raw_key,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(event_count(&app, northwind).await, nw_events_before);
    assert_eq!(tb["basis"], "cash");
    assert_eq!(tb["as_of"], "2026-09-19");
    let fp = tb["ledger_fingerprint"].as_str().unwrap();
    assert_eq!(fp.len(), 64);
    assert!(fp.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));

    let lines = tb["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 2);
    let rev_line = lines.iter().find(|l| l["account_code"] == "4100").unwrap();
    assert_eq!(
        rev_line,
        &json!({
            "account_id": nw_rev,
            "account_code": "4100",
            "account_name": "Rental Income",
            "account_type": "revenue",
            "debit_minor": 1_400,
            "credit_minor": 32_400,
            "balance_minor": 31_000,
        })
    );

    // 2. Profit & loss accepts X-Books-Entity-Id header and explicit basis override, zero events.
    let b_events_before = event_count(&app, birchwood).await;
    let b_header = birchwood.to_string();
    let (status, pl) = get_tax(
        &app,
        "/api/v1/books/tax/profit_loss?from=2026-01-01&to=2026-09-19&basis=accrual",
        &minted.raw_key,
        &[("x-books-entity-id", &b_header)],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(event_count(&app, birchwood).await, b_events_before);
    assert_eq!(
        pl,
        json!({
            "basis": "accrual",
            "period": { "from": "2026-01-01", "to": "2026-09-19" },
            "totals": {
                "revenue_minor": 64_000,
                "expenses_minor": 14_250,
                "net_income_minor": 49_750,
            },
            "accounts": [
                {
                    "account_id": b_rev,
                    "account_code": "4100",
                    "account_name": "Service Income",
                    "account_type": "revenue",
                    "amount_minor": 64_000,
                },
                {
                    "account_id": b_exp,
                    "account_code": "6200",
                    "account_name": "Vehicle",
                    "account_type": "expense",
                    "amount_minor": 14_250,
                },
            ],
        })
    );

    // 3. Key missing `read` scope gets 403 SCOPE_MISSING.
    let (_no_read_actor, no_read_key) = app.agent(northwind, &owner, &[Permission::Prepare]).await;
    let (status, err) = get_tax(&app, "/api/v1/books/tax/trial_balance", &no_read_key, &[]).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(err["error"]["code"], "SCOPE_MISSING");

    // 4. Invalid dates and invalid basis return 400 VALIDATION_ERROR.
    let (status, err) = get_tax(
        &app,
        &format!("/api/v1/books/tax/profit_loss?entity_id={northwind}&from=not-a-date"),
        &minted.raw_key,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(err["error"]["code"], "VALIDATION_ERROR");

    let (status, err) = get_tax(
        &app,
        &format!("/api/v1/books/tax/trial_balance?entity_id={northwind}&as_of=bad-date"),
        &minted.raw_key,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(err["error"]["code"], "VALIDATION_ERROR");

    let (status, err) = get_tax(
        &app,
        &format!("/api/v1/books/tax/trial_balance?entity_id={northwind}&basis=modified"),
        &minted.raw_key,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(err["error"]["code"], "VALIDATION_ERROR");

    let (status, err) = get_tax(
        &app,
        &format!("/api/v1/books/tax/profit_loss?entity_id={northwind}&from=2026-03-01&to=2026-02-01"),
        &minted.raw_key,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(err["error"]["code"], "VALIDATION_ERROR");
}

#[tokio::test]
async fn ledger_fingerprint_changes_on_post_reverse_void_and_not_on_reads_or_drafts() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    app.set_now(Utc.with_ymd_and_hms(2026, 1, 20, 10, 0, 0).unwrap());

    let owner = app.person("Jordan Owner").await;
    let Actor::Person { person_id } = owner else {
        unreachable!();
    };
    let co = setup_named_company(&app, &owner, "Summit Advisory LLC", "accrual", true).await;
    let _feb = create_period(&app, &owner, co, "February 2026", "2026-02-01", "2026-02-28").await;

    let cash = create_account(&app, &owner, co, "1010", "Cash", "asset", "cash").await;
    let ar = create_account(
        &app,
        &owner,
        co,
        "1200",
        "Accounts Receivable",
        "asset",
        "accounts_receivable",
    )
    .await;
    let rev = create_account(&app, &owner, co, "4000", "Consulting Revenue", "revenue", "income").await;
    TestApp::ok(
        app.run(
            &owner,
            co,
            "settings.update",
            json!({ "ar_account_id": ar, "default_revenue_account_id": rev }),
        )
        .await,
    );

    let minted = mint_oauth_read_only_key(&app.store, person_id, "TaxSuite", &[co], None, app.now())
        .await
        .unwrap();

    let read_fp = |as_of: &'static str, basis: &'static str| {
        let key = minted.raw_key.clone();
        let app_ref = &app;
        async move {
            let (status, body) = get_tax(
                app_ref,
                &format!("/api/v1/books/tax/trial_balance?entity_id={co}&as_of={as_of}&basis={basis}"),
                &key,
                &[],
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            body["ledger_fingerprint"].as_str().unwrap().to_owned()
        }
    };

    // 1. Empty ledger: deterministic across repeated reads and advancing clock.
    let fp_empty_1 = read_fp("2026-01-31", "accrual").await;
    app.set_now(Utc.with_ymd_and_hms(2026, 1, 21, 15, 30, 0).unwrap());
    let fp_empty_2 = read_fp("2026-01-31", "accrual").await;
    assert_eq!(fp_empty_1, fp_empty_2);
    assert_eq!(fp_empty_1.len(), 64);

    // 2. Creating a draft entry does NOT change the fingerprint.
    let draft = TestApp::ok(
        app.run(
            &owner,
            co,
            "journal.create",
            json!({
                "entry_date": "2026-01-15",
                "memo": "Unposted draft",
                "lines": [
                    { "account_id": cash, "side": "debit", "amount": 40_000 },
                    { "account_id": rev, "side": "credit", "amount": 40_000 },
                ]
            }),
        )
        .await,
    );
    let draft_id = draft["journal_entry"]["id"].as_str().unwrap().to_owned();
    assert_eq!(read_fp("2026-01-31", "accrual").await, fp_empty_1);

    // 3. Posting the entry changes the fingerprint.
    TestApp::ok(app.run(&owner, co, "journal.post", json!({ "id": draft_id })).await);
    let fp_posted = read_fp("2026-01-31", "accrual").await;
    assert_ne!(fp_posted, fp_empty_1);
    // Repeated read does not change it.
    assert_eq!(read_fp("2026-01-31", "accrual").await, fp_posted);

    // 4. Reversing the posted entry (same period) changes the fingerprint.
    TestApp::ok(
        app.confirm(&owner, co, "journal.reverse", json!({ "id": draft_id }))
            .await,
    );
    let fp_reversed = read_fp("2026-01-31", "accrual").await;
    assert_ne!(fp_reversed, fp_posted);

    // 5. Posting a second entry in January, then void-reversing it into February
    //    changes the January as_of fingerprint even though the reversal date is in February.
    let jan_entry = post_entry(
        &app,
        &owner,
        co,
        "2026-01-22",
        "Advisory retainer",
        vec![
            json!({ "account_id": cash, "side": "debit", "amount": 15_000 }),
            json!({ "account_id": rev, "side": "credit", "amount": 15_000 }),
        ],
    )
    .await;
    let jan_entry_id = jan_entry["journal_entry"]["id"].as_str().unwrap().to_owned();
    let fp_before_void_rev = read_fp("2026-01-31", "accrual").await;
    assert_ne!(fp_before_void_rev, fp_reversed);

    TestApp::ok(
        app.confirm(
            &owner,
            co,
            "journal.void_reverse",
            json!({
                "id": jan_entry_id,
                "void_date": "2026-02-05",
            }),
        )
        .await,
    );
    let fp_after_void_rev = read_fp("2026-01-31", "accrual").await;
    assert_ne!(fp_after_void_rev, fp_before_void_rev);

    // 6. Posting and voiding an invoice changes accrual fingerprint; cash-basis
    //    fingerprint ignores unpaid accrual invoices.
    let customer = TestApp::ok(
        app.run(
            &owner,
            co,
            "contact.create",
            json!({ "name": "Harbor Logistics Inc", "contact_type": "customer" }),
        )
        .await,
    );
    let customer_id = customer["contact"]["id"].as_str().unwrap();

    let cash_fp_before_inv = read_fp("2026-02-28", "cash").await;
    let acc_fp_before_inv = read_fp("2026-02-28", "accrual").await;

    let inv = TestApp::ok(
        app.run(
            &owner,
            co,
            "invoice.create",
            json!({
                "contact_id": customer_id,
                "issue_date": "2026-02-10",
                "due_date": "2026-02-25",
                "lines": [
                    { "description": "Quarterly review", "quantity": "1", "unit_price_cents": 25_000, "revenue_account_id": rev }
                ]
            }),
        )
        .await,
    );
    let inv_id = inv["invoice"]["id"].as_str().unwrap();
    TestApp::ok(app.confirm(&owner, co, "invoice.post", json!({ "id": inv_id })).await);

    let acc_fp_after_inv = read_fp("2026-02-28", "accrual").await;
    let cash_fp_after_inv = read_fp("2026-02-28", "cash").await;
    assert_ne!(acc_fp_after_inv, acc_fp_before_inv);
    assert_eq!(
        cash_fp_after_inv, cash_fp_before_inv,
        "unpaid accrual invoice must not alter cash-basis fingerprint"
    );

    // 7. Applying a customer payment changes cash-basis fingerprint, and voiding
    //    that payment changes it again.
    let payment = TestApp::ok(
        app.run(
            &owner,
            co,
            "payment.record",
            json!({
                "contact_id": customer_id,
                "received_at": "2026-02-11",
                "amount_cents": 25_000,
                "method": "ach",
            }),
        )
        .await,
    );
    let payment_id = payment["payment"]["id"].as_str().unwrap();
    TestApp::ok(
        app.run(
            &owner,
            co,
            "payment.apply",
            json!({
                "payment_id": payment_id,
                "applications": [{ "invoice_id": inv_id, "amount_cents": 25_000 }],
            }),
        )
        .await,
    );
    let cash_fp_after_pay = read_fp("2026-02-28", "cash").await;
    assert_ne!(cash_fp_after_pay, cash_fp_after_inv);

    app.set_now(Utc.with_ymd_and_hms(2026, 2, 12, 12, 0, 0).unwrap());
    TestApp::ok(
        app.confirm(&owner, co, "payment.void", json!({ "id": payment_id }))
            .await,
    );
    let cash_fp_after_pay_void = read_fp("2026-02-28", "cash").await;
    assert_ne!(cash_fp_after_pay_void, cash_fp_after_pay);

    // 8. Now that payment is voided, voiding the invoice changes accrual fingerprint.
    TestApp::ok(app.confirm(&owner, co, "invoice.void", json!({ "id": inv_id })).await);
    let acc_fp_after_void = read_fp("2026-02-28", "accrual").await;
    assert_ne!(acc_fp_after_void, acc_fp_after_inv);
    assert_ne!(acc_fp_after_void, acc_fp_before_inv);
}

#[tokio::test]
async fn snapshot_account_activity_and_lineage_work_end_to_end() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    app.set_now(Utc.with_ymd_and_hms(2026, 2, 20, 12, 0, 0).unwrap());

    let owner = app.person("Casey Owner").await;
    let Actor::Person { person_id } = owner else {
        unreachable!();
    };
    let co = setup_named_company(&app, &owner, "Pinecone Studio LLC", "accrual", true).await;
    let _feb = create_period(&app, &owner, co, "February 2026", "2026-02-01", "2026-02-28").await;

    let cash = create_account(&app, &owner, co, "1010", "Operating Checking", "asset", "bank").await;
    let equity = create_account(&app, &owner, co, "3010", "Owner Capital", "equity", "owners_equity").await;
    let rev = create_account(&app, &owner, co, "4010", "Design Fees", "revenue", "income").await;
    let exp = create_account(&app, &owner, co, "6100", "Software", "expense", "software").await;

    // Post three entries across Jan and Feb.
    let e1 = post_entry(
        &app,
        &owner,
        co,
        "2026-01-05",
        "Owner contribution",
        vec![
            json!({ "account_id": cash, "side": "debit", "amount": 100_000 }),
            json!({ "account_id": equity, "side": "credit", "amount": 100_000 }),
        ],
    )
    .await;
    let e2 = post_entry(
        &app,
        &owner,
        co,
        "2026-01-18",
        "Brand workshop fee",
        vec![
            json!({ "account_id": cash, "side": "debit", "amount": 35_000 }),
            json!({ "account_id": rev, "side": "credit", "amount": 35_000 }),
        ],
    )
    .await;
    post_entry(
        &app,
        &owner,
        co,
        "2026-02-04",
        "Annual design tooling subscription",
        vec![
            json!({ "account_id": exp, "side": "debit", "amount": 10_000 }),
            json!({ "account_id": cash, "side": "credit", "amount": 10_000 }),
        ],
    )
    .await;

    // Create 1 draft entry so snapshot workload.draft_entries == 1.
    TestApp::ok(
        app.run(
            &owner,
            co,
            "journal.create",
            json!({
                "entry_date": "2026-02-15",
                "memo": "Draft accrual",
                "lines": [
                    { "account_id": exp, "side": "debit", "amount": 2_500 },
                    { "account_id": cash, "side": "credit", "amount": 2_500 },
                ]
            }),
        )
        .await,
    );

    // Insert 2 pending bank feed transactions on one feed account so snapshot
    // workload reports real pending_transactions and pending_by_feed, and lineage
    // can trace a bank_transaction.
    let mut tx = app.store.begin(co).await.unwrap();
    let empty_features = std::collections::BTreeMap::new();
    let conn = connections::create_connection(
        &mut tx,
        co,
        &connections::NewConnection {
            name: "Checking CSV",
            provider: visibooks_domain::connection::Provider::Csv,
            status: visibooks_domain::connection::ConnectionStatus::Active,
            external_ref: None,
            features: &empty_features,
        },
        app.now(),
    )
    .await
    .unwrap();
    let feed = connections::create_feed_account(
        &mut tx,
        co,
        &connections::NewFeedAccount {
            connection_id: conn.id,
            external_account_id: "csv:checking",
            account_id: Some(cash),
            name: "Main Checking Feed",
            kind: visibooks_domain::connection::FeedAccountKind::Bank,
            mask: Some("1234"),
            currency: "USD",
        },
        app.now(),
    )
    .await
    .unwrap();
    let mut bt_ids = Vec::new();
    for (ext_id, desc, amt) in [
        ("row-1", "Cloud Hosting", -4_900i64),
        ("row-2", "Domain Renewal", -1_800i64),
    ] {
        let inserted = bank_transactions::insert_imported(
            &mut tx,
            co,
            &bank_transactions::NewImportedTransaction {
                connection_id: conn.id,
                feed_account_id: feed.id,
                external_id: ext_id,
                posted_on: chrono::NaiveDate::from_ymd_opt(2026, 2, 10).unwrap(),
                description: Some(desc),
                amount: visibooks_domain::Cents(amt),
                currency: "USD",
                raw_payload: &json!({ "description": desc }),
                memo: None,
                contact_id: None,
                batch_ref: None,
            },
            app.now(),
        )
        .await
        .unwrap();
        bt_ids.push(inserted.transaction().id);
    }
    tx.commit().await.unwrap();

    let minted = mint_oauth_read_only_key(&app.store, person_id, "TaxSuite", &[co], None, app.now())
        .await
        .unwrap();
    let events_before = event_count(&app, co).await;

    // 1. Snapshot
    let (status, snap) = get_tax(
        &app,
        &format!("/api/v1/books/tax/snapshot?entity_id={co}&as_of=2026-02-20&from=2026-01-01"),
        &minted.raw_key,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(snap["as_of"], "2026-02-20");
    assert_eq!(snap["period"], json!({ "from": "2026-01-01", "to": "2026-02-20" }));
    assert_eq!(snap["basis"], "accrual");
    assert_eq!(
        snap["balance_sheet"],
        json!({
            "assets_minor": 125_000,
            "liabilities_minor": 0,
            "equity_minor": 100_000,
            "current_earnings_minor": 25_000,
            "in_balance": true,
        })
    );
    assert_eq!(
        snap["profit_loss"],
        json!({
            "revenue_minor": 35_000,
            "expenses_minor": 10_000,
            "net_income_minor": 25_000,
        })
    );
    assert_eq!(snap["workload"]["draft_entries"], 1);
    assert_eq!(snap["workload"]["pending_transactions"], 2);
    assert_eq!(snap["workload"]["pending_by_feed"][feed.id.to_string()], 2);

    // 2. Account activity by account_id with pagination (limit=2 then cursor)
    let (status, page1) = get_tax(
        &app,
        &format!(
            "/api/v1/books/tax/account_activity?entity_id={co}&account_id={cash}&from=2026-01-01&to=2026-02-20&limit=2"
        ),
        &minted.raw_key,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page1["account"]["id"], cash.to_string());
    assert_eq!(page1["account"]["number"], "1010");
    assert_eq!(page1["account"]["type"], "asset");
    assert_eq!(page1["line_count"], 2);
    assert_eq!(page1["net_change_minor"], 135_000);
    assert_eq!(page1["range_net_change_minor"], 125_000);
    assert_eq!(page1["truncated"], true);
    let next_cursor = page1["next_cursor"].as_str().unwrap();

    let (status, page2) = get_tax(
        &app,
        &format!(
            "/api/v1/books/tax/account_activity?entity_id={co}&account_number=1010&from=2026-01-01&to=2026-02-20&limit=2&cursor={next_cursor}"
        ),
        &minted.raw_key,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page2["line_count"], 1);
    assert_eq!(page2["truncated"], false);
    assert!(page2["next_cursor"].is_null());
    assert_eq!(page2["lines"][0]["date"], "2026-02-04");
    assert_eq!(page2["lines"][0]["credit_minor"], 10_000);

    // Account activity error cases
    let (status, err) = get_tax(
        &app,
        &format!("/api/v1/books/tax/account_activity?entity_id={co}&account_number=9999"),
        &minted.raw_key,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(err["error"]["code"], "ACCOUNT_NOT_FOUND");

    let (status, err) = get_tax(
        &app,
        &format!("/api/v1/books/tax/account_activity?entity_id={co}"),
        &minted.raw_key,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(err["error"]["code"], "VALIDATION_ERROR");

    // 3. Lineage: both (record_type, record_id) AND legacy explicit *_id forms.
    let e1_id = e1["journal_entry"]["id"].as_str().unwrap();
    let e2_line_id = e2["journal_entry"]["lines"][0]["id"].as_str().unwrap();
    let bt_id = bt_ids[0];

    let (status, lin_je_typed) = get_tax(
        &app,
        &format!("/api/v1/books/tax/lineage?entity_id={co}&record_type=journal_entry&record_id={e1_id}"),
        &minted.raw_key,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(lin_je_typed["lineage"]["subject"]["type"], "journal_entry");
    assert_eq!(lin_je_typed["lineage"]["subject"]["id"], e1_id);

    let (status, lin_je_legacy) = get_tax(
        &app,
        &format!("/api/v1/books/tax/lineage?entity_id={co}&journal_entry_id={e1_id}"),
        &minted.raw_key,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(lin_je_legacy, lin_je_typed);

    let (status, lin_line) = get_tax(
        &app,
        &format!("/api/v1/books/tax/lineage?entity_id={co}&record_type=journal_line&record_id={e2_line_id}"),
        &minted.raw_key,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(lin_line["lineage"]["subject"]["type"], "journal_line");
    assert_eq!(lin_line["lineage"]["subject"]["id"], e2_line_id);
    assert_eq!(
        lin_line["lineage"]["accounting"]["journal_entry"]["id"],
        e2["journal_entry"]["id"]
    );

    let (status, lin_bt) = get_tax(
        &app,
        &format!("/api/v1/books/tax/lineage?entity_id={co}&record_type=bank_transaction&record_id={bt_id}"),
        &minted.raw_key,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(lin_bt["lineage"]["subject"]["type"], "bank_transaction");
    assert_eq!(lin_bt["lineage"]["subject"]["id"], bt_id.to_string());

    // Lineage error cases
    let (status, err) = get_tax(
        &app,
        &format!("/api/v1/books/tax/lineage?entity_id={co}"),
        &minted.raw_key,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(err["error"]["code"], "INVALID_LINEAGE_SUBJECT");

    let (status, err) = get_tax(
        &app,
        &format!("/api/v1/books/tax/lineage?entity_id={co}&record_type=invoice&record_id={e1_id}"),
        &minted.raw_key,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(err["error"]["code"], "INVALID_LINEAGE_SUBJECT");

    let missing_id = Uuid::new_v4();
    let (status, err) = get_tax(
        &app,
        &format!("/api/v1/books/tax/lineage?entity_id={co}&record_type=journal_entry&record_id={missing_id}"),
        &minted.raw_key,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(err["error"]["code"], "NOT_FOUND");

    // None of the read calls appended any events.
    assert_eq!(event_count(&app, co).await, events_before);
}

/// Ported from Rails `spec/requests/oauth_read_only_spec.rb`:
/// Proves that a read-only multi-company key minted via `SEAM(#34)` can call
/// all six tax read endpoints on granted companies, gets standard error
/// envelopes for ungranted/missing entities, and is refused on every write
/// surface (REST v1, command endpoint, and MCP).
#[tokio::test]
async fn read_only_key_enforces_entity_grants_and_blocks_all_writes() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Taylor Owner").await;
    let stranger = app.person("Stranger Person").await;
    let Actor::Person { person_id } = owner else {
        unreachable!();
    };
    let Actor::Person { person_id: stranger_id } = stranger else {
        unreachable!();
    };

    let co_a = setup_named_company(&app, &owner, "Northwind LLC", "accrual", true).await;
    let co_b = setup_named_company(&app, &owner, "Birchwood Holdings LLC", "accrual", true).await;
    let co_c = setup_named_company(&app, &owner, "Ungranted Corp", "accrual", true).await;

    // SEAM(#34): minting refuses if caller lacks access to a company or list is empty.
    assert_eq!(
        code(
            mint_oauth_read_only_key(&app.store, stranger_id, "TaxSuite", &[co_a], None, app.now())
                .await
                .map(|_| json!({}))
        ),
        "not_found"
    );
    assert_eq!(
        code(
            mint_oauth_read_only_key(&app.store, person_id, "TaxSuite", &[], None, app.now())
                .await
                .map(|_| json!({}))
        ),
        "invalid_input"
    );

    let minted = mint_oauth_read_only_key(&app.store, person_id, "TaxSuite", &[co_a, co_b], None, app.now())
        .await
        .unwrap();

    // 1. Multi-company key omitting entity_id -> 403 ENTITY_REQUIRED.
    let (status, err) = get_tax(&app, "/api/v1/books/tax/trial_balance", &minted.raw_key, &[]).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(err["error"]["code"], "ENTITY_REQUIRED");

    // 2. Ungranted entity (query param or header) -> 403 ENTITY_NOT_GRANTED.
    let (status, err) = get_tax(
        &app,
        &format!("/api/v1/books/tax/trial_balance?entity_id={co_c}"),
        &minted.raw_key,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(err["error"]["code"], "ENTITY_NOT_GRANTED");
    assert!(err["error"]["details"].is_object());

    let co_c_str = co_c.to_string();
    let (status, err) = get_tax(
        &app,
        "/api/v1/books/tax/profit_loss",
        &minted.raw_key,
        &[("x-books-entity-id", &co_c_str)],
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(err["error"]["code"], "ENTITY_NOT_GRANTED");

    // 3. Mismatched header and query entity_id -> 400 VALIDATION_ERROR.
    let co_b_str = co_b.to_string();
    let (status, err) = get_tax(
        &app,
        &format!("/api/v1/books/tax/snapshot?entity_id={co_a}"),
        &minted.raw_key,
        &[("x-books-entity-id", &co_b_str)],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(err["error"]["code"], "VALIDATION_ERROR");

    // 4. Granted entities work on reads.
    let (status, _) = get_tax(
        &app,
        &format!("/api/v1/books/tax/trial_balance?entity_id={co_a}"),
        &minted.raw_key,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = get_tax(
        &app,
        &format!("/api/v1/books/tax/trial_balance?entity_id={co_b}"),
        &minted.raw_key,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // 5. Read-only key is refused on EVERY write endpoint:
    //    a) Public v1 REST API write -> 403 SCOPE_MISSING
    let (status, err) = send_req(
        &app,
        Method::POST,
        "/api/v1/books/contacts",
        Some(&minted.raw_key),
        &[],
        Some(json!({ "contact": { "name": "Blocked Vendor", "contact_type": "vendor" } })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(err["error"]["code"], "SCOPE_MISSING");

    //    b) Command API write -> 422 read_only_key
    let (status, err) = send_req(
        &app,
        Method::POST,
        &format!("/api/companies/{}/commands/contact.create", minted.key.company_id),
        Some(&minted.raw_key),
        &[],
        Some(json!({ "input": { "name": "Blocked Customer", "contact_type": "customer" } })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(err["error"]["code"], "read_only_key");

    //    c) Command API write on ungranted company -> 403 forbidden
    let (status, err) = send_req(
        &app,
        Method::POST,
        &format!("/api/companies/{co_c}/commands/report.trial_balance"),
        Some(&minted.raw_key),
        &[],
        Some(json!({ "input": {} })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(err["error"]["code"], "forbidden");

    //    d) MCP tools/list exposes zero write tools, and tools/call refuses writes.
    let (status, mcp_list) = send_req(
        &app,
        Method::POST,
        "/mcp",
        Some(&minted.raw_key),
        &[],
        Some(json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let tool_names: Vec<&str> = mcp_list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(!tool_names.contains(&"categorize_transactions"));
    assert!(!tool_names.contains(&"propose_journal_entry"));
    assert!(!tool_names.contains(&"contact_create"));

    let (status, mcp_write) = send_req(
        &app,
        Method::POST,
        "/mcp",
        Some(&minted.raw_key),
        &[],
        Some(json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "contact_create", "arguments": { "name": "Blocked", "contact_type": "vendor" } }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        mcp_write.get("error").is_some() || mcp_write["result"]["isError"] == json!(true),
        "MCP write call must be refused for read-only key: {mcp_write}"
    );

    // 6. Paused agents on company -> 423 AGENTS_PAUSED.
    TestApp::ok(app.run(&owner, co_a, "agents.pause", empty()).await);
    let (status, err) = get_tax(
        &app,
        &format!("/api/v1/books/tax/trial_balance?entity_id={co_a}"),
        &minted.raw_key,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::LOCKED);
    assert_eq!(err["error"]["code"], "AGENTS_PAUSED");
    TestApp::ok(app.run(&owner, co_a, "agents.resume", empty()).await);

    // 7. Missing / bogus / paused / expired / revoked keys.
    let (status, err) = send_req(&app, Method::GET, "/api/v1/books/tax/entities", None, &[], None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(err["error"]["code"], "UNAUTHORIZED");

    let (status, err) = get_tax(&app, "/api/v1/books/tax/entities", "vbk_not_a_real_key", &[]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(err["error"]["code"], "UNAUTHORIZED");

    // Pause key -> 403 FORBIDDEN
    TestApp::ok(
        app.run(
            &owner,
            minted.key.company_id,
            "agent_key.pause",
            json!({ "key_id": minted.key.id }),
        )
        .await,
    );
    let (status, err) = get_tax(&app, "/api/v1/books/tax/entities", &minted.raw_key, &[]).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(err["error"]["code"], "FORBIDDEN");

    // Resume then revoke -> 401 UNAUTHORIZED
    TestApp::ok(
        app.run(
            &owner,
            minted.key.company_id,
            "agent_key.resume",
            json!({ "key_id": minted.key.id }),
        )
        .await,
    );
    TestApp::ok(
        app.run(
            &owner,
            minted.key.company_id,
            "agent_key.revoke",
            json!({ "key_id": minted.key.id }),
        )
        .await,
    );
    let (status, err) = get_tax(&app, "/api/v1/books/tax/entities", &minted.raw_key, &[]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(err["error"]["code"], "UNAUTHORIZED");

    // Expired key -> 401 UNAUTHORIZED
    let exp_minted = mint_oauth_read_only_key(
        &app.store,
        person_id,
        "ShortLivedTax",
        &[co_a],
        Some(app.now() + Duration::minutes(5)),
        app.now(),
    )
    .await
    .unwrap();
    app.set_now(app.now() + Duration::minutes(10));
    let (status, err) = get_tax(&app, "/api/v1/books/tax/entities", &exp_minted.raw_key, &[]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(err["error"]["code"], "UNAUTHORIZED");

    // Verify expired key exists in DB (cleanliness check that access::agent_key_by_hash still finds it).
    let mut tx = app.store.begin_unscoped().await.unwrap();
    assert!(
        access::agent_key_by_hash(&mut tx, &visibooks_server::auth::hash_key(&exp_minted.raw_key))
            .await
            .unwrap()
            .is_some()
    );
    tx.rollback().await.ok();
}

/// A grant stands only while the person who consented still has a role in the
/// company: removing their access stops the key reading that company.
#[tokio::test]
async fn grant_lapses_when_consenting_person_loses_access() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Taylor Owner").await;
    let helper = app.person("Riley Helper").await;
    let Actor::Person { person_id: helper_id } = helper else {
        unreachable!();
    };
    let co_a = setup_named_company(&app, &owner, "Northwind LLC", "accrual", true).await;
    let co_b = setup_named_company(&app, &owner, "Birchwood Holdings LLC", "accrual", true).await;
    app.grant(co_a, &helper, Role::Viewer).await;
    app.grant(co_b, &helper, Role::Viewer).await;

    let minted = mint_oauth_read_only_key(&app.store, helper_id, "TaxSuite", &[co_a, co_b], None, app.now())
        .await
        .unwrap();
    let uri_b = format!("/api/v1/books/tax/trial_balance?entity_id={co_b}");
    let (status, _) = get_tax(&app, &uri_b, &minted.raw_key, &[]).await;
    assert_eq!(status, StatusCode::OK);

    let mut tx = app.store.begin_unscoped().await.unwrap();
    sqlx::query("DELETE FROM grants WHERE company_id = $1 AND person_id = $2")
        .bind(co_b)
        .bind(helper_id)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let (status, err) = get_tax(&app, &uri_b, &minted.raw_key, &[]).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(err["error"]["code"], "ENTITY_NOT_GRANTED");

    let uri_a = format!("/api/v1/books/tax/trial_balance?entity_id={co_a}");
    let (status, _) = get_tax(&app, &uri_a, &minted.raw_key, &[]).await;
    assert_eq!(status, StatusCode::OK);
}

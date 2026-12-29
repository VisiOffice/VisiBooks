//! Integration tests for Stripe Connect payout settlement (issue #59),
//! porting `spec/services/books/stripe/payout_reconcile_spec.rb` and testing
//! tie-breaking, multi-payment splits, late-known ACH fees, closed/missing
//! periods, skip recording, post-import pipeline integration, and unlink/reversal
//! release.
//!
//! All test company, customer, and payout names are invented. Uses
//! `FakeStripePayouts` in memory (zero network calls).

mod common;

use std::collections::HashMap;
use std::sync::Arc;

use chrono::{NaiveDate, TimeZone, Utc};
use common::{TestApp, empty};
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::invariants::CHECK_CLEARING_COMES_BACK_TO_ZERO;
use visibooks_domain::stripe_payout::{STRIPE_CONNECT_SOURCE, StripeBalanceTransaction, StripePayout};
use visibooks_server::Actor;
use visibooks_server::stripe_payouts::FakeStripePayouts;
use visibooks_store::bank_transactions::{self, NewImportedTransaction};
use visibooks_store::clearing as store_clearing;

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).unwrap()
}

fn bt(kind: &str, amount: i64, fee: i64, intent: Option<&str>) -> StripeBalanceTransaction {
    StripeBalanceTransaction {
        id: format!("txn_{kind}_{amount}_{}", intent.unwrap_or("none")),
        kind: kind.to_owned(),
        amount_cents: Cents(amount),
        fee_cents: Cents(fee),
        net_cents: Cents(amount - fee),
        payment_intent_id: intent.map(str::to_owned),
    }
}

fn payout_with_txns(
    id: &str,
    amount: i64,
    arrival: NaiveDate,
    mut parts: Vec<StripeBalanceTransaction>,
) -> (StripePayout, Vec<StripeBalanceTransaction>) {
    let mut txns = vec![StripeBalanceTransaction {
        id: format!("txn_payout_{id}"),
        kind: "payout".to_owned(),
        amount_cents: Cents(-amount),
        fee_cents: Cents::ZERO,
        net_cents: Cents(-amount),
        payment_intent_id: None,
    }];
    txns.append(&mut parts);
    (
        StripePayout {
            id: id.to_owned(),
            amount_cents: Cents(amount),
            arrival_date: arrival,
            currency: "usd".to_owned(),
        },
        txns,
    )
}

struct StripeFixture {
    company_id: Uuid,
    bank_id: Uuid,
    clearing_id: Uuid,
    fees_id: Uuid,
    connection_id: Uuid,
    feed_id: Uuid,
    customer_a: Uuid,
    customer_b: Uuid,
    fake: Arc<FakeStripePayouts>,
    acct: String,
}

async fn setup_fixture(app: &mut TestApp, owner: &Actor) -> StripeFixture {
    let fake = Arc::new(FakeStripePayouts::new());
    app.state.stripe_payouts = fake.clone();

    let company_id = app.company(owner).await;
    app.open_books(owner, company_id, "2026-01-01").await;

    let bank = TestApp::ok(
        app.run(
            owner,
            company_id,
            "account.create",
            json!({ "number": "1010", "name": "Operating Checking", "account_type": "asset", "sub_type": "bank" }),
        )
        .await,
    );
    let bank_id = Uuid::parse_str(bank["account"]["id"].as_str().unwrap()).unwrap();

    let clearing = TestApp::ok(
        app.run(
            owner,
            company_id,
            "account.create",
            json!({ "number": "1150", "name": "Payment Clearing", "account_type": "asset", "sub_type": "other_asset" }),
        )
        .await,
    );
    let clearing_id = Uuid::parse_str(clearing["account"]["id"].as_str().unwrap()).unwrap();

    let ar = TestApp::ok(
        app.run(
            owner,
            company_id,
            "account.create",
            json!({ "number": "1200", "name": "Accounts Receivable", "account_type": "asset", "sub_type": "accounts_receivable" }),
        )
        .await,
    );
    let ar_id = Uuid::parse_str(ar["account"]["id"].as_str().unwrap()).unwrap();

    let rev = TestApp::ok(
        app.run(
            owner,
            company_id,
            "account.create",
            json!({ "number": "4000", "name": "Service Revenue", "account_type": "revenue", "sub_type": "income" }),
        )
        .await,
    );
    let rev_id = Uuid::parse_str(rev["account"]["id"].as_str().unwrap()).unwrap();

    let fees = TestApp::ok(
        app.run(
            owner,
            company_id,
            "account.create",
            json!({ "number": "6100", "name": "Payment Processing Fees", "account_type": "expense", "sub_type": "other_expense" }),
        )
        .await,
    );
    let fees_id = Uuid::parse_str(fees["account"]["id"].as_str().unwrap()).unwrap();

    TestApp::ok(
        app.run(
            owner,
            company_id,
            "settings.update",
            json!({
                "ar_account_id": ar_id,
                "default_revenue_account_id": rev_id,
                "payment_clearing_account_id": clearing_id,
            }),
        )
        .await,
    );

    let customer_a = Uuid::parse_str(
        TestApp::ok(
            app.run(
                owner,
                company_id,
                "contact.create",
                json!({ "name": "Northstar Fabrication", "contact_type": "customer" }),
            )
            .await,
        )["contact"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();

    let customer_b = Uuid::parse_str(
        TestApp::ok(
            app.run(
                owner,
                company_id,
                "contact.create",
                json!({ "name": "Harbor Supply Co", "contact_type": "customer" }),
            )
            .await,
        )["contact"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();

    let conn = TestApp::ok(
        app.run(
            owner,
            company_id,
            "connection.create",
            json!({ "provider": "csv", "account_ids": [bank_id] }),
        )
        .await,
    );
    let connection_id = Uuid::parse_str(conn["connection"]["id"].as_str().unwrap()).unwrap();
    let feed_id = Uuid::parse_str(conn["connection"]["feed_accounts"][0]["id"].as_str().unwrap()).unwrap();

    // Payouts are read only from the company's own connected account. Account
    // ids are unique across companies, so each fixture gets its own.
    let acct = format!("acct_test_{}", company_id.simple());
    let mut tx = app.store.begin(company_id).await.unwrap();
    visibooks_store::stripe_connect::set_account_id(&mut tx, company_id, &acct, app.now())
        .await
        .unwrap();
    tx.commit().await.unwrap();

    StripeFixture {
        company_id,
        bank_id,
        clearing_id,
        fees_id,
        connection_id,
        feed_id,
        customer_a,
        customer_b,
        fake,
        acct,
    }
}

/// Creates a posted invoice and a confirmed Stripe Connect clearing payment
/// applied to it (posting Dr Clearing net / Dr Fee [if booked_fee > 0] / Cr AR).
#[allow(clippy::too_many_arguments)]
async fn stripe_payment(
    app: &TestApp,
    owner: &Actor,
    fx: &StripeFixture,
    contact_id: Uuid,
    amount_cents: i64,
    intent: &str,
    booked_fee: i64,
    on: &str,
) -> Uuid {
    let inv = TestApp::ok(
        app.run(
            owner,
            fx.company_id,
            "invoice.create",
            json!({
                "contact_id": contact_id,
                "issue_date": "2026-10-01",
                "due_date": "2026-10-31",
                "lines": [{
                    "description": "Monthly service",
                    "quantity": "1",
                    "unit_price_cents": amount_cents,
                }]
            }),
        )
        .await,
    );
    let inv_id = Uuid::parse_str(inv["invoice"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.confirm(owner, fx.company_id, "invoice.post", json!({ "id": inv_id }))
            .await,
    );

    let mut rec_input = json!({
        "contact_id": contact_id,
        "received_at": on,
        "amount_cents": amount_cents,
        "method": "ach",
        "status": "confirmed",
        "receipt_mode": "clearing",
        "processor": STRIPE_CONNECT_SOURCE,
        "processor_id": format!("cs_{intent}"),
        "external_source": STRIPE_CONNECT_SOURCE,
        "external_id": intent,
    });
    if booked_fee > 0 {
        rec_input["gross_amount_cents"] = json!(amount_cents);
        rec_input["fee_cents"] = json!(booked_fee);
        rec_input["fee_account_id"] = json!(fx.fees_id);
        rec_input["fee_description"] = json!("Stripe processing fee");
    }

    let pay = TestApp::ok(app.run(owner, fx.company_id, "payment.record", rec_input).await);
    let pay_id = Uuid::parse_str(pay["payment"]["id"].as_str().unwrap()).unwrap();

    TestApp::ok(
        app.run(
            owner,
            fx.company_id,
            "payment.apply",
            json!({
                "payment_id": pay_id,
                "applications": [{ "invoice_id": inv_id, "amount_cents": amount_cents }],
            }),
        )
        .await,
    );

    pay_id
}

async fn seed_deposit(
    app: &TestApp,
    fx: &StripeFixture,
    external_id: &str,
    amount_cents: i64,
    posted_on: NaiveDate,
    description: &str,
) -> Uuid {
    let mut tx = app.store.begin(fx.company_id).await.unwrap();
    let outcome = bank_transactions::insert_imported(
        &mut tx,
        fx.company_id,
        &NewImportedTransaction {
            connection_id: fx.connection_id,
            feed_account_id: fx.feed_id,
            external_id,
            posted_on,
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

/// Returns `{ account_id => (total_debits, total_credits) }` for the journal
/// entry attached to `txn_id` (matching `lines(row)` in `payout_reconcile_spec.rb`).
async fn entry_lines_by_account(
    app: &TestApp,
    owner: &Actor,
    company_id: Uuid,
    txn_id: Uuid,
) -> HashMap<Uuid, (i64, i64)> {
    let detail = TestApp::ok(
        app.run(owner, company_id, "bank_transaction.get", json!({ "id": txn_id }))
            .await,
    );
    let je_id = detail["transaction"]["journal_entry_id"]
        .as_str()
        .expect("transaction should have journal_entry_id");
    let je = TestApp::ok(app.run(owner, company_id, "journal.get", json!({ "id": je_id })).await);
    let mut map: HashMap<Uuid, (i64, i64)> = HashMap::new();
    for line in je["journal_entry"]["lines"].as_array().unwrap() {
        let acct = Uuid::parse_str(line["account_id"].as_str().unwrap()).unwrap();
        let amount = line["amount"].as_i64().unwrap();
        let entry = map.entry(acct).or_insert((0, 0));
        match line["side"].as_str().unwrap() {
            "debit" => entry.0 += amount,
            "credit" => entry.1 += amount,
            other => panic!("unexpected side {other}"),
        }
    }
    map
}

async fn settlements_for_txn(app: &TestApp, company_id: Uuid, txn_id: Uuid) -> Vec<store_clearing::ClearingSettlement> {
    let mut tx = app.store.begin(company_id).await.unwrap();
    let rows = store_clearing::list_for_transaction(&mut tx, txn_id).await.unwrap();
    tx.rollback().await.unwrap();
    rows
}

// ── Ported from spec/services/books/stripe/payout_reconcile_spec.rb ───────────

#[tokio::test]
async fn settles_each_payout_from_stripes_own_breakdown_fees_and_all() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    app.set_now(Utc.with_ymd_and_hms(2026, 10, 10, 12, 0, 0).unwrap());
    let owner = app.person("Owner").await;
    let fx = setup_fixture(&mut app, &owner).await;

    let pay_a = stripe_payment(&app, &owner, &fx, fx.customer_a, 474_100, "pi_alpha", 0, "2026-10-07").await;
    let pay_b = stripe_payment(&app, &owner, &fx, fx.customer_b, 495_600, "pi_beta", 0, "2026-10-08").await;

    let row_a = seed_deposit(
        &app,
        &fx,
        "dep-alpha",
        473_450,
        d(2026, 10, 7),
        "ORIG CO NAME:STRIPE ORIG ID:1800948598 DESC DATE: CO ENTRY DESCR:TRANSFER",
    )
    .await;
    let row_b = seed_deposit(
        &app,
        &fx,
        "dep-beta",
        495_100,
        d(2026, 10, 8),
        "ORIG CO NAME:STRIPE ORIG ID:1800948598 DESC DATE: CO ENTRY DESCR:TRANSFER",
    )
    .await;

    let (po_a, txns_a) = payout_with_txns(
        "po_alpha",
        473_450,
        d(2026, 10, 7),
        vec![
            bt("payment", 474_100, 500, Some("pi_alpha")),
            bt("stripe_fee", -150, 0, None),
        ],
    );
    let (po_b, txns_b) = payout_with_txns(
        "po_beta",
        495_100,
        d(2026, 10, 8),
        vec![bt("payment", 495_600, 500, Some("pi_beta"))],
    );
    fx.fake.add_payout(&fx.acct, po_a, txns_a);
    fx.fake.add_payout(&fx.acct, po_b, txns_b);

    let res = TestApp::ok(app.run(&owner, fx.company_id, "automation.run", empty()).await);
    assert_eq!(res["stripe_payout_matched"], 2);
    assert_eq!(res["pending_count"], 0);
    assert_eq!(res["failures"], json!([]));

    // Clearing held the gross (the ACH fee wasn't known when it was booked); the fee comes out now.
    let lines_a = entry_lines_by_account(&app, &owner, fx.company_id, row_a).await;
    assert_eq!(
        lines_a,
        HashMap::from([
            (fx.bank_id, (473_450, 0)),
            (fx.clearing_id, (0, 474_100)),
            (fx.fees_id, (650, 0)),
        ])
    );

    let lines_b = entry_lines_by_account(&app, &owner, fx.company_id, row_b).await;
    assert_eq!(
        lines_b,
        HashMap::from([
            (fx.bank_id, (495_100, 0)),
            (fx.clearing_id, (0, 495_600)),
            (fx.fees_id, (500, 0)),
        ])
    );

    let settlements_a = settlements_for_txn(&app, fx.company_id, row_a).await;
    assert_eq!(settlements_a.len(), 1);
    assert_eq!(settlements_a[0].payment_id, Some(pay_a));
    assert_eq!(settlements_a[0].amount_cents, Cents(474_100));

    let settlements_b = settlements_for_txn(&app, fx.company_id, row_b).await;
    assert_eq!(settlements_b.len(), 1);
    assert_eq!(settlements_b[0].payment_id, Some(pay_b));
    assert_eq!(settlements_b[0].amount_cents, Cents(495_600));

    // Verify posting lineage is attributed to Actor::System with rule_type = "stripe_payout".
    let detail_a = TestApp::ok(
        app.run(&owner, fx.company_id, "bank_transaction.get", json!({ "id": row_a }))
            .await,
    );
    assert_eq!(detail_a["transaction"]["status"], "categorized");
    assert_eq!(detail_a["postings"][0]["created_by_kind"], "system");
    assert_eq!(detail_a["postings"][0]["rule_type"], "stripe_payout");

    // Clearing balance is back to zero -> invariant passes.
    let inv = TestApp::ok(app.run(&owner, fx.company_id, "ledger.check_invariants", empty()).await);
    let passed: Vec<&str> = inv["passed"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(passed.contains(&CHECK_CLEARING_COMES_BACK_TO_ZERO));
}

#[tokio::test]
async fn books_only_stripes_own_charge_when_payment_fee_is_already_booked() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    app.set_now(Utc.with_ymd_and_hms(2026, 10, 10, 12, 0, 0).unwrap());
    let owner = app.person("Owner").await;
    let fx = setup_fixture(&mut app, &owner).await;

    stripe_payment(&app, &owner, &fx, fx.customer_a, 474_100, "pi_alpha", 500, "2026-10-07").await;
    let row = seed_deposit(
        &app,
        &fx,
        "dep-alpha",
        473_450,
        d(2026, 10, 7),
        "ORIG CO NAME:STRIPE TRANSFER",
    )
    .await;
    let (po, txns) = payout_with_txns(
        "po_alpha",
        473_450,
        d(2026, 10, 7),
        vec![
            bt("payment", 474_100, 500, Some("pi_alpha")),
            bt("stripe_fee", -150, 0, None),
        ],
    );
    fx.fake.add_payout(&fx.acct, po, txns);

    let res = TestApp::ok(app.run(&owner, fx.company_id, "automation.run", empty()).await);
    assert_eq!(res["stripe_payout_matched"], 1);
    assert_eq!(res["failures"], json!([]));

    let lines = entry_lines_by_account(&app, &owner, fx.company_id, row).await;
    assert_eq!(
        lines,
        HashMap::from([
            (fx.bank_id, (473_450, 0)),
            (fx.clearing_id, (0, 473_600)),
            (fx.fees_id, (150, 0)),
        ])
    );

    let settlements = settlements_for_txn(&app, fx.company_id, row).await;
    assert_eq!(settlements.len(), 1);
    assert_eq!(settlements[0].amount_cents, Cents(473_600));
}

#[tokio::test]
async fn leaves_payout_with_unknown_payment_for_a_person_and_records_skip_reason() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    app.set_now(Utc.with_ymd_and_hms(2026, 10, 10, 12, 0, 0).unwrap());
    let owner = app.person("Owner").await;
    let fx = setup_fixture(&mut app, &owner).await;

    let row = seed_deposit(
        &app,
        &fx,
        "dep-unknown",
        473_450,
        d(2026, 10, 7),
        "ORIG CO NAME:STRIPE TRANSFER",
    )
    .await;
    let (po, txns) = payout_with_txns(
        "po_unknown",
        473_450,
        d(2026, 10, 7),
        vec![
            bt("payment", 474_100, 500, Some("pi_someone_else")),
            bt("stripe_fee", -150, 0, None),
        ],
    );
    fx.fake.add_payout(&fx.acct, po, txns);

    let res = TestApp::ok(app.run(&owner, fx.company_id, "automation.run", empty()).await);
    assert_eq!(res["stripe_payout_matched"], 0);
    let failures = res["failures"].as_array().unwrap();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0]["step"], "stripe_payout_settle");
    assert_eq!(failures[0]["transaction_id"], row.to_string());
    assert_eq!(failures[0]["code"], "unknown_stripe_payment");
    assert!(failures[0]["error"].as_str().unwrap().contains("don't know"));

    let detail = TestApp::ok(
        app.run(&owner, fx.company_id, "bank_transaction.get", json!({ "id": row }))
            .await,
    );
    assert_eq!(detail["transaction"]["status"], "pending");
    assert!(settlements_for_txn(&app, fx.company_id, row).await.is_empty());

    // Skip is also durably recorded on the `stripe_payout.reconciled` event.
    let events = TestApp::ok(app.run(&owner, fx.company_id, "event.list", empty()).await);
    let rec = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "stripe_payout.reconciled")
        .expect("stripe_payout.reconciled event emitted");
    assert_eq!(rec["payload"]["skipped_count"], 1);
    assert_eq!(rec["payload"]["skipped"][0]["code"], "unknown_stripe_payment");
    assert_eq!(rec["payload"]["skipped"][0]["payout_id"], "po_unknown");
}

#[tokio::test]
async fn does_nothing_for_company_without_stripe_connect_configured() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    app.set_now(Utc.with_ymd_and_hms(2026, 10, 10, 12, 0, 0).unwrap());
    let owner = app.person("Owner").await;
    let fx = setup_fixture(&mut app, &owner).await;
    // The company has no connected account of its own (and there is no
    // server-wide fallback), so payout settlement is skipped quietly.
    let mut tx = app.store.begin(fx.company_id).await.unwrap();
    visibooks_store::stripe_connect::clear_connection(&mut tx, fx.company_id, app.now())
        .await
        .unwrap();
    tx.commit().await.unwrap();

    seed_deposit(
        &app,
        &fx,
        "dep-no-stripe",
        473_450,
        d(2026, 10, 7),
        "ORIG CO NAME:STRIPE TRANSFER",
    )
    .await;

    let res = TestApp::ok(app.run(&owner, fx.company_id, "automation.run", empty()).await);
    assert_eq!(res["stripe_payout_matched"], 0);
    assert_eq!(res["failures"], json!([]));
    assert_eq!(fx.fake.list_payouts_calls(), 0);
}

// ── Additional coverage: multi-payment splits, tie-breaker, windows, errors ──

#[tokio::test]
async fn settles_multi_payment_payout_with_mixed_booked_and_unbooked_fees_and_fx_fee() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    app.set_now(Utc.with_ymd_and_hms(2026, 10, 12, 12, 0, 0).unwrap());
    let owner = app.person("Owner").await;
    let fx = setup_fixture(&mut app, &owner).await;

    // Payment 1: ACH, fee unknown at payment time -> clearing holds gross 100_000.
    let pay_1 = stripe_payment(&app, &owner, &fx, fx.customer_a, 100_000, "pi_m1", 0, "2026-10-05").await;
    // Payment 2: Card, fee 600 already booked -> clearing holds net 199_400.
    let pay_2 = stripe_payment(&app, &owner, &fx, fx.customer_b, 200_000, "pi_m2", 600, "2026-10-06").await;

    // Payout = (100_000 - 500) + (200_000 - 600) - 250 fx fee = 298_650.
    let row = seed_deposit(
        &app,
        &fx,
        "dep-multi",
        298_650,
        d(2026, 10, 8),
        "ACH CREDIT 99182736", // intentionally no "stripe" in description!
    )
    .await;

    let (po, txns) = payout_with_txns(
        "po_multi",
        298_650,
        d(2026, 10, 7),
        vec![
            bt("charge", 100_000, 500, Some("pi_m1")),
            bt("payment", 200_000, 600, Some("pi_m2")),
            bt("stripe_fx_fee", -250, 0, None),
        ],
    );
    fx.fake.add_payout(&fx.acct, po, txns);

    let res = TestApp::ok(app.run(&owner, fx.company_id, "automation.run", empty()).await);
    assert_eq!(res["stripe_payout_matched"], 1);
    assert_eq!(res["failures"], json!([]));

    // Clearing credits: 100_000 + 199_400 = 299_400 (two separate clearing lines).
    // Fees debit: 500 (unbooked ACH fee) + 250 (stripe_fx_fee) = 750.
    let lines = entry_lines_by_account(&app, &owner, fx.company_id, row).await;
    assert_eq!(
        lines,
        HashMap::from([
            (fx.bank_id, (298_650, 0)),
            (fx.clearing_id, (0, 299_400)),
            (fx.fees_id, (750, 0)),
        ])
    );

    let detail = TestApp::ok(
        app.run(&owner, fx.company_id, "bank_transaction.get", json!({ "id": row }))
            .await,
    );
    let je_id = detail["transaction"]["journal_entry_id"].as_str().unwrap();
    let je = TestApp::ok(
        app.run(&owner, fx.company_id, "journal.get", json!({ "id": je_id }))
            .await,
    );
    // 1 bank line + 2 per-payment clearing lines + 1 fee line = 4 lines.
    assert_eq!(je["journal_entry"]["lines"].as_array().unwrap().len(), 4);
    assert_eq!(je["journal_entry"]["memo"], "Stripe payout po_multi (2 payments)");
    // Multiple distinct contacts -> no single contact attached to the entry.
    assert_eq!(je["journal_entry"]["contact_id"], Value::Null);

    let settlements = settlements_for_txn(&app, fx.company_id, row).await;
    assert_eq!(settlements.len(), 2);
    let settled_map: HashMap<Uuid, Cents> = settlements
        .iter()
        .map(|s| (s.payment_id.unwrap(), s.amount_cents))
        .collect();
    assert_eq!(settled_map.get(&pay_1), Some(&Cents(100_000)));
    assert_eq!(settled_map.get(&pay_2), Some(&Cents(199_400)));
}

#[tokio::test]
async fn single_payment_with_booked_fee_and_no_extra_fees_posts_single_line_without_fee_account() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    app.set_now(Utc.with_ymd_and_hms(2026, 10, 10, 12, 0, 0).unwrap());
    let owner = app.person("Owner").await;
    let fx = setup_fixture(&mut app, &owner).await;

    // Deactivate the default "%processing fee%" account first, and record the
    // payment's already-booked fee on a differently named expense account so no
    // processing-fee account is resolvable at settlement time.
    TestApp::ok(
        app.run(&owner, fx.company_id, "account.deactivate", json!({ "id": fx.fees_id }))
            .await,
    );
    let other_fee_id = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                fx.company_id,
                "account.create",
                json!({ "number": "6199", "name": "Gateway Charges", "account_type": "expense" }),
            )
            .await,
        )["account"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let inv = TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "invoice.create",
            json!({
                "contact_id": fx.customer_a,
                "issue_date": "2026-10-01",
                "due_date": "2026-10-31",
                "lines": [{ "description": "Service", "quantity": "1", "unit_price_cents": 50_000 }]
            }),
        )
        .await,
    );
    let inv_id = Uuid::parse_str(inv["invoice"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.confirm(&owner, fx.company_id, "invoice.post", json!({ "id": inv_id }))
            .await,
    );
    let pay = TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "payment.record",
            json!({
                "contact_id": fx.customer_a,
                "received_at": "2026-10-07",
                "amount_cents": 50_000,
                "gross_amount_cents": 50_000,
                "fee_cents": 500,
                "fee_account_id": other_fee_id,
                "method": "card",
                "status": "confirmed",
                "receipt_mode": "clearing",
                "external_source": STRIPE_CONNECT_SOURCE,
                "external_id": "pi_clean",
            }),
        )
        .await,
    );
    let pay_id = Uuid::parse_str(pay["payment"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "payment.apply",
            json!({ "payment_id": pay_id, "applications": [{ "invoice_id": inv_id, "amount_cents": 50_000 }] }),
        )
        .await,
    );

    let row = seed_deposit(&app, &fx, "dep-clean", 49_500, d(2026, 10, 7), "ACH DEPOSIT").await;
    let (po, txns) = payout_with_txns(
        "po_clean",
        49_500,
        d(2026, 10, 7),
        vec![bt("payment", 50_000, 500, Some("pi_clean"))],
    );
    fx.fake.add_payout(&fx.acct, po, txns);

    let res = TestApp::ok(app.run(&owner, fx.company_id, "automation.run", empty()).await);
    assert_eq!(res["stripe_payout_matched"], 1);
    assert_eq!(res["failures"], json!([]));

    let lines = entry_lines_by_account(&app, &owner, fx.company_id, row).await;
    assert_eq!(
        lines,
        HashMap::from([(fx.bank_id, (49_500, 0)), (fx.clearing_id, (0, 49_500))])
    );
}

#[tokio::test]
async fn stripe_description_breaks_tie_between_competing_deposits_and_ambiguous_skips() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    app.set_now(Utc.with_ymd_and_hms(2026, 10, 12, 12, 0, 0).unwrap());
    let owner = app.person("Owner").await;
    let fx = setup_fixture(&mut app, &owner).await;

    stripe_payment(&app, &owner, &fx, fx.customer_a, 100_500, "pi_tie", 0, "2026-10-07").await;

    // Two deposits of identical amount within ±5 days of po_tie:
    // the earlier one does NOT mention Stripe; the later one DOES.
    let wire_row = seed_deposit(&app, &fx, "dep-wire", 100_000, d(2026, 10, 6), "WIRE DEPOSIT").await;
    let stripe_row = seed_deposit(
        &app,
        &fx,
        "dep-stripe",
        100_000,
        d(2026, 10, 8),
        "ORIG CO NAME:STRIPE TRANSFER",
    )
    .await;

    let (po, txns) = payout_with_txns(
        "po_tie",
        100_000,
        d(2026, 10, 7),
        vec![bt("payment", 100_500, 500, Some("pi_tie"))],
    );
    fx.fake.add_payout(&fx.acct, po, txns);

    let res = TestApp::ok(app.run(&owner, fx.company_id, "automation.run", empty()).await);
    assert_eq!(res["stripe_payout_matched"], 1);

    let stripe_detail = TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "bank_transaction.get",
            json!({ "id": stripe_row }),
        )
        .await,
    );
    assert_eq!(stripe_detail["transaction"]["status"], "categorized");

    let wire_detail = TestApp::ok(
        app.run(&owner, fx.company_id, "bank_transaction.get", json!({ "id": wire_row }))
            .await,
    );
    assert_eq!(wire_detail["transaction"]["status"], "pending");
    let failures = res["failures"].as_array().unwrap();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0]["transaction_id"], wire_row.to_string());
    assert_eq!(failures[0]["code"], "ambiguous_deposit_match");
}

#[tokio::test]
async fn skips_refund_dispute_adjustment_date_outside_window_and_multiple_payouts() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    app.set_now(Utc.with_ymd_and_hms(2026, 10, 25, 12, 0, 0).unwrap());
    let owner = app.person("Owner").await;
    let fx = setup_fixture(&mut app, &owner).await;

    stripe_payment(&app, &owner, &fx, fx.customer_a, 80_000, "pi_ref", 0, "2026-10-02").await;

    // Row 1: matches payout containing a refund -> unsupported_balance_transaction_type.
    let row_refund = seed_deposit(&app, &fx, "dep-ref", 75_000, d(2026, 10, 2), "STRIPE").await;
    let (po_ref, txns_ref) = payout_with_txns(
        "po_ref",
        75_000,
        d(2026, 10, 2),
        vec![bt("payment", 80_000, 0, Some("pi_ref")), bt("refund", -5_000, 0, None)],
    );
    fx.fake.add_payout(&fx.acct, po_ref, txns_ref);

    // Row 2: payout is 6 days later -> outside ±5 day window -> no_matching_payout.
    let row_far = seed_deposit(&app, &fx, "dep-far", 33_000, d(2026, 10, 10), "STRIPE").await;
    let (po_far, txns_far) = payout_with_txns("po_far", 33_000, d(2026, 10, 16), vec![]);
    fx.fake.add_payout(&fx.acct, po_far, txns_far);

    // Row 3: two payouts of same amount within ±5 days -> multiple_matching_payouts.
    let row_dup = seed_deposit(&app, &fx, "dep-dup", 44_000, d(2026, 10, 10), "STRIPE").await;
    let (po_dup1, txns_dup1) = payout_with_txns("po_dup1", 44_000, d(2026, 10, 9), vec![]);
    let (po_dup2, txns_dup2) = payout_with_txns("po_dup2", 44_000, d(2026, 10, 11), vec![]);
    fx.fake.add_payout(&fx.acct, po_dup1, txns_dup1);
    fx.fake.add_payout(&fx.acct, po_dup2, txns_dup2);

    let res = TestApp::ok(app.run(&owner, fx.company_id, "automation.run", empty()).await);
    assert_eq!(res["stripe_payout_matched"], 0);
    assert_eq!(res["pending_count"], 3);

    let by_txn: HashMap<String, String> = res["failures"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            (
                f["transaction_id"].as_str().unwrap().to_owned(),
                f["code"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        by_txn.get(&row_refund.to_string()).map(String::as_str),
        Some("unsupported_balance_transaction_type")
    );
    assert_eq!(
        by_txn.get(&row_far.to_string()).map(String::as_str),
        Some("no_matching_payout")
    );
    assert_eq!(
        by_txn.get(&row_dup.to_string()).map(String::as_str),
        Some("multiple_matching_payouts")
    );
}

#[tokio::test]
async fn closed_period_skips_atomically_and_missing_period_is_opened_by_single_rule() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    app.set_now(Utc.with_ymd_and_hms(2026, 12, 15, 12, 0, 0).unwrap());
    let owner = app.person("Owner").await;
    let fx = setup_fixture(&mut app, &owner).await;

    // Create and close September 2026 BEFORE posting October payments so
    // clearing is zero at September close.
    let sep = TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "period.create",
            json!({ "name": "September 2026", "start_date": "2026-09-01", "end_date": "2026-09-30" }),
        )
        .await,
    );
    let sep_period_id = sep["period"]["id"].as_str().unwrap().to_owned();
    TestApp::ok(
        app.run(&owner, fx.company_id, "period.close", json!({ "id": sep_period_id }))
            .await,
    );

    // Payment 1 in open October 2026, whose bank deposit is dated in closed September 2026.
    let pay_sep = stripe_payment(&app, &owner, &fx, fx.customer_a, 100_500, "pi_sep", 0, "2026-10-01").await;
    // Payment 2 in October 2026, whose bank deposit lands in November 2026 (no period yet).
    let pay_nov = stripe_payment(&app, &owner, &fx, fx.customer_b, 200_500, "pi_nov", 0, "2026-10-28").await;

    // Confirm November period does not exist yet.
    let periods = TestApp::ok(app.run(&owner, fx.company_id, "period.list", empty()).await);
    assert!(
        !periods["periods"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["start_date"] == "2026-11-01")
    );

    let row_sep = seed_deposit(&app, &fx, "dep-sep", 100_000, d(2026, 9, 30), "STRIPE").await;
    let row_nov = seed_deposit(&app, &fx, "dep-nov", 200_000, d(2026, 11, 2), "STRIPE").await;

    let (po_sep, txns_sep) = payout_with_txns(
        "po_sep",
        100_000,
        d(2026, 9, 30),
        vec![bt("payment", 100_500, 500, Some("pi_sep"))],
    );
    let (po_nov, txns_nov) = payout_with_txns(
        "po_nov",
        200_000,
        d(2026, 11, 2),
        vec![bt("payment", 200_500, 500, Some("pi_nov"))],
    );
    fx.fake.add_payout(&fx.acct, po_sep, txns_sep);
    fx.fake.add_payout(&fx.acct, po_nov, txns_nov);

    let res = TestApp::ok(app.run(&owner, fx.company_id, "automation.run", empty()).await);
    assert_eq!(res["stripe_payout_matched"], 1);

    // Closed September row skipped with `period_locked` and rolled back atomically (no settlement!).
    let failures = res["failures"].as_array().unwrap();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0]["transaction_id"], row_sep.to_string());
    assert_eq!(failures[0]["code"], "period_locked");
    assert!(settlements_for_txn(&app, fx.company_id, row_sep).await.is_empty());
    let sep_detail = TestApp::ok(
        app.run(&owner, fx.company_id, "bank_transaction.get", json!({ "id": row_sep }))
            .await,
    );
    assert_eq!(sep_detail["transaction"]["status"], "pending");

    // Payment in closed period is still awaiting settlement (not locked out).
    let mut tx = app.store.begin(fx.company_id).await.unwrap();
    assert!(
        store_clearing::find_by_customer_payment(&mut tx, pay_sep)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        store_clearing::find_by_customer_payment(&mut tx, pay_nov)
            .await
            .unwrap()
            .is_some()
    );
    tx.rollback().await.unwrap();

    // November period was auto-created and row_nov settled cleanly.
    let periods_after = TestApp::ok(app.run(&owner, fx.company_id, "period.list", empty()).await);
    assert!(
        periods_after["periods"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["start_date"] == "2026-11-01" && p["status"] == "open")
    );
    let nov_detail = TestApp::ok(
        app.run(&owner, fx.company_id, "bank_transaction.get", json!({ "id": row_nov }))
            .await,
    );
    assert_eq!(nov_detail["transaction"]["status"], "categorized");
}

#[tokio::test]
async fn configured_processing_fee_account_wins_and_missing_fee_account_skips_without_auto_creating() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    app.set_now(Utc.with_ymd_and_hms(2026, 10, 10, 12, 0, 0).unwrap());
    let owner = app.person("Owner").await;
    let fx = setup_fixture(&mut app, &owner).await;

    // Deactivate the default "Payment Processing Fees" account so no fee account is available.
    TestApp::ok(
        app.run(&owner, fx.company_id, "account.deactivate", json!({ "id": fx.fees_id }))
            .await,
    );
    let accts_before = TestApp::ok(app.run(&owner, fx.company_id, "account.list", empty()).await)["accounts"]
        .as_array()
        .unwrap()
        .len();

    stripe_payment(
        &app,
        &owner,
        &fx,
        fx.customer_a,
        100_500,
        "pi_nofeeacct",
        0,
        "2026-10-07",
    )
    .await;
    let row = seed_deposit(&app, &fx, "dep-nofee", 100_000, d(2026, 10, 7), "STRIPE").await;
    let (po, txns) = payout_with_txns(
        "po_nofee",
        100_000,
        d(2026, 10, 7),
        vec![bt("payment", 100_500, 500, Some("pi_nofeeacct"))],
    );
    fx.fake.add_payout(&fx.acct, po, txns);

    let res = TestApp::ok(app.run(&owner, fx.company_id, "automation.run", empty()).await);
    assert_eq!(res["stripe_payout_matched"], 0);
    assert_eq!(res["failures"][0]["code"], "processing_fee_account_missing");
    assert!(settlements_for_txn(&app, fx.company_id, row).await.is_empty());

    // Verify no account was silently created.
    let accts_after = TestApp::ok(app.run(&owner, fx.company_id, "account.list", empty()).await)["accounts"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(accts_before, accts_after);

    // Now configure an explicit expense account with an arbitrary name and re-run.
    let custom_fee_id = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                fx.company_id,
                "account.create",
                json!({ "number": "6250", "name": "Merchant Gateway Charges", "account_type": "expense" }),
            )
            .await,
        )["account"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "settings.update",
            json!({ "processing_fee_account_id": custom_fee_id }),
        )
        .await,
    );

    let res2 = TestApp::ok(app.run(&owner, fx.company_id, "automation.run", empty()).await);
    assert_eq!(res2["stripe_payout_matched"], 1);
    let lines = entry_lines_by_account(&app, &owner, fx.company_id, row).await;
    assert_eq!(lines.get(&custom_fee_id), Some(&(500, 0)));
}

#[tokio::test]
async fn claimed_payout_is_not_recategorized_by_rules_and_unlink_releases_settlements() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    app.set_now(Utc.with_ymd_and_hms(2026, 10, 10, 12, 0, 0).unwrap());
    let owner = app.person("Owner").await;
    let fx = setup_fixture(&mut app, &owner).await;

    let other_income_id = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                fx.company_id,
                "account.create",
                json!({ "number": "4500", "name": "Miscellaneous Income", "account_type": "revenue" }),
            )
            .await,
        )["account"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();

    // Auto-apply rule matching EVERY deposit containing "DEPOSIT".
    TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "rule.create",
            json!({
                "name": "Catch-all deposit rule",
                "description_pattern": "DEPOSIT",
                "category_account_id": other_income_id,
                "auto_apply": true,
            }),
        )
        .await,
    );

    stripe_payment(&app, &owner, &fx, fx.customer_a, 100_500, "pi_pipe", 0, "2026-10-07").await;
    let stripe_row = seed_deposit(&app, &fx, "dep-stripe", 100_000, d(2026, 10, 7), "STRIPE DEPOSIT").await;
    let misc_row = seed_deposit(&app, &fx, "dep-misc", 25_000, d(2026, 10, 7), "MISC DEPOSIT").await;

    let (po, txns) = payout_with_txns(
        "po_pipe",
        100_000,
        d(2026, 10, 7),
        vec![bt("payment", 100_500, 500, Some("pi_pipe"))],
    );
    fx.fake.add_payout(&fx.acct, po, txns);

    let res = TestApp::ok(app.run(&owner, fx.company_id, "automation.run", empty()).await);
    assert_eq!(res["stripe_payout_matched"], 1);
    assert_eq!(res["auto_applied"], 1);
    assert_eq!(res["pending_count"], 0);

    // Stripe row was settled to clearing + fees (NOT Miscellaneous Income).
    let stripe_lines = entry_lines_by_account(&app, &owner, fx.company_id, stripe_row).await;
    assert!(stripe_lines.contains_key(&fx.clearing_id));
    assert!(!stripe_lines.contains_key(&other_income_id));

    // Misc deposit (unmatched by Stripe) still flowed to AutoApplyRules!
    let misc_lines = entry_lines_by_account(&app, &owner, fx.company_id, misc_row).await;
    assert_eq!(misc_lines.get(&other_income_id), Some(&(0, 25_000)));

    // Unlinking the settled Stripe row releases its clearing settlement so it can be re-settled.
    TestApp::ok(
        app.confirm(
            &owner,
            fx.company_id,
            "bank_transaction.unlink",
            json!({ "id": stripe_row }),
        )
        .await,
    );
    assert!(settlements_for_txn(&app, fx.company_id, stripe_row).await.is_empty());

    let res2 = TestApp::ok(app.run(&owner, fx.company_id, "automation.run", empty()).await);
    assert_eq!(res2["stripe_payout_matched"], 1);
    assert_eq!(settlements_for_txn(&app, fx.company_id, stripe_row).await.len(), 1);
}

#[tokio::test]
async fn stripe_api_error_skips_gracefully_without_blocking_later_pipeline_steps() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    app.set_now(Utc.with_ymd_and_hms(2026, 10, 10, 12, 0, 0).unwrap());
    let owner = app.person("Owner").await;
    let fx = setup_fixture(&mut app, &owner).await;

    let other_income_id = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                fx.company_id,
                "account.create",
                json!({ "number": "4510", "name": "Interest Income", "account_type": "revenue" }),
            )
            .await,
        )["account"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();

    TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "rule.create",
            json!({
                "name": "Interest rule",
                "description_pattern": "INTEREST",
                "category_account_id": other_income_id,
                "auto_apply": true,
            }),
        )
        .await,
    );

    let interest_row = seed_deposit(&app, &fx, "dep-int", 1_200, d(2026, 10, 7), "BANK INTEREST").await;
    fx.fake.fail_list_payouts("simulated 503 from Stripe");

    let res = TestApp::ok(app.run(&owner, fx.company_id, "automation.run", empty()).await);
    assert_eq!(res["stripe_payout_matched"], 0);
    assert_eq!(res["auto_applied"], 1);
    assert_eq!(res["failures"][0]["code"], "stripe_api_error");

    let detail = TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "bank_transaction.get",
            json!({ "id": interest_row }),
        )
        .await,
    );
    assert_eq!(detail["transaction"]["status"], "categorized");
}

#[tokio::test]
async fn skips_payment_not_waiting_in_clearing_or_wrong_external_source_or_amount_mismatch() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    app.set_now(Utc.with_ymd_and_hms(2026, 10, 10, 12, 0, 0).unwrap());
    let owner = app.person("Owner").await;
    let fx = setup_fixture(&mut app, &owner).await;

    // 1. Payment already settled via manual clearing.settle -> payment_not_waiting_in_clearing.
    let pay_settled = stripe_payment(&app, &owner, &fx, fx.customer_a, 50_000, "pi_settled", 0, "2026-10-03").await;
    let prior_row = seed_deposit(&app, &fx, "dep-prior", 50_000, d(2026, 10, 3), "MANUAL SETTLE").await;
    TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "clearing.settle",
            json!({
                "imported_transaction_id": prior_row,
                "payment_ids": [pay_settled],
            }),
        )
        .await,
    );

    let row_already = seed_deposit(&app, &fx, "dep-already", 49_500, d(2026, 10, 7), "STRIPE").await;
    let (po_already, txns_already) = payout_with_txns(
        "po_already",
        49_500,
        d(2026, 10, 7),
        vec![bt("payment", 50_000, 500, Some("pi_settled"))],
    );
    fx.fake.add_payout(&fx.acct, po_already, txns_already);

    // 2. Payment in clearing whose clearing amount doesn't match net OR gross -> clearing_amount_mismatch.
    stripe_payment(
        &app,
        &owner,
        &fx,
        fx.customer_b,
        60_000,
        "pi_mismatch",
        200,
        "2026-10-04",
    )
    .await;
    // Clearing holds 59_800, while Stripe reports amount=60_000, fee=500, net=59_500 (diff=300 != 0 and != 500).
    let row_mismatch = seed_deposit(&app, &fx, "dep-mismatch", 59_500, d(2026, 10, 7), "STRIPE").await;
    let (po_mismatch, txns_mismatch) = payout_with_txns(
        "po_mismatch",
        59_500,
        d(2026, 10, 7),
        vec![bt("payment", 60_000, 500, Some("pi_mismatch"))],
    );
    fx.fake.add_payout(&fx.acct, po_mismatch, txns_mismatch);

    // 3. Parts don't sum to deposit -> payout_parts_sum_mismatch.
    stripe_payment(&app, &owner, &fx, fx.customer_a, 70_500, "pi_sum", 0, "2026-10-05").await;
    let row_sum = seed_deposit(&app, &fx, "dep-sum", 70_100, d(2026, 10, 7), "STRIPE").await;
    let (po_sum, txns_sum) = payout_with_txns(
        "po_sum",
        70_100,
        d(2026, 10, 7),
        vec![bt("payment", 70_500, 500, Some("pi_sum"))], // parts sum to 70_000 != 70_100
    );
    fx.fake.add_payout(&fx.acct, po_sum, txns_sum);

    let res = TestApp::ok(app.run(&owner, fx.company_id, "automation.run", empty()).await);
    assert_eq!(res["stripe_payout_matched"], 0);
    assert_eq!(res["pending_count"], 3);

    let by_txn: HashMap<String, String> = res["failures"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            (
                f["transaction_id"].as_str().unwrap().to_owned(),
                f["code"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        by_txn.get(&row_already.to_string()).map(String::as_str),
        Some("payment_not_waiting_in_clearing")
    );
    assert_eq!(
        by_txn.get(&row_mismatch.to_string()).map(String::as_str),
        Some("clearing_amount_mismatch")
    );
    assert_eq!(
        by_txn.get(&row_sum.to_string()).map(String::as_str),
        Some("payout_parts_sum_mismatch")
    );
}

#[tokio::test]
async fn autopilot_populates_stripe_payout_matched_and_handles_two_payments_in_one_deposit() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    app.set_now(Utc.with_ymd_and_hms(2026, 10, 12, 12, 0, 0).unwrap());
    let owner = app.person("Owner").await;
    let fx = setup_fixture(&mut app, &owner).await;

    stripe_payment(&app, &owner, &fx, fx.customer_a, 120_000, "pi_ap1", 0, "2026-10-06").await;
    stripe_payment(&app, &owner, &fx, fx.customer_b, 80_000, "pi_ap2", 0, "2026-10-06").await;

    // Combined payout = (120_000 - 500) + (80_000 - 500) = 199_000.
    // Neither individual payment matches 199_000, so AutopilotPhase::ClearingSettle
    // leaves it alone and PipelineStep::StripePayoutSettle settles both payments.
    let row = seed_deposit(&app, &fx, "dep-autopilot", 199_000, d(2026, 10, 8), "STRIPE PAYOUT").await;
    let (po, txns) = payout_with_txns(
        "po_autopilot",
        199_000,
        d(2026, 10, 8),
        vec![
            bt("payment", 120_000, 500, Some("pi_ap1")),
            bt("payment", 80_000, 500, Some("pi_ap2")),
        ],
    );
    fx.fake.add_payout(&fx.acct, po, txns);

    TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "settings.update",
            json!({ "autopilot_enabled": true }),
        )
        .await,
    );
    let res = TestApp::ok(app.run(&owner, fx.company_id, "automation.autopilot", empty()).await);
    assert_eq!(res["skipped"], false);
    assert_eq!(res["clearing_settled"], 0);
    assert_eq!(res["processed"]["stripe_payout_matched"], 1);
    assert_eq!(res["pending_count"], 0);

    let lines = entry_lines_by_account(&app, &owner, fx.company_id, row).await;
    assert_eq!(
        lines,
        HashMap::from([
            (fx.bank_id, (199_000, 0)),
            (fx.clearing_id, (0, 200_000)),
            (fx.fees_id, (1_000, 0)),
        ])
    );
    assert_eq!(settlements_for_txn(&app, fx.company_id, row).await.len(), 2);
}

#[tokio::test]
async fn payout_already_settled_does_not_make_a_later_same_amount_payout_ambiguous() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    app.set_now(Utc.with_ymd_and_hms(2026, 10, 10, 12, 0, 0).unwrap());
    let owner = app.person("Owner").await;
    let fx = setup_fixture(&mut app, &owner).await;

    // First payout settles its deposit.
    stripe_payment(&app, &owner, &fx, fx.customer_a, 100_500, "pi_first", 0, "2026-10-03").await;
    let first_row = seed_deposit(&app, &fx, "dep-first", 100_000, d(2026, 10, 3), "STRIPE PAYOUT").await;
    let (po_a, txns_a) = payout_with_txns(
        "po_first",
        100_000,
        d(2026, 10, 3),
        vec![bt("payment", 100_500, 500, Some("pi_first"))],
    );
    fx.fake.add_payout(&fx.acct, po_a, txns_a);
    let res = TestApp::ok(app.run(&owner, fx.company_id, "automation.run", empty()).await);
    assert_eq!(res["stripe_payout_matched"], 1);
    assert_eq!(settlements_for_txn(&app, fx.company_id, first_row).await.len(), 1);

    // Two days later an identical-amount payout arrives. The settled one is
    // within ±5 days of the new deposit but is used, so it must not compete.
    stripe_payment(&app, &owner, &fx, fx.customer_a, 100_500, "pi_second", 0, "2026-10-05").await;
    let second_row = seed_deposit(&app, &fx, "dep-second", 100_000, d(2026, 10, 5), "STRIPE PAYOUT").await;
    let (po_b, txns_b) = payout_with_txns(
        "po_second",
        100_000,
        d(2026, 10, 5),
        vec![bt("payment", 100_500, 500, Some("pi_second"))],
    );
    fx.fake.add_payout(&fx.acct, po_b, txns_b);
    let res2 = TestApp::ok(app.run(&owner, fx.company_id, "automation.run", empty()).await);
    assert_eq!(res2["stripe_payout_matched"], 1);
    assert_eq!(settlements_for_txn(&app, fx.company_id, second_row).await.len(), 1);
}

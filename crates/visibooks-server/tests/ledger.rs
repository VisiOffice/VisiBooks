mod common;

use axum::body::Body;
use axum::http::Request;
use chrono::{NaiveDate, TimeZone, Utc};
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::commands::{CommandSpec, NO_INPUT, RiskTier};
use visibooks_domain::invariants::{
    CHECK_APPLIED_PAYMENTS_REACHED_THE_LEDGER, CHECK_BALANCE_CHECK_UNAVAILABLE, CHECK_BALANCES_VISIBLE_IN_REPORTS,
    CHECK_BANK_BALANCE_DRIFT, CHECK_BASIS_MATCHES_THE_BOOKS, CHECK_CLEARING_COMES_BACK_TO_ZERO,
    CHECK_DISCONNECTED_FEED, CHECK_DUPLICATE_TRANSACTIONS, CHECK_FEEDS_ARE_CURRENT, CHECK_FUNDED_ACCOUNTS_HAVE_FEEDS,
    CHECK_INTERCOMPANY_BALANCES_AGREE, CHECK_INVENTORY_TIES_TO_ITS_MOVEMENTS, CHECK_LEAF_ONLY_POSTING,
    CHECK_NOTHING_IS_ISSUED_FROM_AN_EMPTY_SHELF, CHECK_ONE_CURRENCY_PER_ACCOUNT, CHECK_PENDING_ROWS_CAN_POST,
    CHECK_PROVIDER_AGREES_WITH_THE_ROW, CHECK_STATEMENT_BALANCE_CHECKS, CHECK_SUBLEDGER_MATCHES_CONTROL,
    CHECK_TRIAL_BALANCE_TIES, CHECK_UNUSED_ACCOUNTS, CHECK_VENDORS_HOLD_CREDIT, CHECK_YEAR_END_CLOSE_ZEROES_PL,
    SKIP_REASON_DISABLED_FOR_COMPANY,
};
use visibooks_domain::permissions::{Permission, Role};
use visibooks_server::commands::{self, CommandError, Mode};
use visibooks_server::invariants::{
    self, CheckContext, CheckFuture, RegisteredCheck, balances_visible_in_reports, basis_matches_the_books,
    trial_balance_ties,
};
use visibooks_store::{access, accounts, reports, settings};

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).unwrap()
}

async fn set_ledger_start(app: &TestApp, company: Uuid, date: NaiveDate) {
    let mut tx = app.store.begin(company).await.unwrap();
    settings::set_ledger_start_date(&mut tx, company, Some(date), app.now())
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

async fn create_account(app: &TestApp, actor: &visibooks_server::Actor, company: Uuid, input: Value) -> Uuid {
    let v = TestApp::ok(app.run(actor, company, "account.create", input).await);
    Uuid::parse_str(v["account"]["id"].as_str().unwrap()).unwrap()
}

async fn attach_csv_feeds(app: &TestApp, actor: &visibooks_server::Actor, company: Uuid, account_ids: &[Uuid]) {
    TestApp::ok(
        app.run(
            actor,
            company,
            "connection.create",
            json!({ "provider": "csv", "account_ids": account_ids }),
        )
        .await,
    );
}

async fn post_entry(
    app: &TestApp,
    actor: &visibooks_server::Actor,
    company: Uuid,
    date: &str,
    debit_acct: Uuid,
    credit_acct: Uuid,
    amount: i64,
) -> Uuid {
    let created = TestApp::ok(
        app.run(
            actor,
            company,
            "journal.create",
            json!({
                "entry_date": date,
                "lines": [
                    { "account_id": debit_acct, "side": "debit", "amount": amount },
                    { "account_id": credit_acct, "side": "credit", "amount": amount },
                ]
            }),
        )
        .await,
    );
    let id = Uuid::parse_str(created["journal_entry"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(app.run(actor, company, "journal.post", json!({ "id": id })).await);
    id
}

async fn mcp(app: &TestApp, key: &str, body: Value) -> Value {
    let req = Request::post("/mcp")
        .header("authorization", format!("Bearer {key}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let res = visibooks_server::router(app.state.clone()).oneshot(req).await.unwrap();
    serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap()
}

fn find_failure<'a>(report: &'a Value, check: &str) -> Option<&'a Value> {
    report["failures"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["check"] == check)
}

#[tokio::test]
async fn passes_clean_ledger_reports_skipped_checks_and_uses_clock() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let co = app.company(&owner).await;
    TestApp::ok(
        app.run(&owner, co, "company.rename", json!({ "name": "Assert LLC" }))
            .await,
    );
    set_ledger_start(&app, co, d(2026, 1, 1)).await;

    let bank = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    attach_csv_feeds(&app, &owner, co, &[bank]).await;
    let cogs = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "5000", "name": "COGS", "account_type": "expense", "sub_type": "cogs" }),
    )
    .await;

    post_entry(&app, &owner, co, "2026-03-10", cogs, bank, 5_000).await;

    let t1 = Utc.with_ymd_and_hms(2026, 3, 20, 14, 30, 0).unwrap();
    app.set_now(t1);

    let events_before = TestApp::ok(app.run(&owner, co, "event.list", empty()).await)["events"]
        .as_array()
        .unwrap()
        .len();

    let r = TestApp::ok(app.run(&owner, co, "ledger.check_invariants", empty()).await);

    assert_eq!(r["entity"]["id"], co.to_string());
    assert_eq!(r["entity"]["name"], "Assert LLC");
    assert_eq!(r["ok"], true);
    assert_eq!(r["clean"], true);
    assert_eq!(r["critical_count"], 0);
    assert_eq!(r["warning_count"], 0);
    assert_eq!(r["failures"], json!([]));
    assert_eq!(r["errored"], json!([]));
    assert_eq!(
        r["passed"],
        json!([
            CHECK_TRIAL_BALANCE_TIES,
            CHECK_SUBLEDGER_MATCHES_CONTROL,
            CHECK_VENDORS_HOLD_CREDIT,
            CHECK_APPLIED_PAYMENTS_REACHED_THE_LEDGER,
            CHECK_CLEARING_COMES_BACK_TO_ZERO,
            CHECK_INVENTORY_TIES_TO_ITS_MOVEMENTS,
            CHECK_NOTHING_IS_ISSUED_FROM_AN_EMPTY_SHELF,
            CHECK_BALANCES_VISIBLE_IN_REPORTS,
            CHECK_FUNDED_ACCOUNTS_HAVE_FEEDS,
            CHECK_FEEDS_ARE_CURRENT,
            CHECK_PENDING_ROWS_CAN_POST,
            CHECK_PROVIDER_AGREES_WITH_THE_ROW,
            CHECK_BASIS_MATCHES_THE_BOOKS,
            CHECK_INTERCOMPANY_BALANCES_AGREE,
            CHECK_BANK_BALANCE_DRIFT,
            CHECK_BALANCE_CHECK_UNAVAILABLE,
            CHECK_DISCONNECTED_FEED,
            CHECK_STATEMENT_BALANCE_CHECKS,
            CHECK_LEAF_ONLY_POSTING,
            CHECK_DUPLICATE_TRANSACTIONS,
            CHECK_ONE_CURRENCY_PER_ACCOUNT,
            CHECK_YEAR_END_CLOSE_ZEROES_PL,
        ])
    );
    assert_eq!(r["meta"]["generated_at"], json!(t1));

    // Remaining catalog checks (not-yet-available + optional checks disabled for the company)
    // are explicitly reported in `skipped`.
    let skipped = r["skipped"].as_array().unwrap();
    assert_eq!(skipped.len(), 4);
    for item in skipped {
        let check = item["check"].as_str().unwrap();
        let reason = item["reason"].as_str().unwrap();
        assert!(!check.is_empty());
        assert!(!reason.is_empty());
        if check == CHECK_UNUSED_ACCOUNTS {
            assert_eq!(reason, SKIP_REASON_DISABLED_FOR_COMPANY);
            assert!(item.get("issue").is_none());
        } else {
            assert!(item["issue"].as_u64().unwrap() > 0);
        }
    }

    // Read command must not append any events.
    let events_after = TestApp::ok(app.run(&owner, co, "event.list", empty()).await)["events"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(events_before, events_after);

    // Moving the clock updates `meta.generated_at`.
    let t2 = Utc.with_ymd_and_hms(2026, 4, 1, 9, 0, 0).unwrap();
    app.set_now(t2);
    let r2 = TestApp::ok(app.run(&owner, co, "ledger.check_invariants", empty()).await);
    assert_eq!(r2["meta"]["generated_at"], json!(t2));
}

#[tokio::test]
async fn catches_inactive_account_carrying_balance() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let co = app.company(&owner).await;
    set_ledger_start(&app, co, d(2026, 1, 1)).await;

    let bank = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    attach_csv_feeds(&app, &owner, co, &[bank]).await;
    let cogs = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "5000", "name": "COGS", "account_type": "expense", "sub_type": "cogs" }),
    )
    .await;
    let dormant = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "1020", "name": "Dormant", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;

    post_entry(&app, &owner, co, "2026-03-10", cogs, bank, 7_500).await;

    // Deactivating a zero-balance account is allowed and must not trigger a failure.
    TestApp::ok(
        app.run(&owner, co, "account.deactivate", json!({ "id": dormant }))
            .await,
    );
    let before = TestApp::ok(app.run(&owner, co, "ledger.check_invariants", empty()).await);
    assert_eq!(before["ok"], true);
    assert_eq!(before["clean"], true);
    assert!(find_failure(&before, CHECK_BALANCES_VISIBLE_IN_REPORTS).is_none());

    // Simulate an inactive account with a lingering balance (e.g. from legacy import or direct write).
    {
        let mut tx = app.store.begin(co).await.unwrap();
        accounts::set_active(&mut tx, bank, false, app.now()).await.unwrap();
        tx.commit().await.unwrap();
    }

    let r = TestApp::ok(app.run(&owner, co, "ledger.check_invariants", empty()).await);
    assert_eq!(r["ok"], false);
    assert_eq!(r["clean"], false);
    assert_eq!(r["critical_count"], 1);
    assert_eq!(r["warning_count"], 0);
    assert_eq!(r["errored"], json!([]));

    let f = find_failure(&r, CHECK_BALANCES_VISIBLE_IN_REPORTS).expect("expected hidden balance failure");
    assert_eq!(f["severity"], "critical");
    assert_eq!(
        f["summary"],
        "1 inactive account(s) carry a balance and are omitted from reports"
    );
    assert_eq!(
        f["evidence"],
        json!({
            "accounts": [{ "account": "1010 Checking", "balance_minor": -7_500 }],
            "total_minor": -7_500,
        })
    );
    assert!(f["fix_hint"].as_str().unwrap().contains("Reactivate them"));

    // Reactivating the account clears the finding.
    TestApp::ok(app.run(&owner, co, "account.reactivate", json!({ "id": bank })).await);
    let after = TestApp::ok(app.run(&owner, co, "ledger.check_invariants", empty()).await);
    assert_eq!(after["ok"], true);
    assert_eq!(after["clean"], true);
    assert!(
        after["passed"]
            .as_array()
            .unwrap()
            .contains(&json!(CHECK_BALANCES_VISIBLE_IN_REPORTS))
    );
}

#[tokio::test]
async fn questions_cash_basis_company_carrying_ar_or_ap() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let co = app.company(&owner).await;
    set_ledger_start(&app, co, d(2026, 1, 1)).await;

    let bank = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    attach_csv_feeds(&app, &owner, co, &[bank]).await;
    let ar = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "1100", "name": "Accounts Receivable", "account_type": "asset", "sub_type": "accounts_receivable" }),
    )
    .await;
    let ap = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "2000", "name": "Accounts Payable", "account_type": "liability", "sub_type": "accounts_payable" }),
    )
    .await;
    let rev = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "4000", "name": "Revenue", "account_type": "revenue", "sub_type": "income" }),
    )
    .await;
    let cogs = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "5000", "name": "COGS", "account_type": "expense", "sub_type": "cogs" }),
    )
    .await;

    TestApp::ok(
        app.run(
            &owner,
            co,
            "settings.update",
            json!({ "default_basis": "cash", "ap_account_id": ap }),
        )
        .await,
    );
    let vendor = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                co,
                "contact.create",
                json!({ "name": "Cash Basis Vendor", "contact_type": "vendor" }),
            )
            .await,
        )["contact"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();

    // Cash basis with zero AR/AP passes.
    let clean = TestApp::ok(app.run(&owner, co, "ledger.check_invariants", empty()).await);
    assert_eq!(clean["ok"], true);
    assert_eq!(clean["clean"], true);

    // Carrying payables via a posted bill (so AP control ties out) triggers a warning
    // (`ok` stays true, `clean` becomes false).
    let bill_id = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                co,
                "bill.create",
                json!({
                    "contact_id": vendor,
                    "issue_date": "2026-03-10",
                    "due_date": "2026-04-09",
                    "lines": [{ "account_id": cogs, "quantity": "1", "unit_price_cents": 4_000 }]
                }),
            )
            .await,
        )["bill"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    TestApp::ok(app.confirm(&owner, co, "bill.post", json!({ "id": bill_id })).await);
    let r = TestApp::ok(app.run(&owner, co, "ledger.check_invariants", empty()).await);
    assert_eq!(r["ok"], true);
    assert_eq!(r["clean"], false);
    assert_eq!(r["critical_count"], 0);
    assert_eq!(r["warning_count"], 1);

    let f = find_failure(&r, CHECK_BASIS_MATCHES_THE_BOOKS).expect("expected basis_matches_the_books warning");
    assert_eq!(f["severity"], "warning");
    assert!(f["summary"].as_str().unwrap().contains("cash basis"));
    assert!(f["summary"].as_str().unwrap().contains("$40.00"));
    assert!(
        f["fix_hint"]
            .as_str()
            .unwrap()
            .contains("how this entity actually files")
    );
    assert_eq!(
        f["evidence"],
        json!({
            "basis": "cash",
            "accounts": [{ "account": "2000 Accounts Payable", "balance_minor": 4_000 }],
        })
    );

    // Carrying receivables alongside payables reports both sorted by account number.
    post_entry(&app, &owner, co, "2026-03-11", ar, rev, 2_500).await;
    let r_both = TestApp::ok(app.run(&owner, co, "ledger.check_invariants", empty()).await);
    let f_both = find_failure(&r_both, CHECK_BASIS_MATCHES_THE_BOOKS).unwrap();
    assert!(f_both["summary"].as_str().unwrap().contains("$65.00"));
    assert_eq!(
        f_both["evidence"]["accounts"],
        json!([
            { "account": "1100 Accounts Receivable", "balance_minor": 2_500 },
            { "account": "2000 Accounts Payable", "balance_minor": 4_000 },
        ])
    );

    // Switching to accrual clears the warning even while AR/AP carry balances.
    TestApp::ok(
        app.run(&owner, co, "settings.update", json!({ "default_basis": "accrual" }))
            .await,
    );
    let r_accrual = TestApp::ok(app.run(&owner, co, "ledger.check_invariants", empty()).await);
    assert_eq!(r_accrual["ok"], true);
    assert_eq!(r_accrual["clean"], true);
    assert!(find_failure(&r_accrual, CHECK_BASIS_MATCHES_THE_BOOKS).is_none());

    // Switching back to cash and settling AR/AP to zero passes.
    TestApp::ok(
        app.run(&owner, co, "settings.update", json!({ "default_basis": "cash" }))
            .await,
    );
    TestApp::ok(app.confirm(&owner, co, "bill.void", json!({ "id": bill_id })).await);
    post_entry(&app, &owner, co, "2026-03-12", bank, ar, 2_500).await;
    let r_settled = TestApp::ok(app.run(&owner, co, "ledger.check_invariants", empty()).await);
    assert_eq!(r_settled["ok"], true);
    assert_eq!(r_settled["clean"], true);
}

fn sql_exploding_check<'a>(cx: &'a mut CheckContext<'_>) -> CheckFuture<'a> {
    Box::pin(async move {
        // Trigger a real Postgres error to verify savepoint rollback un-aborts the transaction.
        sqlx::query("SELECT 1 / 0").execute(&mut **cx.tx).await?;
        unreachable!("SELECT 1 / 0 always fails in Postgres");
    })
}

fn rust_exploding_check<'a>(_cx: &'a mut CheckContext<'_>) -> CheckFuture<'a> {
    Box::pin(async move { anyhow::bail!("boom") })
}

#[tokio::test]
async fn erroring_check_is_isolated_in_savepoint_and_other_checks_still_report() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let co = app.company(&owner).await;
    set_ledger_start(&app, co, d(2026, 1, 1)).await;

    let bank = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    attach_csv_feeds(&app, &owner, co, &[bank]).await;
    let ap = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "2000", "name": "Accounts Payable", "account_type": "liability", "sub_type": "accounts_payable" }),
    )
    .await;
    let cogs = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "5000", "name": "COGS", "account_type": "expense", "sub_type": "cogs" }),
    )
    .await;

    TestApp::ok(
        app.run(&owner, co, "settings.update", json!({ "default_basis": "cash" }))
            .await,
    );
    post_entry(&app, &owner, co, "2026-03-10", cogs, bank, 5_000).await;
    post_entry(&app, &owner, co, "2026-03-11", cogs, ap, 4_000).await;
    {
        let mut tx = app.store.begin(co).await.unwrap();
        accounts::set_active(&mut tx, bank, false, app.now()).await.unwrap();
        tx.commit().await.unwrap();
    }

    const CUSTOM_CHECKS: &[RegisteredCheck] = &[
        RegisteredCheck::Active {
            name: "sql_boom",
            run: sql_exploding_check,
        },
        RegisteredCheck::Active {
            name: CHECK_TRIAL_BALANCE_TIES,
            run: trial_balance_ties,
        },
        RegisteredCheck::Active {
            name: "rust_boom",
            run: rust_exploding_check,
        },
        RegisteredCheck::Active {
            name: CHECK_BALANCES_VISIBLE_IN_REPORTS,
            run: balances_visible_in_reports,
        },
        RegisteredCheck::Active {
            name: CHECK_BASIS_MATCHES_THE_BOOKS,
            run: basis_matches_the_books,
        },
    ];

    static TEST_SPEC: CommandSpec = CommandSpec {
        name: "ledger.check_invariants",
        summary: "test isolated invariant checks",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: NO_INPUT,
    };

    // Run through the full command dispatcher so tx.commit() is also verified after SQL errors.
    let report = TestApp::ok(
        commands::run_spec(
            &app.state,
            &owner,
            co,
            &TEST_SPEC,
            empty(),
            Mode::Commit { confirm_token: None },
            |cx, _| {
                Box::pin(async move {
                    let company = access::get_company(&mut cx.tx, cx.company_id)
                        .await?
                        .ok_or(CommandError::NotFound("company"))?;
                    let r =
                        invariants::run_checks(&mut cx.tx, cx.company_id, company.name, cx.now, CUSTOM_CHECKS).await?;
                    serde_json::to_value(r).map_err(|e| CommandError::Internal(e.into()))
                })
            },
        )
        .await,
    );

    let errored = report["errored"].as_array().unwrap();
    assert_eq!(errored.len(), 2);
    assert_eq!(errored[0]["check"], "sql_boom");
    assert!(
        errored[0]["error"]
            .as_str()
            .unwrap()
            .to_ascii_lowercase()
            .contains("division by zero"),
        "unexpected sql error: {}",
        errored[0]["error"]
    );
    assert_eq!(errored[1]["check"], "rust_boom");
    assert_eq!(errored[1]["error"], "boom");

    // Checks before and after the exploding checks still ran and reported accurately.
    assert_eq!(report["passed"], json!([CHECK_TRIAL_BALANCE_TIES]));
    assert_eq!(report["critical_count"], 1);
    assert_eq!(report["warning_count"], 1);
    assert_eq!(report["ok"], false);
    assert_eq!(report["clean"], false);
    assert!(find_failure(&report, CHECK_BALANCES_VISIBLE_IN_REPORTS).is_some());
    assert!(find_failure(&report, CHECK_BASIS_MATCHES_THE_BOOKS).is_some());
}

#[tokio::test]
async fn random_balanced_ledger_passes_and_double_entry_integrity_holds() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let co = app.company(&owner).await;
    set_ledger_start(&app, co, d(2026, 1, 1)).await;

    let period_id = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                co,
                "period.create",
                json!({ "name": "H1 2026", "start_date": "2026-01-01", "end_date": "2026-06-30" }),
            )
            .await,
        )["period"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();

    let defs = [
        ("1010", "Cash", "asset", "cash"),
        ("1020", "Bank", "asset", "bank"),
        ("1110", "AR", "asset", "accounts_receivable"),
        ("1510", "Equipment", "asset", "fixed_asset"),
        ("2010", "Accrued Liabilities", "liability", "other_liability"),
        ("2510", "Loan", "liability", "long_term_loan"),
        ("3010", "Equity", "equity", "owners_equity"),
        ("4010", "Revenue", "revenue", "income"),
        ("4020", "Other Rev", "revenue", "other_income"),
        ("5010", "COGS", "expense", "cogs"),
        ("5020", "Rent", "expense", "rent"),
        ("5030", "Marketing", "expense", "marketing"),
    ];
    let mut acct_ids = Vec::with_capacity(defs.len());
    for (number, name, account_type, sub_type) in defs {
        acct_ids.push(
            create_account(
                &app,
                &owner,
                co,
                json!({
                    "number": number,
                    "name": name,
                    "account_type": account_type,
                    "sub_type": sub_type,
                }),
            )
            .await,
        );
    }
    attach_csv_feeds(&app, &owner, co, &[acct_ids[0], acct_ids[1]]).await;

    // Deterministic xorshift64 seeded identically on every run (mirrors random_ledger_invariants_spec.rb).
    let mut state: u64 = 12_345;
    let mut next_u64 = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };

    for _ in 0..100 {
        let day_offset = (next_u64() % 180) as i64;
        let date = d(2026, 1, 1) + chrono::Duration::days(day_offset);
        let amount = 10_000 + (next_u64() % 4_990_000) as i64;
        let dr_idx = (next_u64() as usize) % acct_ids.len();
        let mut cr_idx = (next_u64() as usize) % acct_ids.len();
        if cr_idx == dr_idx {
            cr_idx = (cr_idx + 1) % acct_ids.len();
        }
        let created = TestApp::ok(
            app.run(
                &owner,
                co,
                "journal.create",
                json!({
                    "period_id": period_id,
                    "entry_date": date.to_string(),
                    "lines": [
                        { "account_id": acct_ids[dr_idx], "side": "debit", "amount": amount },
                        { "account_id": acct_ids[cr_idx], "side": "credit", "amount": amount },
                    ]
                }),
            )
            .await,
        );
        let id = created["journal_entry"]["id"].as_str().unwrap();
        TestApp::ok(app.run(&owner, co, "journal.post", json!({ "id": id })).await);
    }

    // Add a draft entry (should be ignored by invariant checks).
    TestApp::ok(
        app.run(
            &owner,
            co,
            "journal.create",
            json!({
                "period_id": period_id,
                "entry_date": "2026-03-15",
                "lines": [
                    { "account_id": acct_ids[0], "side": "debit", "amount": 99_900 },
                    { "account_id": acct_ids[7], "side": "credit", "amount": 99_900 },
                ]
            }),
        )
        .await,
    );

    // Unbalanced entries are refused by both command validation and the database trigger.
    assert_eq!(
        code(
            app.run(
                &owner,
                co,
                "journal.create",
                json!({
                    "period_id": period_id,
                    "entry_date": "2026-03-20",
                    "lines": [
                        { "account_id": acct_ids[0], "side": "debit", "amount": 10_000 },
                        { "account_id": acct_ids[7], "side": "credit", "amount": 9_000 },
                    ]
                }),
            )
            .await
        ),
        "unbalanced"
    );

    // Direct SQL cannot commit an unbalanced posted entry either.
    {
        let mut tx = app.store.begin(co).await.unwrap();
        let entry_id = visibooks_store::new_id();
        sqlx::query(
            "INSERT INTO journal_entries (
                 id, company_id, period_id, entry_date, status, entry_type, source, kind,
                 edit_revision, created_at, updated_at
             ) VALUES ($1, $2, $3, $4, 'draft', 'standard', 'manual', 'normal', 0, $5, $5)",
        )
        .bind(entry_id)
        .bind(co)
        .bind(period_id)
        .bind(d(2026, 3, 20))
        .bind(app.now())
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO journal_lines (
                 id, company_id, journal_entry_id, account_id, side, amount_cents, position, created_at, updated_at
             ) VALUES
                 ($1, $2, $3, $4, 'debit', 10000, 1, $6, $6),
                 ($7, $2, $3, $5, 'credit', 9000, 2, $6, $6)",
        )
        .bind(visibooks_store::new_id())
        .bind(co)
        .bind(entry_id)
        .bind(acct_ids[0])
        .bind(acct_ids[7])
        .bind(app.now())
        .bind(visibooks_store::new_id())
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query("UPDATE journal_entries SET status = 'posted' WHERE id = $1")
            .bind(entry_id)
            .execute(&mut *tx)
            .await
            .unwrap();
        let err = tx.commit().await.unwrap_err();
        assert!(
            err.to_string().contains("unbalanced"),
            "unexpected trigger error: {err}"
        );
    }

    // The lines the trial balance reads tie, with positive volume.
    {
        let mut tx = app.store.begin(co).await.unwrap();
        let lines = reports::posted_lines_as_of(&mut tx, d(2026, 6, 30), None)
            .await
            .unwrap();
        assert_eq!(lines.len(), 200);
        assert_eq!(
            visibooks_domain::invariants::check_trial_balance_ties(&lines).unwrap(),
            visibooks_domain::invariants::CheckOutcome::Passed
        );
    }

    let r = TestApp::ok(app.run(&owner, co, "ledger.check_invariants", empty()).await);
    assert_eq!(r["ok"], true);
    assert_eq!(r["clean"], true);
    assert_eq!(r["errored"], json!([]));
    assert!(
        r["passed"]
            .as_array()
            .unwrap()
            .contains(&json!(CHECK_TRIAL_BALANCE_TIES))
    );
}

#[tokio::test]
async fn permissions_rls_mcp_and_input_validation() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let viewer = app.person("Viewer").await;
    let stranger = app.person("Stranger").await;
    let co_a = app.company(&owner).await;
    let co_b = app.company(&owner).await;
    app.grant(co_a, &viewer, Role::Viewer).await;

    set_ledger_start(&app, co_a, d(2026, 1, 1)).await;
    let bank_a = create_account(
        &app,
        &owner,
        co_a,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let cogs_a = create_account(
        &app,
        &owner,
        co_a,
        json!({ "number": "5000", "name": "COGS", "account_type": "expense", "sub_type": "cogs" }),
    )
    .await;
    post_entry(&app, &owner, co_a, "2026-03-10", cogs_a, bank_a, 5_000).await;
    {
        let mut tx = app.store.begin(co_a).await.unwrap();
        accounts::set_active(&mut tx, bank_a, false, app.now()).await.unwrap();
        tx.commit().await.unwrap();
    }

    // Viewer can read invariants; stranger gets not_found.
    let viewer_r = TestApp::ok(app.run(&viewer, co_a, "ledger.check_invariants", empty()).await);
    assert_eq!(viewer_r["ok"], false);
    assert_eq!(
        code(app.run(&stranger, co_a, "ledger.check_invariants", empty()).await),
        "not_found"
    );

    // RLS isolation: company A's failure does not bleed into company B.
    let b_r = TestApp::ok(app.run(&owner, co_b, "ledger.check_invariants", empty()).await);
    assert_eq!(b_r["ok"], true);
    assert_eq!(b_r["clean"], true);

    // Unknown input fields are refused.
    assert_eq!(
        code(
            app.run(&owner, co_a, "ledger.check_invariants", json!({ "extra": 1 }))
                .await
        ),
        "invalid_input"
    );

    // Agent with Read scope can run via command and MCP; Prepare-only agent is refused.
    let (read_agent, read_key) = app.agent(co_a, &owner, &[Permission::Read]).await;
    let (prep_agent, _) = app.agent(co_a, &owner, &[Permission::Prepare]).await;
    assert_eq!(
        code(app.run(&prep_agent, co_a, "ledger.check_invariants", empty()).await),
        "forbidden"
    );
    assert_eq!(
        code(app.run(&read_agent, co_b, "ledger.check_invariants", empty()).await),
        "forbidden"
    );
    let agent_r = TestApp::ok(app.run(&read_agent, co_a, "ledger.check_invariants", empty()).await);
    assert_eq!(agent_r["ok"], false);
    assert_eq!(agent_r["critical_count"], 1);

    let tools = mcp(
        &app,
        &read_key,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
    )
    .await;
    let tool = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "check_invariants")
        .expect("check_invariants exposed over MCP");
    assert_eq!(tool["annotations"]["readOnlyHint"], true);

    let call = mcp(
        &app,
        &read_key,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "ledger_check_invariants", "arguments": {} }
        }),
    )
    .await;
    assert_eq!(call["result"]["structuredContent"]["ok"], false);
    assert_eq!(call["result"]["structuredContent"]["critical_count"], 1);
    assert_eq!(call["result"]["structuredContent"]["entity"]["id"], co_a.to_string());
}

#[tokio::test]
async fn reversed_and_reversing_entries_are_excluded_from_trial_balance_and_net_to_zero() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let co = app.company(&owner).await;
    set_ledger_start(&app, co, d(2026, 1, 1)).await;

    let period_id = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                co,
                "period.create",
                json!({ "name": "March 2026", "start_date": "2026-03-01", "end_date": "2026-03-31" }),
            )
            .await,
        )["period"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();

    let bank = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    attach_csv_feeds(&app, &owner, co, &[bank]).await;
    let ap = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "2000", "name": "Accounts Payable", "account_type": "liability", "sub_type": "accounts_payable" }),
    )
    .await;
    let cogs = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "5000", "name": "COGS", "account_type": "expense", "sub_type": "cogs" }),
    )
    .await;

    TestApp::ok(
        app.run(&owner, co, "settings.update", json!({ "default_basis": "cash" }))
            .await,
    );

    // One ordinary posted entry (COGS / Checking).
    post_entry(&app, &owner, co, "2026-03-05", cogs, bank, 5_000).await;

    // One posted AP entry that is then reversed by a reversing entry.
    let original_id = post_entry(&app, &owner, co, "2026-03-10", cogs, ap, 12_000).await;
    {
        let mut tx = app.store.begin(co).await.unwrap();
        let rev_id = visibooks_store::new_id();
        sqlx::query(
            "INSERT INTO journal_entries (
                 id, company_id, period_id, entry_date, status, entry_type, source, kind,
                 reversal_of_id, posted_at, edit_revision, created_at, updated_at
             ) VALUES ($1, $2, $3, $4, 'draft', 'reversing', 'manual', 'normal', $5, $6, 0, $6, $6)",
        )
        .bind(rev_id)
        .bind(co)
        .bind(period_id)
        .bind(d(2026, 3, 10))
        .bind(original_id)
        .bind(app.now())
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO journal_lines (
                 id, company_id, journal_entry_id, account_id, side, amount_cents, position, created_at, updated_at
             ) VALUES
                 ($1, $2, $3, $4, 'debit', 12000, 1, $6, $6),
                 ($7, $2, $3, $5, 'credit', 12000, 2, $6, $6)",
        )
        .bind(visibooks_store::new_id())
        .bind(co)
        .bind(rev_id)
        .bind(ap)
        .bind(cogs)
        .bind(app.now())
        .bind(visibooks_store::new_id())
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query("UPDATE journal_entries SET status = 'posted' WHERE id = $1")
            .bind(rev_id)
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("UPDATE journal_entries SET status = 'reversed', reversed_by_id = $2 WHERE id = $1")
            .bind(original_id)
            .bind(rev_id)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }

    // The trial balance reads the ordinary entry, the reversed original and its reversal.
    {
        let mut tx = app.store.begin(co).await.unwrap();
        let lines = reports::posted_lines_as_of(&mut tx, d(9999, 12, 31), None)
            .await
            .unwrap();
        assert_eq!(lines.len(), 6);
    }

    // Reversed AP entry nets to zero, so cash-basis check and trial balance both pass.
    let r = TestApp::ok(app.run(&owner, co, "ledger.check_invariants", empty()).await);
    assert_eq!(r["ok"], true);
    assert_eq!(r["clean"], true);
}

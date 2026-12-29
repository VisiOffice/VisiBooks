mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{TimeZone, Utc};
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::close_readiness::{
    CODE_DRAFT_ENTRIES, CODE_INVARIANT_ERRORED, CODE_LEDGER_INVARIANT_FAILED, CODE_LEDGER_INVARIANT_WARNING,
    CODE_OVERDUE_SCHEDULED_ENTRIES,
};
use visibooks_domain::invariants::{
    CHECK_APPLIED_PAYMENTS_REACHED_THE_LEDGER, CHECK_BALANCE_CHECK_UNAVAILABLE, CHECK_BALANCES_VISIBLE_IN_REPORTS,
    CHECK_BANK_BALANCE_DRIFT, CHECK_BASIS_MATCHES_THE_BOOKS, CHECK_CLEARING_COMES_BACK_TO_ZERO,
    CHECK_DISCONNECTED_FEED, CHECK_DUPLICATE_TRANSACTIONS, CHECK_FEEDS_ARE_CURRENT, CHECK_FUNDED_ACCOUNTS_HAVE_FEEDS,
    CHECK_INTERCOMPANY_BALANCES_AGREE, CHECK_INVENTORY_TIES_TO_ITS_MOVEMENTS, CHECK_LEAF_ONLY_POSTING,
    CHECK_NOTHING_IS_ISSUED_FROM_AN_EMPTY_SHELF, CHECK_ONE_CURRENCY_PER_ACCOUNT, CHECK_PENDING_ROWS_CAN_POST,
    CHECK_PROVIDER_AGREES_WITH_THE_ROW, CHECK_STATEMENT_BALANCE_CHECKS, CHECK_SUBLEDGER_MATCHES_CONTROL,
    CHECK_TRIAL_BALANCE_TIES, CHECK_UNUSED_ACCOUNTS, CHECK_VENDORS_HOLD_CREDIT, CHECK_YEAR_END_CLOSE_ZEROES_PL,
};
use visibooks_domain::permissions::{Permission, Role};
use visibooks_server::commands::period::{
    CloseCheck, DraftEntriesCheck, LedgerInvariantsCheck, OverdueScheduledEntriesCheck, evaluate_close_readiness,
    run_close_checks,
};
use visibooks_server::invariants::{
    CheckContext, CheckFuture, RegisteredCheck, balances_visible_in_reports, basis_matches_the_books,
};
use visibooks_store::{accounts, periods};

async fn create_account(app: &TestApp, actor: &visibooks_server::Actor, company: Uuid, input: Value) -> Uuid {
    let v = TestApp::ok(app.run(actor, company, "account.create", input).await);
    Uuid::parse_str(v["account"]["id"].as_str().unwrap()).unwrap()
}

async fn create_period(
    app: &TestApp,
    actor: &visibooks_server::Actor,
    company: Uuid,
    name: &str,
    start: &str,
    end: &str,
) -> Uuid {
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

#[allow(clippy::too_many_arguments)]
async fn create_draft_entry(
    app: &TestApp,
    actor: &visibooks_server::Actor,
    company: Uuid,
    period_id: Uuid,
    date: &str,
    memo: &str,
    debit_acct: Uuid,
    credit_acct: Uuid,
    amount: i64,
) -> Uuid {
    let v = TestApp::ok(
        app.run(
            actor,
            company,
            "journal.create",
            json!({
                "period_id": period_id,
                "entry_date": date,
                "memo": memo,
                "lines": [
                    { "account_id": debit_acct, "side": "debit", "amount": amount },
                    { "account_id": credit_acct, "side": "credit", "amount": amount },
                ]
            }),
        )
        .await,
    );
    Uuid::parse_str(v["journal_entry"]["id"].as_str().unwrap()).unwrap()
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

/// Ported from Rails `close_readiness_spec.rb`: complete payload shape, score 100
/// when clean, clock via `cx.now`, zero events appended, and `period.close` agrees.
#[tokio::test]
async fn clean_open_period_returns_complete_payload_ready_score_100_and_closes() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;

    let mar = create_period(&app, &owner, c, "March 2026", "2026-03-01", "2026-03-31").await;

    let t1 = Utc.with_ymd_and_hms(2026, 3, 31, 18, 0, 0).unwrap();
    app.set_now(t1);

    let events_before = TestApp::ok(app.run(&owner, c, "event.list", empty()).await)["events"]
        .as_array()
        .unwrap()
        .len();

    let r = TestApp::ok(
        app.run(&owner, c, "report.close_readiness", json!({ "period_id": mar }))
            .await,
    );

    assert_eq!(r["period"]["id"], mar.to_string());
    assert_eq!(r["period"]["name"], "March 2026");
    assert_eq!(r["period"]["start_date"], "2026-03-01");
    assert_eq!(r["period"]["end_date"], "2026-03-31");
    assert_eq!(r["period"]["status"], "open");
    assert_eq!(r["already_closed"], false);
    assert_eq!(r["ready"], true);
    assert_eq!(r["books_ok"], true);
    assert_eq!(r["readiness_score"], 100);
    assert_eq!(r["blockers"], json!([]));
    assert_eq!(r["warnings"], json!([]));
    assert_eq!(r["quick_fixes"], json!([]));
    assert_eq!(r["summary"]["blocker_count"], 0);
    assert_eq!(r["summary"]["warning_count"], 0);
    assert_eq!(r["summary"]["total_count"], 0);
    assert_eq!(r["summary"]["invariant_failures"], 0);
    assert_eq!(r["summary"]["invariant_warnings"], 0);
    assert_eq!(r["summary"]["invariant_errored"], 0);
    assert_eq!(
        r["summary"]["invariants_passed"],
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
            CHECK_UNUSED_ACCOUNTS,
            CHECK_DUPLICATE_TRANSACTIONS,
            CHECK_ONE_CURRENCY_PER_ACCOUNT,
            CHECK_YEAR_END_CLOSE_ZEROES_PL,
        ])
    );
    assert_eq!(r["meta"]["generated_at"], json!(t1));
    assert_eq!(r["meta"]["schema_version"], 1);
    assert_eq!(r["meta"]["params"], json!({ "period_id": mar }));

    // Read command must never append events.
    let events_after = TestApp::ok(app.run(&owner, c, "event.list", empty()).await)["events"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(events_before, events_after);

    // Moving the clock updates `meta.generated_at`.
    let t2 = Utc.with_ymd_and_hms(2026, 4, 2, 9, 15, 0).unwrap();
    app.set_now(t2);
    let r2 = TestApp::ok(
        app.run(&owner, c, "report.close_readiness", json!({ "period_id": mar }))
            .await,
    );
    assert_eq!(r2["meta"]["generated_at"], json!(t2));

    // When readiness says `ready: true`, `period.close` succeeds.
    let closed = TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": mar })).await);
    assert_eq!(closed["period"]["status"], "closed");
}

/// Issue #14 "Don't carry over": `period_id` is required (no defaulting to the
/// latest open period). Unknown or other-company periods refuse; a closed period
/// reports as such (and still evaluates invariants).
#[tokio::test]
async fn period_id_required_unknown_refuses_and_closed_period_reports_as_such() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let co_a = app.company(&owner).await;
    let co_b = app.company(&owner).await;
    app.open_books(&owner, co_a, "2026-01-01").await;

    let mar = create_period(&app, &owner, co_a, "March 2026", "2026-03-01", "2026-03-31").await;

    // Omitting `period_id` is refused as invalid_input.
    let err = app
        .run(&owner, co_a, "report.close_readiness", empty())
        .await
        .unwrap_err();
    assert_eq!(err.code(), "invalid_input");
    assert_eq!(err.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // Extra unknown fields are refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                co_a,
                "report.close_readiness",
                json!({ "period_id": mar, "extra": true }),
            )
            .await
        ),
        "invalid_input"
    );

    // Unknown period_id refuses with 404 not_found.
    let err = app
        .run(
            &owner,
            co_a,
            "report.close_readiness",
            json!({ "period_id": Uuid::now_v7() }),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), "not_found");
    assert_eq!(err.status(), StatusCode::NOT_FOUND);

    // Another company's period_id refuses with 404 not_found (RLS).
    let err = app
        .run(&owner, co_b, "report.close_readiness", json!({ "period_id": mar }))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "not_found");
    assert_eq!(err.status(), StatusCode::NOT_FOUND);

    // Close March, then inspect close readiness: returns 200 OK reporting closed status.
    let bank = create_account(
        &app,
        &owner,
        co_a,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let cogs = create_account(
        &app,
        &owner,
        co_a,
        json!({ "number": "5000", "name": "COGS", "account_type": "expense", "sub_type": "cogs" }),
    )
    .await;
    let entry = create_draft_entry(&app, &owner, co_a, mar, "2026-03-10", "Expense", cogs, bank, 5_000).await;
    TestApp::ok(app.run(&owner, co_a, "journal.post", json!({ "id": entry })).await);
    TestApp::ok(app.run(&owner, co_a, "period.close", json!({ "id": mar })).await);

    let r_closed = TestApp::ok(
        app.run(&owner, co_a, "report.close_readiness", json!({ "period_id": mar }))
            .await,
    );
    assert_eq!(r_closed["period"]["status"], "closed");
    assert_eq!(r_closed["already_closed"], true);
    assert_eq!(r_closed["ready"], false);
    assert_eq!(r_closed["books_ok"], true);
    // Unfed funded bank account carries a warning-only `funded_accounts_have_feeds` (-5).
    assert_eq!(r_closed["readiness_score"], 95);
    assert_eq!(r_closed["blockers"], json!([]));

    // `period.close` also refuses an already-closed period (409 conflict).
    let close_err = app
        .run(&owner, co_a, "period.close", json!({ "id": mar }))
        .await
        .unwrap_err();
    assert_eq!(close_err.status(), StatusCode::CONFLICT);

    // Even on a closed period, invariant failures are still evaluated and surfaced.
    {
        let mut tx = app.store.begin(co_a).await.unwrap();
        accounts::set_active(&mut tx, bank, false, app.now()).await.unwrap();
        tx.commit().await.unwrap();
    }
    let r_broken_closed = TestApp::ok(
        app.run(&owner, co_a, "report.close_readiness", json!({ "period_id": mar }))
            .await,
    );
    assert_eq!(r_broken_closed["already_closed"], true);
    assert_eq!(r_broken_closed["books_ok"], false);
    assert_eq!(r_broken_closed["ready"], false);
    assert_eq!(r_broken_closed["readiness_score"], 0);
    assert_eq!(
        r_broken_closed["blockers"][0]["category"],
        "invariant_balances_visible_in_reports"
    );
}

/// Ported from Rails `close_readiness_spec.rb` ("invariants outrank chores"):
/// - Critical invariant failure blocks close and scores 0 even with chores done.
/// - Invariant failure comes first with evidence and fix_hint intact and NO navigation fix.
/// - Separates books-are-wrong (`books_ok: false`, score 0) from work-is-left
///   (`books_ok: true`, `ready: false`, score > 0).
/// - `period.close` refuses whenever `ready: false` and names every blocker.
#[tokio::test]
async fn invariants_outrank_chores_and_separate_books_ok_from_work_left() {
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
    let ap = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "2000", "name": "Accounts Payable", "account_type": "liability", "sub_type": "accounts_payable" }),
    )
    .await;
    let cogs = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "5000", "name": "COGS", "account_type": "expense", "sub_type": "cogs" }),
    )
    .await;

    let mar = create_period(&app, &owner, c, "March 2026", "2026-03-01", "2026-03-31").await;
    let entry = create_draft_entry(&app, &owner, c, mar, "2026-03-10", "Posted", cogs, bank, 30_000).await;
    TestApp::ok(app.run(&owner, c, "journal.post", json!({ "id": entry })).await);

    // Simulate an inactive account carrying a posted balance -> critical invariant failure.
    {
        let mut tx = app.store.begin(c).await.unwrap();
        accounts::set_active(&mut tx, bank, false, app.now()).await.unwrap();
        tx.commit().await.unwrap();
    }

    // 1. Even with every chore done, critical invariant failure blocks and scores 0.
    let r = TestApp::ok(
        app.run(&owner, c, "report.close_readiness", json!({ "period_id": mar }))
            .await,
    );
    assert_eq!(r["ready"], false);
    assert_eq!(r["books_ok"], false);
    assert_eq!(r["readiness_score"], 0);
    assert!(r["summary"]["invariant_failures"].as_u64().unwrap() >= 1);

    let first_blocker = &r["blockers"][0];
    assert_eq!(first_blocker["code"], CODE_LEDGER_INVARIANT_FAILED);
    assert_eq!(first_blocker["category"], "invariant_balances_visible_in_reports");
    assert_eq!(first_blocker["severity"], "blocking");
    assert_eq!(first_blocker["count"], 1);
    assert_eq!(first_blocker["evidence"]["total_minor"], -30_000);
    assert!(first_blocker["fix_hint"].as_str().unwrap().contains("Reactivate them"));
    assert!(first_blocker.get("resolve_path").is_none());

    // Offers no navigation quick fix for an invariant failure.
    assert!(
        r["quick_fixes"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["action"] == "navigate")
            .count()
            == 0
    );

    // 2. Add a draft chore alongside the invariant failure: invariant still comes FIRST,
    //    and `period.close` refuses with `ledger_invariant_failed` naming BOTH blockers.
    let draft = create_draft_entry(&app, &owner, c, mar, "2026-03-12", "Draft expense", cogs, ap, 1_500).await;

    let r_both = TestApp::ok(
        app.run(&owner, c, "report.close_readiness", json!({ "period_id": mar }))
            .await,
    );
    assert_eq!(r_both["ready"], false);
    assert_eq!(r_both["books_ok"], false);
    assert_eq!(r_both["readiness_score"], 0);
    assert_eq!(r_both["blockers"].as_array().unwrap().len(), 2);
    assert_eq!(
        r_both["blockers"][0]["category"],
        "invariant_balances_visible_in_reports"
    );
    assert_eq!(r_both["blockers"][1]["category"], CODE_DRAFT_ENTRIES);

    // Quick fixes: navigate only for the draft blocker (with resolve_path), never for the invariant.
    let nav_fixes: Vec<&Value> = r_both["quick_fixes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["action"] == "navigate")
        .collect();
    assert_eq!(nav_fixes.len(), 1);
    assert_eq!(nav_fixes[0]["resolve_path"], "/journal?status=draft");

    let close_err = app
        .run(&owner, c, "period.close", json!({ "id": mar }))
        .await
        .unwrap_err();
    assert_eq!(close_err.code(), CODE_LEDGER_INVARIANT_FAILED);
    assert_eq!(close_err.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let close_msg = close_err.to_string();
    assert!(
        close_msg.contains("invariant_balances_visible_in_reports"),
        "expected invariant category in refusal: {close_msg}"
    );
    assert!(
        close_msg.contains(CODE_DRAFT_ENTRIES),
        "expected draft blocker in refusal: {close_msg}"
    );

    // 3. Fix the invariant (reactivate bank): now books are sound (`books_ok: true`),
    //    chore still blocks (`ready: false`), score is positive (`75`).
    TestApp::ok(app.run(&owner, c, "account.reactivate", json!({ "id": bank })).await);

    let r_chore = TestApp::ok(
        app.run(&owner, c, "report.close_readiness", json!({ "period_id": mar }))
            .await,
    );
    assert_eq!(r_chore["ready"], false);
    assert_eq!(r_chore["books_ok"], true);
    // Draft blocker (-25) + unfed funded bank account warning (-5) = 70.
    assert_eq!(r_chore["readiness_score"], 70);
    assert_eq!(r_chore["blockers"].as_array().unwrap().len(), 1);
    assert_eq!(r_chore["blockers"][0]["code"], CODE_DRAFT_ENTRIES);
    assert_eq!(r_chore["blockers"][0]["count"], 1);
    assert_eq!(
        r_chore["blockers"][0]["evidence"]["entries"][0]["id"],
        draft.to_string()
    );

    let close_err2 = app
        .run(&owner, c, "period.close", json!({ "id": mar }))
        .await
        .unwrap_err();
    assert_eq!(close_err2.code(), CODE_DRAFT_ENTRIES);
    assert_eq!(close_err2.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // 4. Delete the draft -> ready becomes true, score 100, and period.close succeeds.
    TestApp::ok(app.run(&owner, c, "journal.delete", json!({ "id": draft })).await);
    let r_ready = TestApp::ok(
        app.run(&owner, c, "report.close_readiness", json!({ "period_id": mar }))
            .await,
    );
    assert_eq!(r_ready["ready"], true);
    assert_eq!(r_ready["books_ok"], true);
    assert_eq!(r_ready["readiness_score"], 95);
    TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": mar })).await);
}

/// Ported from Rails `close_readiness_spec.rb` ("with overdue scheduled entries"):
/// active recurring templates with pending scheduled entries due <= period.end_date
/// warn with `recurring.post_due` quick fix, ignore future/posted/skipped/paused/terminated
/// items, and do NOT block `period.close`.
#[tokio::test]
async fn overdue_scheduled_entries_warn_with_quick_fix_and_do_not_block_close() {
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
    let rent = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "5100", "name": "Rent", "account_type": "expense", "sub_type": "rent" }),
    )
    .await;

    let mar = create_period(&app, &owner, c, "March 2026", "2026-03-01", "2026-03-31").await;

    // Create an active monthly recurring entry starting 2026-02-05 (horizon 3 months -> Feb 5, Mar 5, Apr 5).
    app.set_now(Utc.with_ymd_and_hms(2026, 2, 1, 12, 0, 0).unwrap());
    let rec = TestApp::ok(
        app.run(
            &owner,
            c,
            "recurring.create",
            json!({
                "name": "Monthly Rent",
                "frequency": "monthly",
                "posting_day": 5,
                "start_date": "2026-02-05",
                "schedule_horizon_months": 3,
                "lines": [
                    { "account_id": rent, "side": "debit", "amount": 250_000 },
                    { "account_id": bank, "side": "credit", "amount": 250_000 },
                ]
            }),
        )
        .await,
    );
    let rec_id = Uuid::parse_str(rec["recurring_entry"]["id"].as_str().unwrap()).unwrap();

    // Also create a second recurring entry and pause it, and a third and terminate it;
    // their pending rows must NOT trigger overdue warnings.
    let paused_rec = TestApp::ok(
        app.run(
            &owner,
            c,
            "recurring.create",
            json!({
                "name": "Paused Subscription",
                "frequency": "monthly",
                "posting_day": 10,
                "start_date": "2026-03-10",
                "schedule_horizon_months": 2,
                "lines": [
                    { "account_id": rent, "side": "debit", "amount": 10_000 },
                    { "account_id": bank, "side": "credit", "amount": 10_000 },
                ]
            }),
        )
        .await,
    );
    let paused_id = paused_rec["recurring_entry"]["id"].as_str().unwrap().to_owned();
    TestApp::ok(app.run(&owner, c, "recurring.pause", json!({ "id": paused_id })).await);

    let term_rec = TestApp::ok(
        app.run(
            &owner,
            c,
            "recurring.create",
            json!({
                "name": "Ended Lease",
                "frequency": "monthly",
                "posting_day": 12,
                "start_date": "2026-03-12",
                "schedule_horizon_months": 2,
                "lines": [
                    { "account_id": rent, "side": "debit", "amount": 15_000 },
                    { "account_id": bank, "side": "credit", "amount": 15_000 },
                ]
            }),
        )
        .await,
    );
    let term_id = term_rec["recurring_entry"]["id"].as_str().unwrap().to_owned();
    TestApp::ok(
        app.confirm(&owner, c, "recurring.terminate", json!({ "id": term_id }))
            .await,
    );

    // Fetch scheduled entries for the active template (Feb 5, Mar 5, Apr 5).
    let scheduled = TestApp::ok(
        app.run(
            &owner,
            c,
            "recurring.list_scheduled",
            json!({ "recurring_entry_id": rec_id }),
        )
        .await,
    );
    let rows = scheduled["scheduled_entries"].as_array().unwrap();
    let feb_se = rows
        .iter()
        .find(|s| s["scheduled_date"] == "2026-02-05")
        .expect("Feb 5 scheduled entry")["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let mar_se = rows
        .iter()
        .find(|s| s["scheduled_date"] == "2026-03-05")
        .expect("Mar 5 scheduled entry")["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(rows.iter().any(|s| s["scheduled_date"] == "2026-04-05"));

    // For March (end_date 2026-03-31): Feb 5 and Mar 5 are overdue; Apr 5 is after period end (ignored).
    let r = TestApp::ok(
        app.run(&owner, c, "report.close_readiness", json!({ "period_id": mar }))
            .await,
    );
    assert_eq!(r["ready"], true);
    assert_eq!(r["books_ok"], true);
    assert_eq!(r["readiness_score"], 95); // 100 - 5 for 1 warning category
    assert_eq!(r["blockers"], json!([]));

    let w = r["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["category"] == CODE_OVERDUE_SCHEDULED_ENTRIES)
        .expect("expected overdue_scheduled_entries warning");
    assert_eq!(w["code"], CODE_OVERDUE_SCHEDULED_ENTRIES);
    assert_eq!(w["severity"], "warning");
    assert_eq!(w["count"], 2);
    assert_eq!(w["title"], "2 overdue scheduled entries");
    assert_eq!(w["fix_action"], "recurring.post_due");
    assert_eq!(w["resolve_path"], "/recurring-entries");
    assert_eq!(w["evidence"]["as_of"], "2026-03-31");
    assert_eq!(w["evidence"]["entries"].as_array().unwrap().len(), 2);

    let fix = r["quick_fixes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["command"] == "recurring.post_due")
        .expect("expected recurring.post_due quick fix");
    assert_eq!(fix["action"], "command");
    assert_eq!(fix["safe"], true);
    assert_eq!(fix["count"], 2);

    // Skipping Feb 5 leaves only Mar 5 (count == 1).
    TestApp::ok(app.run(&owner, c, "recurring.skip", json!({ "id": feb_se })).await);
    let r_one = TestApp::ok(
        app.run(&owner, c, "report.close_readiness", json!({ "period_id": mar }))
            .await,
    );
    assert_eq!(r_one["warnings"][0]["count"], 1);
    assert_eq!(r_one["warnings"][0]["title"], "1 overdue scheduled entry");

    // Combining with a draft entry in March gives score = 100 - 25 - 5 = 70.
    let draft = create_draft_entry(&app, &owner, c, mar, "2026-03-15", "Pending draft", rent, bank, 1_000).await;
    let r_combo = TestApp::ok(
        app.run(&owner, c, "report.close_readiness", json!({ "period_id": mar }))
            .await,
    );
    assert_eq!(r_combo["ready"], false);
    assert_eq!(r_combo["books_ok"], true);
    assert_eq!(r_combo["readiness_score"], 70);
    assert_eq!(r_combo["summary"]["blocker_count"], 1);
    assert_eq!(r_combo["summary"]["warning_count"], 1);
    assert_eq!(r_combo["summary"]["total_count"], 2);
    TestApp::ok(app.run(&owner, c, "journal.delete", json!({ "id": draft })).await);

    // Warning alone does NOT block `period.close` — March can close even with Mar 5 still pending.
    let closed = TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": mar })).await);
    assert_eq!(closed["period"]["status"], "closed");

    // Reopen March and post Mar 5 -> warning clears and score returns to 100.
    TestApp::ok(app.confirm(&owner, c, "period.reopen", json!({ "id": mar })).await);
    TestApp::ok(
        app.run(&owner, c, "recurring.post_scheduled", json!({ "id": mar_se }))
            .await,
    );
    let r_clear = TestApp::ok(
        app.run(&owner, c, "report.close_readiness", json!({ "period_id": mar }))
            .await,
    );
    assert_eq!(r_clear["ready"], true);
    // Overdue scheduled entry warning is gone; only the unfed funded bank account warning (-5) remains.
    assert_eq!(r_clear["readiness_score"], 95);
    assert!(
        !r_clear["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["code"] == CODE_OVERDUE_SCHEDULED_ENTRIES)
    );
}

/// Warning-level invariant (`basis_matches_the_books`) appears in `warnings`,
/// keeps `books_ok: true` and `ready: true`, deducts 5 points, and allows `period.close`.
#[tokio::test]
async fn warning_level_invariant_reduces_score_without_blocking_close() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;

    let ap = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "2000", "name": "Accounts Payable", "account_type": "liability", "sub_type": "accounts_payable" }),
    )
    .await;
    let cogs = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "5000", "name": "COGS", "account_type": "expense", "sub_type": "cogs" }),
    )
    .await;

    let mar = create_period(&app, &owner, c, "March 2026", "2026-03-01", "2026-03-31").await;
    TestApp::ok(
        app.run(
            &owner,
            c,
            "settings.update",
            json!({ "default_basis": "cash", "ap_account_id": ap }),
        )
        .await,
    );
    let vendor = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                c,
                "contact.create",
                json!({ "name": "Warning Vendor", "contact_type": "vendor" }),
            )
            .await,
        )["contact"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let bill_id = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                c,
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
    TestApp::ok(app.confirm(&owner, c, "bill.post", json!({ "id": bill_id })).await);

    let r = TestApp::ok(
        app.run(&owner, c, "report.close_readiness", json!({ "period_id": mar }))
            .await,
    );
    assert_eq!(r["books_ok"], true);
    assert_eq!(r["ready"], true);
    assert_eq!(r["readiness_score"], 95);
    assert_eq!(r["summary"]["invariant_failures"], 0);
    assert_eq!(r["summary"]["invariant_warnings"], 1);
    assert_eq!(r["warnings"].as_array().unwrap().len(), 1);
    assert_eq!(r["warnings"][0]["code"], CODE_LEDGER_INVARIANT_WARNING);
    assert_eq!(r["warnings"][0]["category"], "invariant_basis_matches_the_books");
    assert_eq!(r["warnings"][0]["severity"], "warning");
    assert!(r["warnings"][0].get("resolve_path").is_none());

    // `period.close` succeeds when `ready: true`.
    let closed = TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": mar })).await);
    assert_eq!(closed["period"]["status"], "closed");
}

fn exploding_trial_balance<'a>(cx: &'a mut CheckContext<'_>) -> CheckFuture<'a> {
    Box::pin(async move {
        // Real Postgres error to prove savepoint isolation keeps the tx usable for subsequent checks.
        sqlx::query("SELECT 1 / 0").execute(&mut **cx.tx).await?;
        unreachable!()
    })
}

/// Ported from Rails `close_readiness_spec.rb` ("surfaces an invariant that errored
/// instead of silently dropping it") + Rust invariant that an errored check must
/// NOT let `period.close` through.
#[tokio::test]
async fn errored_invariant_surfaces_as_warning_and_blocks_close() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;

    let mar_id = create_period(&app, &owner, c, "March 2026", "2026-03-01", "2026-03-31").await;

    const CHECKS_WITH_ERROR: &[RegisteredCheck] = &[
        RegisteredCheck::Active {
            name: CHECK_TRIAL_BALANCE_TIES,
            run: exploding_trial_balance,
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

    let checks: Vec<Box<dyn CloseCheck>> = vec![
        Box::new(LedgerInvariantsCheck::with_checks(CHECKS_WITH_ERROR)),
        Box::new(DraftEntriesCheck),
        Box::new(OverdueScheduledEntriesCheck),
    ];

    let mut tx = app.store.begin(c).await.unwrap();
    let period = periods::get(&mut tx, mar_id).await.unwrap().unwrap();

    let report = evaluate_close_readiness(&checks, &mut tx, c, &period, app.now())
        .await
        .unwrap();

    // Surfaced as warning `invariant_errored` matching Rails spec expectations.
    let errored = report
        .warnings
        .iter()
        .find(|w| w.category == CODE_INVARIANT_ERRORED)
        .expect("expected invariant_errored warning");
    assert_eq!(errored.code, CODE_INVARIANT_ERRORED);
    assert!(
        errored.title.contains("trial balance ties"),
        "unexpected title: {}",
        errored.title
    );
    assert!(
        errored.fix_hint.contains("unverified"),
        "unexpected fix_hint: {}",
        errored.fix_hint
    );
    assert_eq!(errored.evidence["check"], CHECK_TRIAL_BALANCE_TIES);
    assert!(
        errored.evidence["error"]
            .as_str()
            .unwrap()
            .to_ascii_lowercase()
            .contains("division by zero")
    );

    // Other invariants still ran and passed thanks to savepoint isolation.
    assert!(
        report
            .summary
            .invariants_passed
            .contains(&CHECK_BALANCES_VISIBLE_IN_REPORTS.to_owned())
    );
    assert_eq!(report.summary.invariant_errored, 1);

    // Reconciled with `period.close`: unverified books cannot be reported ready or closed.
    assert!(!report.books_ok);
    assert!(!report.ready);
    assert_eq!(report.readiness_score, 0);

    let err = run_close_checks(&checks, &mut tx, c, &period, app.now())
        .await
        .unwrap_err();
    assert_eq!(err.code(), CODE_LEDGER_INVARIANT_FAILED);
    assert_eq!(err.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        err.to_string().contains("trial balance ties"),
        "refusal should name the errored check: {err}"
    );

    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn permissions_rls_and_mcp_visibility() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let viewer = app.person("Viewer").await;
    let stranger = app.person("Stranger").await;
    let co_a = app.company(&owner).await;
    let co_b = app.company(&owner).await;
    app.open_books(&owner, co_a, "2026-01-01").await;
    app.open_books(&owner, co_b, "2026-01-01").await;
    app.grant(co_a, &viewer, Role::Viewer).await;

    let mar_a = create_period(&app, &owner, co_a, "March 2026", "2026-03-01", "2026-03-31").await;
    let mar_b = create_period(&app, &owner, co_b, "March 2026", "2026-03-01", "2026-03-31").await;

    // Create a draft in Company A: must never affect Company B.
    let cash_a = create_account(
        &app,
        &owner,
        co_a,
        json!({ "number": "1000", "name": "Cash", "account_type": "asset", "sub_type": "cash" }),
    )
    .await;
    let rev_a = create_account(
        &app,
        &owner,
        co_a,
        json!({ "number": "4000", "name": "Revenue", "account_type": "revenue", "sub_type": "income" }),
    )
    .await;
    create_draft_entry(
        &app,
        &owner,
        co_a,
        mar_a,
        "2026-03-10",
        "Co A draft",
        cash_a,
        rev_a,
        5_000,
    )
    .await;

    // Viewer can read close readiness; stranger gets not_found.
    let v_r = TestApp::ok(
        app.run(&viewer, co_a, "report.close_readiness", json!({ "period_id": mar_a }))
            .await,
    );
    assert_eq!(v_r["ready"], false);
    assert_eq!(v_r["blockers"][0]["code"], CODE_DRAFT_ENTRIES);

    assert_eq!(
        code(
            app.run(&stranger, co_a, "report.close_readiness", json!({ "period_id": mar_a }))
                .await
        ),
        "not_found"
    );

    // Company B is completely isolated from Company A's draft.
    let b_r = TestApp::ok(
        app.run(&owner, co_b, "report.close_readiness", json!({ "period_id": mar_b }))
            .await,
    );
    assert_eq!(b_r["ready"], true);
    assert_eq!(b_r["readiness_score"], 100);

    // Agent permissions & MCP tool exposure.
    let (read_agent, read_key) = app.agent(co_a, &owner, &[Permission::Read]).await;
    let (prep_agent, _) = app.agent(co_a, &owner, &[Permission::Prepare]).await;
    assert_eq!(
        code(
            app.run(
                &prep_agent,
                co_a,
                "report.close_readiness",
                json!({ "period_id": mar_a }),
            )
            .await
        ),
        "forbidden"
    );
    assert_eq!(
        code(
            app.run(
                &read_agent,
                co_b,
                "report.close_readiness",
                json!({ "period_id": mar_b }),
            )
            .await
        ),
        "forbidden"
    );

    let agent_r = TestApp::ok(
        app.run(
            &read_agent,
            co_a,
            "report.close_readiness",
            json!({ "period_id": mar_a }),
        )
        .await,
    );
    assert_eq!(agent_r["ready"], false);
    assert_eq!(agent_r["books_ok"], true);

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
        .find(|t| t["name"] == "get_close_readiness")
        .expect("get_close_readiness exposed over MCP");
    assert_eq!(tool["annotations"]["readOnlyHint"], true);
    assert_eq!(tool["inputSchema"]["required"], json!(["period_id"]));

    let call = mcp(
        &app,
        &read_key,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "report_close_readiness",
                "arguments": { "period_id": mar_a },
            }
        }),
    )
    .await;
    assert_eq!(call["result"]["structuredContent"]["period"]["id"], mar_a.to_string());
    assert_eq!(call["result"]["structuredContent"]["ready"], false);
    assert_eq!(call["result"]["structuredContent"]["books_ok"], true);
    assert_eq!(
        call["result"]["structuredContent"]["blockers"][0]["code"],
        CODE_DRAFT_ENTRIES
    );
}

/// Draft entries only block the period they belong to; clearing them unblocks
/// both `report.close_readiness` and `period.close`.
#[tokio::test]
async fn draft_entries_block_their_period_only_and_clearing_unblocks_close() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1000", "name": "Cash", "account_type": "asset", "sub_type": "cash" }),
    )
    .await;
    let rev = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "4000", "name": "Revenue", "account_type": "revenue", "sub_type": "income" }),
    )
    .await;

    let mar = create_period(&app, &owner, c, "March 2026", "2026-03-01", "2026-03-31").await;
    let apr = create_period(&app, &owner, c, "April 2026", "2026-04-01", "2026-04-30").await;

    let d1 = create_draft_entry(&app, &owner, c, mar, "2026-03-05", "Draft 1", cash, rev, 1_000).await;
    let d2 = create_draft_entry(&app, &owner, c, mar, "2026-03-20", "Draft 2", cash, rev, 2_000).await;

    let r_mar = TestApp::ok(
        app.run(&owner, c, "report.close_readiness", json!({ "period_id": mar }))
            .await,
    );
    assert_eq!(r_mar["ready"], false);
    assert_eq!(r_mar["books_ok"], true);
    assert_eq!(r_mar["readiness_score"], 75);
    assert_eq!(r_mar["blockers"][0]["code"], CODE_DRAFT_ENTRIES);
    assert_eq!(r_mar["blockers"][0]["count"], 2);
    assert_eq!(r_mar["blockers"][0]["title"], "2 draft journal entries in period");
    assert_eq!(r_mar["blockers"][0]["evidence"]["entries"].as_array().unwrap().len(), 2);

    // April has no drafts: ready = true, score = 100, closes cleanly.
    let r_apr = TestApp::ok(
        app.run(&owner, c, "report.close_readiness", json!({ "period_id": apr }))
            .await,
    );
    assert_eq!(r_apr["ready"], true);
    assert_eq!(r_apr["readiness_score"], 100);
    TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": apr })).await);

    // Posting one draft reduces count to 1; March still blocked.
    TestApp::ok(app.run(&owner, c, "journal.post", json!({ "id": d1 })).await);
    let r_mar_one = TestApp::ok(
        app.run(&owner, c, "report.close_readiness", json!({ "period_id": mar }))
            .await,
    );
    assert_eq!(r_mar_one["ready"], false);
    assert_eq!(r_mar_one["blockers"][0]["count"], 1);
    assert_eq!(r_mar_one["blockers"][0]["title"], "1 draft journal entry in period");
    assert_eq!(
        code(app.run(&owner, c, "period.close", json!({ "id": mar })).await),
        CODE_DRAFT_ENTRIES
    );

    // Deleting the remaining draft unblocks March.
    TestApp::ok(app.run(&owner, c, "journal.delete", json!({ "id": d2 })).await);
    let r_mar_clear = TestApp::ok(
        app.run(&owner, c, "report.close_readiness", json!({ "period_id": mar }))
            .await,
    );
    assert_eq!(r_mar_clear["ready"], true);
    // Posted d1 funded the unfed cash account, leaving only the warning-only `funded_accounts_have_feeds` (-5).
    assert_eq!(r_mar_clear["readiness_score"], 95);
    TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": mar })).await);
}

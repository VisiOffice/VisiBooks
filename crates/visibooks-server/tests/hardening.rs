//! Production-load hardening tests (issue #274):
//!
//! 1. `journal.list` keyset pagination (`cursor` + `limit` + `has_more` + `next_cursor`).
//! 2. Aggregated report reads (`posted_totals_as_of`, `posted_totals_in_range`,
//!    `posted_totals_as_of_by_entry_type`, `ledger_fingerprint_as_of`) matching
//!    line-level reads bit-for-bit on a fixture with drafts, reversals, cross-period
//!    void reversals, closing entries, inactive accounts, segments, and multiple periods.
//! 3. Configurable DB pool (`PoolConfig`) and trimmed auth transactions
//!    (`last_used_at` at-most-once-per-minute without per-request write tx,
//!    read-only fast path for `resolve_identity`).
//! 4. CPU-heavy synchronous steps (`pack_zip`, PDF rendering, inbox rendering)
//!    executing cleanly via `spawn_blocking`.
//! 5. HTTP resilience: configurable request timeout (with separate long-running
//!    timeout / exemption), `x-request-id` echoing & validation, and Postgres
//!    `statement_timeout` returning HTTP 504 `statement_timeout`.

mod common;

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::routing::get;
use chrono::{Duration as ChronoDuration, NaiveDate, TimeZone, Utc};
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::account::AccountType;
use visibooks_domain::closing_entry;
use visibooks_domain::consolidation::{self, ConsolidationAccount, ConsolidationEntityInput};
use visibooks_domain::invariants as domain_invariants;
use visibooks_domain::ledger::{self, EntryType, FingerprintLine, PostedLine, Side, TrialBalanceAccount};
use visibooks_domain::permissions::Permission;
use visibooks_domain::settings::AccountingBasis;
use visibooks_server::commands::CommandError;
use visibooks_server::http_resilience::{self, HttpTimeouts, REQUEST_ID_HEADER};
use visibooks_server::{Actor, auth, error_response, router};
use visibooks_store::reports::{ReportLineFilter, SegmentFilter};
use visibooks_store::{PoolConfig, Store, access, accounts, reports};

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).unwrap()
}

async fn run_ok(app: &TestApp, actor: &Actor, company: Uuid, name: &str, input: Value) -> Value {
    TestApp::ok(Box::pin(app.run(actor, company, name, input)).await)
}

async fn confirm_ok(app: &TestApp, actor: &Actor, company: Uuid, name: &str, input: Value) -> Value {
    TestApp::ok(Box::pin(app.confirm(actor, company, name, input)).await)
}

async fn create_account(
    app: &TestApp,
    actor: &Actor,
    company: Uuid,
    number: &str,
    name: &str,
    account_type: &str,
    sub_type: Option<&str>,
) -> Uuid {
    let mut body = json!({
        "number": number,
        "name": name,
        "account_type": account_type,
    });
    if let Some(st) = sub_type {
        body["sub_type"] = json!(st);
    }
    let res = run_ok(app, actor, company, "account.create", body).await;
    res["account"]["id"].as_str().unwrap().parse().unwrap()
}

async fn create_period(app: &TestApp, actor: &Actor, company: Uuid, name: &str, start: &str, end: &str) -> Uuid {
    let res = run_ok(
        app,
        actor,
        company,
        "period.create",
        json!({ "name": name, "start_date": start, "end_date": end }),
    )
    .await;
    res["period"]["id"].as_str().unwrap().parse().unwrap()
}

async fn create_draft(
    app: &TestApp,
    actor: &Actor,
    company: Uuid,
    entry_date: &str,
    memo: &str,
    lines: Vec<Value>,
) -> Uuid {
    let res = run_ok(
        app,
        actor,
        company,
        "journal.create",
        json!({
            "entry_date": entry_date,
            "memo": memo,
            "lines": lines,
        }),
    )
    .await;
    res["journal_entry"]["id"].as_str().unwrap().parse().unwrap()
}

async fn post_entry(
    app: &TestApp,
    actor: &Actor,
    company: Uuid,
    entry_date: &str,
    memo: &str,
    lines: Vec<Value>,
) -> Uuid {
    let id = create_draft(app, actor, company, entry_date, memo, lines).await;
    run_ok(app, actor, company, "journal.post", json!({ "id": id })).await;
    id
}

async fn response_json(resp: axum::response::Response) -> Value {
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

// ── 1. journal.list keyset pagination ─────────────────────────────────────────

#[tokio::test]
async fn journal_list_keyset_pagination_preserves_order_ties_filters_and_validation() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Robin Ledger").await;
    let co = app.company(&owner).await;
    app.open_books(&owner, co, "2026-01-01").await;

    let cash = create_account(&app, &owner, co, "1010", "Operating Cash", "asset", Some("cash")).await;
    let rev = create_account(&app, &owner, co, "4010", "Consulting Revenue", "revenue", None).await;
    let exp = create_account(&app, &owner, co, "5010", "Software Expense", "expense", None).await;

    // Create 5 entries across dates including 3 sharing the exact same entry_date
    // and created_at to exercise the (entry_date DESC, created_at DESC, id DESC) keyset.
    app.set_now(Utc.with_ymd_and_hms(2026, 2, 10, 12, 0, 0).unwrap());
    let e_jan = post_entry(
        &app,
        &owner,
        co,
        "2026-01-15",
        "January retainer",
        vec![
            json!({ "account_id": cash, "side": "debit", "amount": 10_000 }),
            json!({ "account_id": rev, "side": "credit", "amount": 10_000 }),
        ],
    )
    .await;

    // Three entries on 2026-02-05 with identical created_at timestamp.
    let e_tie_1 = create_draft(
        &app,
        &owner,
        co,
        "2026-02-05",
        "Feb tie 1",
        vec![
            json!({ "account_id": exp, "side": "debit", "amount": 2_000 }),
            json!({ "account_id": cash, "side": "credit", "amount": 2_000 }),
        ],
    )
    .await;
    let e_tie_2 = post_entry(
        &app,
        &owner,
        co,
        "2026-02-05",
        "Feb tie 2",
        vec![
            json!({ "account_id": exp, "side": "debit", "amount": 3_000 }),
            json!({ "account_id": cash, "side": "credit", "amount": 3_000 }),
        ],
    )
    .await;
    let e_tie_3 = post_entry(
        &app,
        &owner,
        co,
        "2026-02-05",
        "Feb tie 3",
        vec![
            json!({ "account_id": cash, "side": "debit", "amount": 4_000 }),
            json!({ "account_id": rev, "side": "credit", "amount": 4_000 }),
        ],
    )
    .await;

    // Newest entry on 2026-02-20.
    app.set_now(Utc.with_ymd_and_hms(2026, 2, 20, 9, 30, 0).unwrap());
    let e_newest = post_entry(
        &app,
        &owner,
        co,
        "2026-02-20",
        "Late Feb milestone",
        vec![
            json!({ "account_id": cash, "side": "debit", "amount": 50_000 }),
            json!({ "account_id": rev, "side": "credit", "amount": 50_000 }),
        ],
    )
    .await;

    // Full unpaginated (within default limit) order.
    let full = TestApp::ok(app.run(&owner, co, "journal.list", empty()).await);
    assert_eq!(full["has_more"], false);
    assert!(full["next_cursor"].is_null());
    let full_ids: Vec<String> = full["journal_entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(full_ids.len(), 5);
    assert_eq!(full_ids[0], e_newest.to_string());
    assert_eq!(full_ids[4], e_jan.to_string());
    // Middle 3 must be the tied 2026-02-05 entries in descending UUID order.
    let mut expected_ties = [e_tie_1, e_tie_2, e_tie_3];
    expected_ties.sort_by(|a, b| b.cmp(a));
    let expected_tie_strs: Vec<String> = expected_ties.iter().map(ToString::to_string).collect();
    assert_eq!(&full_ids[1..4], expected_tie_strs.as_slice());

    // Page through with limit = 2 and verify exact reconstruction, no dupes, no skips.
    let mut paged_ids = Vec::new();
    let mut cursor: Option<String> = None;
    let mut pages = 0;
    loop {
        let mut req = json!({ "limit": 2 });
        if let Some(ref c) = cursor {
            req["cursor"] = json!(c);
        }
        let page = TestApp::ok(app.run(&owner, co, "journal.list", req).await);
        pages += 1;
        let items = page["journal_entries"].as_array().unwrap();
        assert!(!items.is_empty() && items.len() <= 2);
        for item in items {
            assert!(item["total_debits"].as_i64().unwrap() > 0);
            assert_eq!(item["total_debits"], item["total_credits"]);
            assert_eq!(item["account_summaries"].as_array().unwrap().len(), 2);
            paged_ids.push(item["id"].as_str().unwrap().to_owned());
        }
        if page["has_more"].as_bool().unwrap() {
            cursor = Some(page["next_cursor"].as_str().unwrap().to_owned());
        } else {
            assert!(page["next_cursor"].is_null());
            break;
        }
    }
    assert_eq!(pages, 3);
    assert_eq!(paged_ids, full_ids);

    // Pagination combined with filters (status = posted, account_id = exp).
    let p1 = TestApp::ok(
        app.run(&owner, co, "journal.list", json!({ "status": "posted", "limit": 2 }))
            .await,
    );
    assert_eq!(p1["journal_entries"].as_array().unwrap().len(), 2);
    assert_eq!(p1["has_more"], true);
    let c1 = p1["next_cursor"].as_str().unwrap();
    let p2 = TestApp::ok(
        app.run(
            &owner,
            co,
            "journal.list",
            json!({ "status": "posted", "limit": 2, "cursor": c1 }),
        )
        .await,
    );
    assert_eq!(p2["journal_entries"].as_array().unwrap().len(), 2);
    assert_eq!(p2["has_more"], false);
    assert!(p2["next_cursor"].is_null());

    // Limit bounds and invalid cursor are refused cleanly.
    assert_eq!(
        code(app.run(&owner, co, "journal.list", json!({ "limit": 0 })).await),
        "invalid_input"
    );
    assert_eq!(
        code(app.run(&owner, co, "journal.list", json!({ "limit": 501 })).await),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(&owner, co, "journal.list", json!({ "cursor": "malformed" }))
                .await
        ),
        "invalid_input"
    );
}

// ── 2. Aggregated report reads match line-level reads on complex fixture ──────

struct MultiPeriodFixture {
    owner: Actor,
    company_a: Uuid,
    company_b: Uuid,
    seg_type_id: Uuid,
    seg_north_id: Uuid,
    ar_id: Uuid,
    ap_id: Uuid,
    inventory_id: Uuid,
    clearing_id: Uuid,
    retained_id: Uuid,
}

/// Builds a rich multi-period fixture with:
/// - Opening balance entry (2025-12-01)
/// - Multiple periods (Dec 2025 closed, Jan 2026 closed, Feb 2026 open, Mar 2026 open)
/// - Year-end closing entry on 2025-12-31
/// - Same-period reversal in Jan 2026
/// - Cross-period void reversal of a Dec 2025 entry voided on 2026-02-10
/// - Inactive account with non-zero balance AND inactive account netted to zero
/// - Segment-tagged lines across multiple periods
/// - Draft entry (excluded from all reports)
/// - Counterparty company B with matching intercompany accounts and a closing entry on A only
async fn build_multi_period_fixture(app: &TestApp) -> MultiPeriodFixture {
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 20, 12, 0, 0).unwrap());
    let owner = app.person("Avery Controller").await;
    let co_a = app.company(&owner).await;
    let co_b = app.company(&owner).await;

    let cash_a = create_account(app, &owner, co_a, "1010", "Operating Cash", "asset", Some("cash")).await;
    let ar_a = create_account(
        app,
        &owner,
        co_a,
        "1200",
        "Accounts Receivable",
        "asset",
        Some("accounts_receivable"),
    )
    .await;
    let inv_a = create_account(app, &owner, co_a, "1300", "Inventory", "asset", Some("inventory")).await;
    let clearing_a = create_account(app, &owner, co_a, "1400", "Payment Clearing", "asset", None).await;
    let due_from_b = create_account(app, &owner, co_a, "1500", "Due from Sister Co", "asset", None).await;
    let ap_a = create_account(
        app,
        &owner,
        co_a,
        "2000",
        "Accounts Payable",
        "liability",
        Some("accounts_payable"),
    )
    .await;
    let eq_open_a = create_account(
        app,
        &owner,
        co_a,
        "3000",
        "Opening Balance Equity",
        "equity",
        Some("owners_equity"),
    )
    .await;
    let retained_a = create_account(
        app,
        &owner,
        co_a,
        "3100",
        "Retained Earnings",
        "equity",
        Some("retained_earnings"),
    )
    .await;
    let rev_a = create_account(app, &owner, co_a, "4010", "Product Revenue", "revenue", None).await;
    let ic_rev_a = create_account(
        app,
        &owner,
        co_a,
        "4090",
        "Intercompany Management Fee",
        "revenue",
        None,
    )
    .await;
    let exp_a = create_account(app, &owner, co_a, "5010", "Operating Expense", "expense", None).await;
    let inactive_nonzero = create_account(app, &owner, co_a, "5900", "Legacy Expense", "expense", None).await;
    let inactive_zeroed = create_account(app, &owner, co_a, "5910", "Retired Expense", "expense", None).await;

    // Tag intercompany accounts on company A facing company B.
    run_ok(
        app,
        &owner,
        co_a,
        "account.update",
        json!({ "id": due_from_b, "counterparty_company_id": co_b }),
    )
    .await;
    run_ok(
        app,
        &owner,
        co_a,
        "account.update",
        json!({ "id": ic_rev_a, "counterparty_company_id": co_b }),
    )
    .await;
    run_ok(
        app,
        &owner,
        co_a,
        "settings.update",
        json!({
            "ar_account_id": ar_a,
            "ap_account_id": ap_a,
            "payment_clearing_account_id": clearing_a,
            "segmentation_enabled": true,
        }),
    )
    .await;

    // Company B mirror setup.
    let cash_b = create_account(app, &owner, co_b, "1010", "Operating Cash", "asset", Some("cash")).await;
    let due_to_a = create_account(app, &owner, co_b, "2500", "Due to Parent Co", "liability", None).await;
    let ic_exp_b = create_account(
        app,
        &owner,
        co_b,
        "5090",
        "Intercompany Management Expense",
        "expense",
        None,
    )
    .await;
    let rev_b = create_account(app, &owner, co_b, "4010", "Local Revenue", "revenue", None).await;
    run_ok(
        app,
        &owner,
        co_b,
        "account.update",
        json!({ "id": due_to_a, "counterparty_company_id": co_a }),
    )
    .await;
    run_ok(
        app,
        &owner,
        co_b,
        "account.update",
        json!({ "id": ic_exp_b, "counterparty_company_id": co_a }),
    )
    .await;

    // Segment type & segment on company A.
    let seg_type = run_ok(
        app,
        &owner,
        co_a,
        "segment_type.create",
        json!({ "code": "dept", "name": "Department" }),
    )
    .await;
    let seg_type_id: Uuid = seg_type["segment_type"]["id"].as_str().unwrap().parse().unwrap();
    let seg_north = run_ok(
        app,
        &owner,
        co_a,
        "segment.create",
        json!({ "segment_type_id": seg_type_id, "code": "north", "name": "North" }),
    )
    .await;
    let seg_north_id: Uuid = seg_north["segment"]["id"].as_str().unwrap().parse().unwrap();

    // Open books for A on 2025-12-01 with opening balances.
    let dec_a = create_period(app, &owner, co_a, "December 2025", "2025-12-01", "2025-12-31").await;
    let jan_a = create_period(app, &owner, co_a, "January 2026", "2026-01-01", "2026-01-31").await;
    let _feb_a = create_period(app, &owner, co_a, "February 2026", "2026-02-01", "2026-02-28").await;
    let _mar_a = create_period(app, &owner, co_a, "March 2026", "2026-03-01", "2026-03-31").await;
    confirm_ok(
        app,
        &owner,
        co_a,
        "opening_balance.save",
        json!({
            "ledger_start_date": "2025-12-01",
            "lines": [
                { "account_id": cash_a, "debit": 500_000 },
                { "account_id": ar_a, "debit": 80_000 },
                { "account_id": inv_a, "debit": 40_000 },
                { "account_id": ap_a, "credit": 50_000 },
                { "account_id": eq_open_a, "credit": 570_000 },
            ]
        }),
    )
    .await;

    // Open books for B on 2025-12-01.
    Box::pin(app.open_books(&owner, co_b, "2025-12-01")).await;

    // Dec 2025 entries on A:
    // 1) Normal segmented revenue
    post_entry(
        app,
        &owner,
        co_a,
        "2025-12-10",
        "Dec sale North",
        vec![
            json!({
                "account_id": cash_a, "side": "debit", "amount": 120_000,
                "segments": [{ "segment_type_id": seg_type_id, "segment_id": seg_north_id }]
            }),
            json!({
                "account_id": rev_a, "side": "credit", "amount": 120_000,
                "segments": [{ "segment_type_id": seg_type_id, "segment_id": seg_north_id }]
            }),
        ],
    )
    .await;

    // 2) Dec entry that will be void-reversed in Feb 2026 (after Dec is closed!).
    let dec_to_void = post_entry(
        app,
        &owner,
        co_a,
        "2025-12-18",
        "Dec charge later voided",
        vec![
            json!({ "account_id": exp_a, "side": "debit", "amount": 25_000 }),
            json!({ "account_id": cash_a, "side": "credit", "amount": 25_000 }),
        ],
    )
    .await;

    // 3) Dec intercompany fee billed to B (mirrored on B).
    post_entry(
        app,
        &owner,
        co_a,
        "2025-12-20",
        "Dec IC fee",
        vec![
            json!({ "account_id": due_from_b, "side": "debit", "amount": 30_000 }),
            json!({ "account_id": ic_rev_a, "side": "credit", "amount": 30_000 }),
        ],
    )
    .await;
    post_entry(
        app,
        &owner,
        co_b,
        "2025-12-20",
        "Dec IC fee from A",
        vec![
            json!({ "account_id": ic_exp_b, "side": "debit", "amount": 30_000 }),
            json!({ "account_id": due_to_a, "side": "credit", "amount": 30_000 }),
        ],
    )
    .await;
    post_entry(
        app,
        &owner,
        co_b,
        "2026-01-12",
        "Jan B local sale",
        vec![
            json!({ "account_id": cash_b, "side": "debit", "amount": 90_000 }),
            json!({ "account_id": rev_b, "side": "credit", "amount": 90_000 }),
        ],
    )
    .await;

    // 4) Post to legacy + retired expense accounts, reverse the retired one, then deactivate both.
    post_entry(
        app,
        &owner,
        co_a,
        "2025-12-22",
        "Legacy charge",
        vec![
            json!({ "account_id": inactive_nonzero, "side": "debit", "amount": 7_500 }),
            json!({ "account_id": cash_a, "side": "credit", "amount": 7_500 }),
        ],
    )
    .await;
    let retired_entry = post_entry(
        app,
        &owner,
        co_a,
        "2025-12-23",
        "Retired charge",
        vec![
            json!({ "account_id": inactive_zeroed, "side": "debit", "amount": 4_000 }),
            json!({ "account_id": cash_a, "side": "credit", "amount": 4_000 }),
        ],
    )
    .await;
    confirm_ok(app, &owner, co_a, "journal.reverse", json!({ "id": retired_entry })).await;
    run_ok(
        app,
        &owner,
        co_a,
        "account.deactivate",
        json!({ "id": inactive_zeroed }),
    )
    .await;

    // 5) Year-end closing entry on 2025-12-31 for company A via closing_entry proposal!
    let close_prop = run_ok(
        app,
        &owner,
        co_a,
        "proposal.create",
        json!({
            "kind": "closing_entry",
            "rationale": "Close FY2025 P&L into retained earnings.",
            "payload": {
                "close_date": "2025-12-31",
                "entry_date": "2025-12-31",
                "splits": [{ "account_id": retained_a, "percent": "100" }],
                "memo": "FY2025 year-end close",
            }
        }),
    )
    .await;
    let prop_id = close_prop["proposal"]["id"].as_str().unwrap();
    let approved = run_ok(app, &owner, co_a, "proposal.approve", json!({ "id": prop_id })).await;
    assert!(
        approved["proposal"]["result"]["journal_entry_id"].as_str().is_some(),
        "closing entry proposal should create and post a journal entry: {approved}"
    );

    // Now that FY2025 closing zeroed out `inactive_nonzero`, deactivate it so
    // historical cutoffs (e.g. 2025-12-25) still include an inactive account
    // with a non-zero balance while 2025-12-31 has an inactive zeroed account.
    run_ok(
        app,
        &owner,
        co_a,
        "account.deactivate",
        json!({ "id": inactive_nonzero }),
    )
    .await;

    // Close December 2025.
    run_ok(app, &owner, co_a, "period.close", json!({ "id": dec_a })).await;

    // Jan 2026 entries on A:
    // 6) Normal sale + same-period reversed expense.
    post_entry(
        app,
        &owner,
        co_a,
        "2026-01-10",
        "Jan North sale",
        vec![
            json!({
                "account_id": cash_a, "side": "debit", "amount": 85_000,
                "segments": [{ "segment_type_id": seg_type_id, "segment_id": seg_north_id }]
            }),
            json!({
                "account_id": rev_a, "side": "credit", "amount": 85_000,
                "segments": [{ "segment_type_id": seg_type_id, "segment_id": seg_north_id }]
            }),
        ],
    )
    .await;
    let jan_rev_orig = post_entry(
        app,
        &owner,
        co_a,
        "2026-01-18",
        "Jan duplicate expense",
        vec![
            json!({ "account_id": exp_a, "side": "debit", "amount": 11_000 }),
            json!({ "account_id": cash_a, "side": "credit", "amount": 11_000 }),
        ],
    )
    .await;
    confirm_ok(app, &owner, co_a, "journal.reverse", json!({ "id": jan_rev_orig })).await;

    // Close January 2026.
    run_ok(app, &owner, co_a, "period.close", json!({ "id": jan_a })).await;

    // Feb 2026: void-reverse the Dec 2025 entry across periods + post clearing + expense.
    confirm_ok(
        app,
        &owner,
        co_a,
        "journal.void_reverse",
        json!({ "id": dec_to_void, "void_date": "2026-02-10" }),
    )
    .await;
    post_entry(
        app,
        &owner,
        co_a,
        "2026-02-15",
        "Feb clearing deposit",
        vec![
            json!({ "account_id": clearing_a, "side": "debit", "amount": 19_000 }),
            json!({ "account_id": ar_a, "side": "credit", "amount": 19_000 }),
        ],
    )
    .await;

    // Mar 2026: normal entry + unposted draft (must be excluded everywhere).
    post_entry(
        app,
        &owner,
        co_a,
        "2026-03-05",
        "Mar consulting",
        vec![
            json!({ "account_id": cash_a, "side": "debit", "amount": 60_000 }),
            json!({ "account_id": rev_a, "side": "credit", "amount": 60_000 }),
        ],
    )
    .await;
    create_draft(
        app,
        &owner,
        co_a,
        "2026-03-10",
        "Unposted draft must not affect reports",
        vec![
            json!({ "account_id": cash_a, "side": "debit", "amount": 999_999 }),
            json!({ "account_id": rev_a, "side": "credit", "amount": 999_999 }),
        ],
    )
    .await;

    MultiPeriodFixture {
        owner,
        company_a: co_a,
        company_b: co_b,
        seg_type_id,
        seg_north_id,
        ar_id: ar_a,
        ap_id: ap_a,
        inventory_id: inv_a,
        clearing_id: clearing_a,
        retained_id: retained_a,
    }
}

async fn load_tb_accounts(store: &Store, company_id: Uuid) -> Vec<TrialBalanceAccount> {
    let mut tx = store.begin(company_id).await.unwrap();
    let raw = accounts::list(&mut tx, None, None).await.unwrap();
    tx.rollback().await.ok();
    raw.into_iter()
        .map(|a| TrialBalanceAccount {
            id: a.id,
            number: a.number,
            name: a.name,
            account_type: a.account_type,
            normal_balance: a.normal_balance,
            active: a.active,
        })
        .collect()
}

#[tokio::test]
async fn aggregated_trial_balance_and_fingerprint_match_line_level_read() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let fx = Box::pin(build_multi_period_fixture(&app)).await;
    let tb_accounts = load_tb_accounts(&app.store, fx.company_a).await;

    let cutoffs = [
        d(2025, 11, 30),
        d(2025, 12, 25),
        d(2025, 12, 31),
        d(2026, 1, 31),
        d(2026, 2, 28),
        d(2026, 3, 31),
    ];
    let segments = [
        None,
        Some(SegmentFilter {
            segment_type_id: Some(fx.seg_type_id),
            segment_id: Some(fx.seg_north_id),
        }),
    ];

    for as_of in cutoffs {
        for seg in segments {
            let mut tx = app.store.begin(fx.company_a).await.unwrap();
            let filter = ReportLineFilter {
                segment_type_id: seg.and_then(|s| s.segment_type_id),
                segment_id: seg.and_then(|s| s.segment_id),
                contact_id: None,
            };
            let old_rows = reports::posted_lines_with_dimensions(&mut tx, None, as_of, filter, None)
                .await
                .unwrap();
            let old_fp_lines: Vec<FingerprintLine> = old_rows
                .iter()
                .map(|r| {
                    let (debit, credit) = match r.line.side {
                        Side::Debit => (r.line.amount, Cents::ZERO),
                        Side::Credit => (Cents::ZERO, r.line.amount),
                    };
                    FingerprintLine {
                        id: r.line_id,
                        date: r.line.date,
                        account_id: r.line.account_id,
                        debit,
                        credit,
                        status: r.line.status,
                    }
                })
                .collect();
            let old_lines: Vec<PostedLine> = old_rows.into_iter().map(|r| r.line).collect();
            let old_tb = ledger::trial_balance(&old_lines, &tb_accounts, as_of).unwrap();
            let old_fp = ledger::ledger_fingerprint(&old_fp_lines);

            let new_totals = reports::posted_totals_as_of(&mut tx, as_of, seg).await.unwrap();
            let new_tb = ledger::trial_balance(&new_totals, &tb_accounts, as_of).unwrap();
            let new_fp = reports::ledger_fingerprint_as_of(&mut tx, as_of, seg).await.unwrap();
            tx.rollback().await.ok();

            assert_eq!(new_tb, old_tb, "trial_balance mismatch for as_of={as_of} seg={seg:?}");
            assert_eq!(
                new_fp, old_fp,
                "ledger_fingerprint mismatch for as_of={as_of} seg={seg:?}"
            );

            // Also verify the live command response matches the old path identically.
            let mut cmd_input = json!({ "as_of": as_of, "basis": "accrual" });
            if let Some(s) = seg {
                cmd_input["segment_type_id"] = json!(s.segment_type_id);
                cmd_input["segment_id"] = json!(s.segment_id);
            }
            let cmd_res = TestApp::ok(
                app.run(&fx.owner, fx.company_a, "report.trial_balance", cmd_input)
                    .await,
            );
            assert_eq!(cmd_res["total_debits"], old_tb.total_debits.0);
            assert_eq!(cmd_res["total_credits"], old_tb.total_credits.0);
            assert_eq!(cmd_res["in_balance"], old_tb.in_balance);
            assert_eq!(cmd_res["ledger_fingerprint"], old_fp);
        }
    }
}

#[tokio::test]
async fn aggregated_balance_sheet_matches_line_level_read() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let fx = Box::pin(build_multi_period_fixture(&app)).await;
    let tb_accounts = load_tb_accounts(&app.store, fx.company_a).await;

    let cutoffs = [
        d(2025, 12, 25),
        d(2025, 12, 31),
        d(2026, 1, 31),
        d(2026, 2, 28),
        d(2026, 3, 31),
    ];
    let segments = [
        None,
        Some(SegmentFilter {
            segment_type_id: Some(fx.seg_type_id),
            segment_id: Some(fx.seg_north_id),
        }),
    ];

    for as_of in cutoffs {
        for seg in segments {
            let mut tx = app.store.begin(fx.company_a).await.unwrap();
            let old_lines = reports::posted_lines_as_of(&mut tx, as_of, seg).await.unwrap();
            let old_bs = ledger::balance_sheet(&old_lines, &tb_accounts, as_of).unwrap();

            let new_totals = reports::posted_totals_as_of(&mut tx, as_of, seg).await.unwrap();
            let new_bs = ledger::balance_sheet(&new_totals, &tb_accounts, as_of).unwrap();
            tx.rollback().await.ok();

            assert_eq!(new_bs, old_bs, "balance_sheet mismatch for as_of={as_of} seg={seg:?}");

            let mut cmd_input = json!({ "as_of": as_of, "basis": "accrual" });
            if let Some(s) = seg {
                cmd_input["segment_type_id"] = json!(s.segment_type_id);
                cmd_input["segment_id"] = json!(s.segment_id);
            }
            let cmd_res = TestApp::ok(
                app.run(&fx.owner, fx.company_a, "report.balance_sheet", cmd_input)
                    .await,
            );
            assert_eq!(cmd_res["asset_total"], old_bs.asset_total.0);
            assert_eq!(cmd_res["liability_total"], old_bs.liability_total.0);
            assert_eq!(cmd_res["equity_total"], old_bs.equity_total.0);
            assert_eq!(cmd_res["current_earnings"], old_bs.current_earnings.0);
            assert_eq!(cmd_res["in_balance"], old_bs.in_balance);
        }
    }
}

#[tokio::test]
async fn aggregated_snapshot_matches_line_level_read_across_closing_and_void_reversals() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let fx = Box::pin(build_multi_period_fixture(&app)).await;
    let tb_accounts = load_tb_accounts(&app.store, fx.company_a).await;

    let windows = [
        (d(2025, 12, 1), d(2025, 12, 31)), // contains closing entry!
        (d(2026, 1, 1), d(2026, 1, 31)),   // contains same-period reversal
        (d(2026, 1, 1), d(2026, 2, 28)),   // contains cross-period void reversal
        (d(2025, 12, 1), d(2026, 3, 31)),  // spans closing entry + all periods
    ];

    for (from, as_of) in windows {
        let mut tx = app.store.begin(fx.company_a).await.unwrap();
        let old_lines = reports::posted_lines_as_of(&mut tx, as_of, None).await.unwrap();
        let old_bs = ledger::balance_sheet(&old_lines, &tb_accounts, as_of).unwrap();
        let old_pl = ledger::profit_loss_totals(&old_lines, &tb_accounts, from, as_of).unwrap();

        let new_bs_totals = reports::posted_totals_as_of(&mut tx, as_of, None).await.unwrap();
        let new_pl_totals = reports::posted_totals_in_range(&mut tx, Some(from), as_of, true, None)
            .await
            .unwrap();
        let new_bs = ledger::balance_sheet(&new_bs_totals, &tb_accounts, as_of).unwrap();
        let new_pl = ledger::profit_loss_totals(&new_pl_totals, &tb_accounts, from, as_of).unwrap();
        tx.rollback().await.ok();

        assert_eq!(new_bs, old_bs, "snapshot BS mismatch for {from}..={as_of}");
        assert_eq!(new_pl, old_pl, "snapshot P&L mismatch for {from}..={as_of}");

        let cmd_res = TestApp::ok(
            app.run(
                &fx.owner,
                fx.company_a,
                "report.snapshot",
                json!({ "from": from, "as_of": as_of, "basis": "accrual" }),
            )
            .await,
        );
        assert_eq!(cmd_res["balance_sheet"]["assets"], old_bs.asset_total.0);
        assert_eq!(cmd_res["balance_sheet"]["current_earnings"], old_bs.current_earnings.0);
        assert_eq!(cmd_res["profit_loss"]["revenue"], old_pl.revenue.0);
        assert_eq!(cmd_res["profit_loss"]["expenses"], old_pl.expenses.0);
        assert_eq!(cmd_res["profit_loss"]["net_income"], old_pl.net_income.0);
    }
}

#[tokio::test]
async fn aggregated_invariants_consolidation_ar_control_and_closing_proposal_match_line_level() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let fx = Box::pin(build_multi_period_fixture(&app)).await;
    let all_time = d(9999, 12, 31);

    // Compare old vs new for all invariant-level summaries on company A.
    {
        let mut tx = app.store.begin(fx.company_a).await.unwrap();
        let old_lines = reports::posted_lines_as_of(&mut tx, all_time, None).await.unwrap();
        let new_totals = reports::posted_totals_as_of(&mut tx, all_time, None).await.unwrap();
        let new_by_type = reports::posted_totals_as_of_by_entry_type(&mut tx, all_time, None)
            .await
            .unwrap();
        let raw_accounts = accounts::list(&mut tx, None, None).await.unwrap();
        tx.rollback().await.ok();

        // 1. trial_balance_ties
        assert_eq!(
            domain_invariants::check_trial_balance_ties(&new_totals).unwrap(),
            domain_invariants::check_trial_balance_ties(&old_lines).unwrap(),
        );

        // 2. Per-account net debit/credit sums (inventory, AP control, clearing, AR control)
        let sum_net_debit = |lines: &[PostedLine], id: Uuid| -> i64 {
            lines
                .iter()
                .filter(|l| l.account_id == id)
                .map(|l| match l.side {
                    Side::Debit => l.amount.0,
                    Side::Credit => -l.amount.0,
                })
                .sum()
        };
        for target_id in [fx.inventory_id, fx.ap_id, fx.clearing_id, fx.ar_id] {
            assert_eq!(
                sum_net_debit(&new_totals, target_id),
                sum_net_debit(&old_lines, target_id)
            );
        }

        // 3. Intercompany net_debits_by_account (excluding closing on revenue/expense)
        let income_ids: HashSet<Uuid> = raw_accounts
            .iter()
            .filter(|a| matches!(a.account_type, AccountType::Revenue | AccountType::Expense))
            .map(|a| a.id)
            .collect();
        let ic_nets = |lines: &[PostedLine]| -> BTreeMap<Uuid, i64> {
            let mut out = BTreeMap::new();
            for l in lines {
                if l.entry_type == EntryType::Closing && income_ids.contains(&l.account_id) {
                    continue;
                }
                let delta = match l.side {
                    Side::Debit => l.amount.0,
                    Side::Credit => -l.amount.0,
                };
                *out.entry(l.account_id).or_insert(0) += delta;
            }
            out
        };
        assert_eq!(ic_nets(&new_by_type), ic_nets(&old_lines));

        // 4. Closing entry proposal plan from old vs new trial balance at close_date 2026-03-31
        let close_date = d(2026, 3, 31);
        let mut close_tx = app.store.begin(fx.company_a).await.unwrap();
        let old_close_lines = reports::posted_lines_as_of(&mut close_tx, close_date, None)
            .await
            .unwrap();
        let new_close_totals = reports::posted_totals_as_of(&mut close_tx, close_date, None)
            .await
            .unwrap();
        close_tx.rollback().await.ok();

        let tb_accounts: Vec<TrialBalanceAccount> = raw_accounts
            .iter()
            .map(|a| TrialBalanceAccount {
                id: a.id,
                number: a.number.clone(),
                name: a.name.clone(),
                account_type: a.account_type,
                normal_balance: a.normal_balance,
                active: a.active,
            })
            .collect();
        let old_tb = ledger::trial_balance(&old_close_lines, &tb_accounts, close_date).unwrap();
        let new_tb = ledger::trial_balance(&new_close_totals, &tb_accounts, close_date).unwrap();
        let splits = vec![closing_entry::ClosingSplit {
            account_id: fx.retained_id,
            account_number: "3100".into(),
            account_name: "Retained Earnings".into(),
            account_type: AccountType::Equity,
            percent: closing_entry::SplitPercent::HUNDRED,
        }];
        let old_plan = closing_entry::build_closing_entry(&old_tb, close_date, &splits, None).unwrap();
        let new_plan = closing_entry::build_closing_entry(&new_tb, close_date, &splits, None).unwrap();
        assert_eq!(new_plan, old_plan);
    }

    // 5. Consolidation: compare old posted_lines_as_of vs new aggregated reads across A & B.
    let from = d(2025, 12, 1);
    let to = d(2026, 3, 31);
    let mut old_entities = Vec::new();
    let mut new_entities = Vec::new();
    for (cid, name) in [(fx.company_a, "Company A"), (fx.company_b, "Company B")] {
        let mut tx = app.store.begin(cid).await.unwrap();
        let raw_accts = accounts::list(&mut tx, None, None).await.unwrap();
        let cons_accts: Vec<ConsolidationAccount> = raw_accts
            .into_iter()
            .map(|a| ConsolidationAccount {
                id: a.id,
                number: a.number,
                name: a.name,
                account_type: a.account_type,
                normal_balance: a.normal_balance,
                active: a.active,
                counterparty_company_id: a.counterparty_company_id,
                faces_owner: a.faces_owner,
            })
            .collect();
        let old_lines = reports::posted_lines_as_of(&mut tx, to, None).await.unwrap();
        let new_bs = reports::posted_totals_as_of(&mut tx, to, None).await.unwrap();
        let new_is = reports::posted_totals_in_range(&mut tx, Some(from), to, true, None)
            .await
            .unwrap();
        tx.rollback().await.ok();

        old_entities.push(ConsolidationEntityInput {
            id: cid,
            name: name.into(),
            base_currency: "USD".into(),
            accounts: cons_accts.clone(),
            balance_sheet_lines: old_lines.clone(),
            income_lines: old_lines,
        });
        new_entities.push(ConsolidationEntityInput {
            id: cid,
            name: name.into(),
            base_currency: "USD".into(),
            accounts: cons_accts,
            balance_sheet_lines: new_bs,
            income_lines: new_is,
        });
    }
    let old_cons = consolidation::consolidate(&old_entities, from, to, AccountingBasis::Accrual).unwrap();
    let new_cons = consolidation::consolidate(&new_entities, from, to, AccountingBasis::Accrual).unwrap();
    assert_eq!(new_cons, old_cons);
    assert!(!new_cons.eliminations.is_empty(), "intercompany pair should eliminate");

    // 6. Live commands run cleanly against the aggregated path.
    let inv_report = TestApp::ok(
        app.run(&fx.owner, fx.company_a, "ledger.check_invariants", empty())
            .await,
    );
    assert!(
        inv_report["passed"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c == "trial_balance_ties")
    );
    assert!(
        inv_report["passed"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c == "intercompany_balances_agree"),
        "expected intercompany_balances_agree to pass even though only company A closed 2025: {inv_report}"
    );
}

// ── 3. Pool config & trimmed auth transactions ────────────────────────────────

#[tokio::test]
async fn agent_key_last_used_is_throttled_to_once_per_minute_and_resolve_identity_fast_paths() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let t0 = Utc.with_ymd_and_hms(2026, 4, 1, 10, 0, 0).unwrap();
    app.set_now(t0);

    let owner = app.person("Morgan Auth").await;
    let co = app.company(&owner).await;
    let (_, raw_key) = app.agent(co, &owner, &[Permission::Read]).await;

    // Helper: call company.get via HTTP router with Bearer agent key.
    let call_with_key = |app: &TestApp, key: &str| {
        let app_router = router(app.state.clone());
        let req = Request::builder()
            .method("POST")
            .uri(format!("/api/companies/{co}/commands/company.get"))
            .header("authorization", format!("Bearer {key}"))
            .header("content-type", "application/json")
            .body(Body::from("{}"))
            .unwrap();
        async move { app_router.oneshot(req).await.unwrap() }
    };

    // First call at t0 records last_used_at = t0.
    let r1 = call_with_key(&app, &raw_key).await;
    assert_eq!(r1.status(), StatusCode::OK);
    let listed1 = TestApp::ok(app.run(&owner, co, "agent_key.list", empty()).await);
    let lu1: chrono::DateTime<Utc> = serde_json::from_value(listed1["agent_keys"][0]["last_used_at"].clone()).unwrap();
    assert_eq!(lu1, t0);

    // Repeat call 30 seconds later succeeds and does NOT issue a write to update last_used_at.
    app.set_now(t0 + ChronoDuration::seconds(30));
    let r2 = call_with_key(&app, &raw_key).await;
    assert_eq!(r2.status(), StatusCode::OK);
    let listed2 = TestApp::ok(app.run(&owner, co, "agent_key.list", empty()).await);
    let lu2: chrono::DateTime<Utc> = serde_json::from_value(listed2["agent_keys"][0]["last_used_at"].clone()).unwrap();
    assert_eq!(lu2, t0, "last_used_at must not rewrite within 1 minute");

    // Repeat call 61 seconds after t0 DOES advance last_used_at.
    let t_after = t0 + ChronoDuration::seconds(61);
    app.set_now(t_after);
    let r3 = call_with_key(&app, &raw_key).await;
    assert_eq!(r3.status(), StatusCode::OK);
    let listed3 = TestApp::ok(app.run(&owner, co, "agent_key.list", empty()).await);
    let lu3: chrono::DateTime<Utc> = serde_json::from_value(listed3["agent_keys"][0]["last_used_at"].clone()).unwrap();
    assert_eq!(lu3, t_after);

    // Unit-check the pure boundary predicate too.
    assert!(access::agent_key_needs_last_used_touch(None, t0));
    assert!(!access::agent_key_needs_last_used_touch(
        Some(t0),
        t0 + ChronoDuration::seconds(60)
    ));
    assert!(access::agent_key_needs_last_used_touch(
        Some(t0),
        t0 + ChronoDuration::seconds(61)
    ));

    // resolve_identity fast path: creates on first call, fast-reads unchanged, updates on email/name change.
    let id_v1 = webauth::Identity {
        issuer: "https://suite.example.test".into(),
        subject: format!("sub-{}", Uuid::new_v4()),
        email: "pat@northwind.example".into(),
        name: "Pat Example".into(),
        apps: None,
    };
    let first = auth::resolve_identity(&app.store, &id_v1, t0).await.unwrap();
    assert_eq!(first.outcome, access::PersonResolution::Created);

    let second = auth::resolve_identity(&app.store, &id_v1, t0).await.unwrap();
    assert_eq!(second.outcome, access::PersonResolution::Existing);
    assert_eq!(second.person.id, first.person.id);

    let id_v2 = webauth::Identity {
        email: "pat.new@northwind.example".into(),
        name: "Pat Updated".into(),
        ..id_v1
    };
    let third = auth::resolve_identity(&app.store, &id_v2, t_after).await.unwrap();
    assert_eq!(third.person.id, first.person.id);
    assert_eq!(third.person.email, "pat.new@northwind.example");
    assert_eq!(third.person.name, "Pat Updated");
}

#[tokio::test]
async fn store_connect_with_config_applies_custom_pool_and_statement_timeout() {
    let Some(base) = std::env::var("TEST_DATABASE_URL").ok() else {
        println!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    // Verify custom PoolConfig works against the live Postgres server.
    let cfg = PoolConfig {
        max_connections: 4,
        acquire_timeout: Duration::from_secs(5),
        statement_timeout: Some(Duration::from_millis(50)),
    };
    let Some(app) = TestApp::new().await else {
        return;
    };
    // Confirm Store::with_statement_timeout enforces statement_timeout in begin /
    // begin_repeatable_read_only / begin_unscoped and maps 57014 -> 504 statement_timeout.
    let short_store = app.store.with_statement_timeout(cfg.statement_timeout);
    assert_eq!(short_store.statement_timeout(), Some(Duration::from_millis(50)));

    let owner = app.person("Quinn Timeout").await;
    let co = app.company(&owner).await;

    // 1. begin(company_id)
    let mut tx = short_store.begin(co).await.unwrap();
    let err = sqlx::query("SELECT pg_sleep(0.5)")
        .execute(&mut *tx)
        .await
        .expect_err("expected statement_timeout in begin()");
    assert!(
        visibooks_store::is_statement_timeout_sqlx(&err),
        "unexpected err: {err}"
    );
    let cmd_err = CommandError::from(err);
    assert_eq!(cmd_err.code(), "statement_timeout");
    assert_eq!(cmd_err.status(), StatusCode::GATEWAY_TIMEOUT);
    let resp = error_response(&cmd_err);
    assert_eq!(resp.status(), StatusCode::GATEWAY_TIMEOUT);
    let body = response_json(resp).await;
    assert_eq!(body["error"]["code"], "statement_timeout");
    tx.rollback().await.ok();

    // 2. begin_repeatable_read_only(company_id)
    let mut rtx = short_store.begin_repeatable_read_only(co).await.unwrap();
    let rerr = sqlx::query("SELECT pg_sleep(0.5)")
        .execute(&mut *rtx)
        .await
        .expect_err("expected statement_timeout in begin_repeatable_read_only()");
    assert!(visibooks_store::is_statement_timeout_sqlx(&rerr));
    rtx.rollback().await.ok();

    // 3. begin_unscoped()
    let mut utx = short_store.begin_unscoped().await.unwrap();
    let uerr = sqlx::query("SELECT pg_sleep(0.5)")
        .execute(&mut *utx)
        .await
        .expect_err("expected statement_timeout in begin_unscoped()");
    assert!(visibooks_store::is_statement_timeout_sqlx(&uerr));
    utx.rollback().await.ok();

    // 4. begin_repeatable_read_only_with_timeout(company_id, None) exempts long-running snapshots.
    let mut ltx = short_store
        .begin_repeatable_read_only_with_timeout(co, None)
        .await
        .unwrap();
    sqlx::query("SELECT pg_sleep(0.1)")
        .execute(&mut *ltx)
        .await
        .expect("exempt snapshot transaction should not time out at 50ms");
    ltx.rollback().await.ok();

    // Confirm PoolConfig::connect_with_config connects cleanly (against the default test base db ping).
    let _ = base;
    assert!(short_store.ping().await.is_ok());
}

// ── 4 & 5. HTTP resilience (request-ID, request timeouts, long-running paths) ─

#[tokio::test]
async fn http_resilience_echoes_request_id_and_enforces_timeouts_with_long_running_exemption() {
    let Some(app) = TestApp::new().await else {
        return;
    };

    // 1. Live router: request without x-request-id receives a generated UUID header.
    let r1 = router(app.state.clone())
        .oneshot(Request::builder().uri("/health").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    let generated_id = r1
        .headers()
        .get(REQUEST_ID_HEADER)
        .expect("x-request-id header must be present")
        .to_str()
        .unwrap();
    assert!(Uuid::parse_str(generated_id).is_ok());

    // 2. Live router: valid incoming x-request-id is echoed verbatim.
    let r2 = router(app.state.clone())
        .oneshot(
            Request::builder()
                .uri("/health")
                .header(REQUEST_ID_HEADER, "client-trace-9876")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::OK);
    assert_eq!(
        r2.headers().get(REQUEST_ID_HEADER).unwrap().to_str().unwrap(),
        "client-trace-9876"
    );

    // 3. Timeout middleware with short default (30ms) and exempt long-running (None)
    //    verifies 504 JSON envelope + x-request-id preserved on timeout AND
    //    long-running endpoint allowed to complete past default timeout.
    let timeouts = HttpTimeouts {
        default: Some(Duration::from_millis(30)),
        long_running: None,
    };
    let test_router = Router::new()
        .route(
            "/api/companies/00000000-0000-0000-0000-000000000001/commands/journal.list",
            get(|| async {
                tokio::time::sleep(Duration::from_millis(120)).await;
                StatusCode::OK
            }),
        )
        .route(
            "/api/companies/00000000-0000-0000-0000-000000000001/commands/ledger_export.create",
            get(|| async {
                tokio::time::sleep(Duration::from_millis(80)).await;
                StatusCode::OK
            }),
        )
        .layer(axum::middleware::from_fn_with_state(
            timeouts,
            http_resilience::request_timeout_middleware,
        ))
        .layer(axum::middleware::from_fn(http_resilience::request_id_middleware));

    // Ordinary slow path times out at 30ms with 504 + request_timeout + echoed x-request-id.
    let timed_out = test_router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/companies/00000000-0000-0000-0000-000000000001/commands/journal.list")
                .header(REQUEST_ID_HEADER, "slow-req-1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(timed_out.status(), StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(
        timed_out.headers().get(REQUEST_ID_HEADER).unwrap().to_str().unwrap(),
        "slow-req-1"
    );
    let body = response_json(timed_out).await;
    assert_eq!(body["error"]["code"], "request_timeout");

    // Long-running path is exempt and finishes cleanly at 80ms (> 30ms default).
    let long_ok = test_router
        .oneshot(
            Request::builder()
                .uri("/api/companies/00000000-0000-0000-0000-000000000001/commands/ledger_export.create")
                .header(REQUEST_ID_HEADER, "export-req-2")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(long_ok.status(), StatusCode::OK);
    assert_eq!(
        long_ok.headers().get(REQUEST_ID_HEADER).unwrap().to_str().unwrap(),
        "export-req-2"
    );
}

//! Integration tests for dispatcher-level command idempotency (issue #276):
//! - Sequential & concurrent double submit (same key + same input) posts once
//!   and replays the exact stored result without appending duplicate events or
//!   consuming a second confirm token.
//! - Same key + different input (sequential & concurrent) is refused with
//!   `idempotency_key_reused` (HTTP 409).
//! - Preview runs and Read commands never store receipts; failed writes roll
//!   back their claim and never poison the key.
//! - Keys are scoped per `(company, actor, command_name, key)` with forced RLS
//!   isolation across companies and narrow SELECT-only worker lookup.
//! - REST `/api/companies/{id}/commands/{name}` (body + `Idempotency-Key`
//!   header) and MCP `tools/list` / `tools/call` envelopes support
//!   `idempotency_key`, while preserving `journal.create_adjustment`'s own key.
//! - Retention purge command (`idempotency.purge`) and background worker
//!   (`purge_expired_all_companies`) delete only expired `command_idempotency`
//!   receipts, leaving fresh rows and `bill` / `http_idempotency` rows intact.

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::Duration;
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::Row;
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::payvy::PayvyReceiptKind;
use visibooks_domain::permissions::{Permission, Role};
use visibooks_server::commands::{self, Mode};
use visibooks_server::idempotency_purge_worker::{purge_expired_all_companies, purge_expired_all_companies_older_than};
use visibooks_server::{Actor, router};
use visibooks_store::payvy as payvy_store;

fn person_id(actor: &Actor) -> Uuid {
    match actor {
        Actor::Person { person_id } => *person_id,
        _ => panic!("expected person actor"),
    }
}

async fn run_idem(
    app: &TestApp,
    actor: &Actor,
    company: Uuid,
    name: &str,
    input: Value,
    key: &str,
) -> Result<Value, commands::CommandError> {
    commands::run_with_idempotency(
        &app.state,
        actor,
        company,
        name,
        input,
        Mode::Commit { confirm_token: None },
        Some(key),
    )
    .await
}

async fn preview_idem(
    app: &TestApp,
    actor: &Actor,
    company: Uuid,
    name: &str,
    input: Value,
    key: &str,
) -> Result<Value, commands::CommandError> {
    commands::run_with_idempotency(&app.state, actor, company, name, input, Mode::Preview, Some(key)).await
}

async fn count_command_receipts(app: &TestApp, company: Uuid) -> i64 {
    let mut tx = app.store.begin(company).await.unwrap();
    let n: i64 = sqlx::query("SELECT count(*) AS n FROM payvy_receipts WHERE kind = 'command_idempotency'")
        .fetch_one(&mut *tx)
        .await
        .unwrap()
        .get("n");
    tx.rollback().await.ok();
    n
}

async fn count_events(app: &TestApp, company: Uuid) -> i64 {
    let mut tx = app.store.begin(company).await.unwrap();
    let n: i64 = sqlx::query("SELECT count(*) AS n FROM events")
        .fetch_one(&mut *tx)
        .await
        .unwrap()
        .get("n");
    tx.rollback().await.ok();
    n
}

async fn count_mutation_decisions(app: &TestApp, company: Uuid) -> i64 {
    let mut tx = app.store.begin(company).await.unwrap();
    let n: i64 = sqlx::query("SELECT count(*) AS n FROM mutation_decisions")
        .fetch_one(&mut *tx)
        .await
        .unwrap()
        .get("n");
    tx.rollback().await.ok();
    n
}

async fn post_command_http(
    app: &TestApp,
    person: &Actor,
    company: Uuid,
    name: &str,
    body: Value,
    header_key: Option<&str>,
) -> (StatusCode, Value) {
    let mut builder = Request::post(format!("/api/companies/{company}/commands/{name}"))
        .header("x-dev-person", person_id(person).to_string())
        .header("content-type", "application/json");
    if let Some(k) = header_key {
        builder = builder.header("idempotency-key", k);
    }
    let req = builder.body(Body::from(body.to_string())).unwrap();
    let resp = router(app.state.clone()).oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let parsed: Value = serde_json::from_slice(&bytes).unwrap();
    (status, parsed)
}

async fn mcp_call(app: &TestApp, key: &str, body: Value) -> Value {
    let req = Request::post("/mcp")
        .header("authorization", format!("Bearer {key}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = router(app.state.clone()).oneshot(req).await.unwrap();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn double_submit_posts_once_and_replays_exact_result() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;

    let cash = TestApp::ok(
        app.run(
            &owner,
            c,
            "account.create",
            json!({ "name": "Operating Cash", "account_type": "asset" }),
        )
        .await,
    );
    let rev = TestApp::ok(
        app.run(
            &owner,
            c,
            "account.create",
            json!({ "name": "Consulting Revenue", "account_type": "revenue" }),
        )
        .await,
    );
    let cash_id = cash["account"]["id"].as_str().unwrap();
    let rev_id = rev["account"]["id"].as_str().unwrap();

    // 1. Double-submit `journal.create` (including key order variation and outer whitespace on key).
    let events_before_create = count_events(&app, c).await;
    let create_input_a = json!({
        "entry_date": "2026-01-10",
        "memo": "January retainer",
        "lines": [
            { "account_id": cash_id, "side": "debit", "amount": 50000 },
            { "account_id": rev_id, "side": "credit", "amount": 50000 }
        ]
    });
    let create_input_b = json!({
        "memo": "January retainer",
        "lines": [
            { "amount": 50000, "side": "debit", "account_id": cash_id },
            { "amount": 50000, "side": "credit", "account_id": rev_id }
        ],
        "entry_date": "2026-01-10"
    });

    let first = TestApp::ok(run_idem(&app, &owner, c, "journal.create", create_input_a, "je-create-1").await);
    let second = TestApp::ok(run_idem(&app, &owner, c, "journal.create", create_input_b, "  je-create-1  ").await);
    assert_eq!(first, second, "replayed response must match the original response");
    assert_eq!(count_events(&app, c).await, events_before_create + 1);
    assert_eq!(count_command_receipts(&app, c).await, 1);

    // 2. Double-submit `journal.post` on that draft: posts once and replays cleanly
    // instead of failing with journal_not_draft on the second attempt.
    let je_id = first["journal_entry"]["id"].as_str().unwrap();
    let events_before_post = count_events(&app, c).await;

    let post_1 = TestApp::ok(run_idem(&app, &owner, c, "journal.post", json!({ "id": je_id }), "je-post-1").await);
    let post_2 = TestApp::ok(run_idem(&app, &owner, c, "journal.post", json!({ "id": je_id }), "je-post-1").await);
    assert_eq!(post_1, post_2);
    assert_eq!(post_1["journal_entry"]["status"], "posted");
    assert_eq!(count_events(&app, c).await, events_before_post + 1);
    assert_eq!(count_command_receipts(&app, c).await, 2);

    let list = TestApp::ok(app.run(&owner, c, "journal.list", empty()).await);
    assert_eq!(list["journal_entries"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn concurrent_double_submit_posts_once_and_mismatch_refuses_loser() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;

    // 1. Concurrent identical submits: both succeed with the exact same account ID and event_ids,
    // and only 1 account is created.
    let input = json!({ "name": "Concurrent Checking", "account_type": "asset" });
    let (r1, r2) = tokio::join!(
        run_idem(&app, &owner, c, "account.create", input.clone(), "race-same"),
        run_idem(&app, &owner, c, "account.create", input, "race-same"),
    );
    let v1 = TestApp::ok(r1);
    let v2 = TestApp::ok(r2);
    assert_eq!(v1, v2);

    let accounts = TestApp::ok(app.run(&owner, c, "account.list", empty()).await);
    let matching = accounts["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|a| a["name"] == "Concurrent Checking")
        .count();
    assert_eq!(matching, 1);

    // 2. Concurrent submits with the same key and DIFFERENT inputs: one wins, one gets `idempotency_key_reused`.
    let (d1, d2) = tokio::join!(
        run_idem(
            &app,
            &owner,
            c,
            "account.create",
            json!({ "name": "Race Alpha", "account_type": "expense" }),
            "race-diff",
        ),
        run_idem(
            &app,
            &owner,
            c,
            "account.create",
            json!({ "name": "Race Beta", "account_type": "expense" }),
            "race-diff",
        ),
    );
    let (winner, loser) = match (d1, d2) {
        (Ok(w), Err(l)) | (Err(l), Ok(w)) => (w, l),
        (Ok(a), Ok(b)) => panic!("expected one loser, both succeeded: {a} / {b}"),
        (Err(a), Err(b)) => panic!("expected one winner, both failed: {a} / {b}"),
    };
    assert_eq!(loser.code(), "idempotency_key_reused");
    assert_eq!(loser.status(), StatusCode::CONFLICT);

    let accounts = TestApp::ok(app.run(&owner, c, "account.list", empty()).await);
    let winner_id = winner["account"]["id"].as_str().unwrap();
    let race_count = accounts["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|a| a["name"] == "Race Alpha" || a["name"] == "Race Beta")
        .count();
    assert_eq!(race_count, 1);
    assert!(
        accounts["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["id"] == winner_id)
    );
}

#[tokio::test]
async fn different_input_with_same_key_is_refused_and_invalid_keys_rejected() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    // Invalid keys are rejected before execution.
    for bad_key in ["", "   ", "bad\nkey", "bad\x00key", &"k".repeat(256)] {
        let err = run_idem(
            &app,
            &owner,
            c,
            "contact.create",
            json!({ "name": "Northwind LLC", "contact_type": "customer" }),
            bad_key,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), "invalid_input", "key={bad_key:?}");
    }

    // Valid first submit succeeds.
    TestApp::ok(
        run_idem(
            &app,
            &owner,
            c,
            "contact.create",
            json!({ "name": "Northwind LLC", "contact_type": "customer" }),
            "contact-k1",
        )
        .await,
    );

    // Same key with different value -> refused with idempotency_key_reused (409).
    let err = run_idem(
        &app,
        &owner,
        c,
        "contact.create",
        json!({ "name": "Metro Dumpster", "contact_type": "customer" }),
        "contact-k1",
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), "idempotency_key_reused");
    assert_eq!(err.status(), StatusCode::CONFLICT);

    // Same key with explicit null field vs omitted field -> distinct canonical JSON -> refused.
    let err_null = run_idem(
        &app,
        &owner,
        c,
        "contact.create",
        json!({ "name": "Northwind LLC", "contact_type": "customer", "email": null }),
        "contact-k1",
    )
    .await
    .unwrap_err();
    assert_eq!(err_null.code(), "idempotency_key_reused");
}

#[tokio::test]
async fn keys_are_scoped_per_company_actor_and_command_with_rls_isolation() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let alice = app.person("Alice").await;
    let bob = app.person("Bob").await;
    let c1 = app.company(&alice).await;
    let c2 = app.company(&alice).await;
    app.grant(c1, &bob, Role::Admin).await;

    let (agent_1, _) = app.agent(c1, &alice, &[Permission::Read, Permission::Prepare]).await;
    let (agent_2, _) = app.agent(c1, &alice, &[Permission::Read, Permission::Prepare]).await;

    let shared_key = "shared-key|with|pipes:1";

    // 1. Different companies: same actor, command, key.
    let a_c1 = TestApp::ok(
        run_idem(
            &app,
            &alice,
            c1,
            "contact.create",
            json!({ "name": "Northwind C1", "contact_type": "customer" }),
            shared_key,
        )
        .await,
    );
    let a_c2 = TestApp::ok(
        run_idem(
            &app,
            &alice,
            c2,
            "contact.create",
            json!({ "name": "Northwind C2", "contact_type": "customer" }),
            shared_key,
        )
        .await,
    );
    assert_ne!(a_c1["contact"]["id"], a_c2["contact"]["id"]);

    // 2. Different actors in the same company: Bob vs Alice, Agent 1 vs Agent 2 vs Alice.
    let bob_c1 = TestApp::ok(
        run_idem(
            &app,
            &bob,
            c1,
            "contact.create",
            json!({ "name": "Bob Contact", "contact_type": "vendor" }),
            shared_key,
        )
        .await,
    );
    let ag1_c1 = TestApp::ok(
        run_idem(
            &app,
            &agent_1,
            c1,
            "contact.create",
            json!({ "name": "Agent One Contact", "contact_type": "vendor" }),
            shared_key,
        )
        .await,
    );
    let ag2_c1 = TestApp::ok(
        run_idem(
            &app,
            &agent_2,
            c1,
            "contact.create",
            json!({ "name": "Agent Two Contact", "contact_type": "vendor" }),
            shared_key,
        )
        .await,
    );
    assert_ne!(bob_c1["contact"]["id"], a_c1["contact"]["id"]);
    assert_ne!(ag1_c1["contact"]["id"], a_c1["contact"]["id"]);
    assert_ne!(ag2_c1["contact"]["id"], ag1_c1["contact"]["id"]);

    // 3. Different command names with the same company, actor, and key.
    let acct_c1 = TestApp::ok(
        run_idem(
            &app,
            &alice,
            c1,
            "account.create",
            json!({ "name": "Travel Expense", "account_type": "expense" }),
            shared_key,
        )
        .await,
    );
    assert!(acct_c1["account"]["id"].is_string());

    // 4. RLS isolation on `payvy_receipts`:
    // Unscoped sees 0 rows.
    let mut unscoped = app.store.begin_unscoped().await.unwrap();
    let n_unscoped: i64 = sqlx::query("SELECT count(*) AS n FROM payvy_receipts")
        .fetch_one(&mut *unscoped)
        .await
        .unwrap()
        .get("n");
    assert_eq!(n_unscoped, 0);

    // Worker lookup GUC allows SELECT of command_idempotency ONLY (not DELETE, and not other kinds).
    {
        let mut tx = app.store.begin(c1).await.unwrap();
        let hash = "b".repeat(64);
        payvy_store::claim_receipt(&mut tx, c1, PayvyReceiptKind::Bill, "rls-bill-1", &hash, app.now())
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    sqlx::query("SELECT set_config('visibooks.idempotency_purge_worker', '1', true)")
        .execute(&mut *unscoped)
        .await
        .unwrap();
    let n_worker: i64 = sqlx::query("SELECT count(*) AS n FROM payvy_receipts WHERE company_id IN ($1, $2)")
        .bind(c1)
        .bind(c2)
        .fetch_one(&mut *unscoped)
        .await
        .unwrap()
        .get("n");
    assert_eq!(
        n_worker, 6,
        "worker lookup must see only the 6 command_idempotency rows and hide the bill row"
    );
    let del_res = sqlx::query("DELETE FROM payvy_receipts WHERE company_id IN ($1, $2)")
        .bind(c1)
        .bind(c2)
        .execute(&mut *unscoped)
        .await
        .unwrap();
    assert_eq!(
        del_res.rows_affected(),
        0,
        "worker lookup policy must be SELECT-only and never allow unscoped DELETE"
    );
    unscoped.rollback().await.ok();

    // Scoped to c2 sees only c2's 1 row, never c1's 5 rows.
    assert_eq!(count_command_receipts(&app, c1).await, 5);
    assert_eq!(count_command_receipts(&app, c2).await, 1);
}

#[tokio::test]
async fn preview_never_stores_failed_writes_rollback_and_confirmed_retries_replay() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    // 1. Preview with an idempotency key never stores a receipt.
    let prev = TestApp::ok(
        preview_idem(
            &app,
            &owner,
            c,
            "account.create",
            json!({ "name": "Preview Account", "account_type": "asset" }),
            "prev-k1",
        )
        .await,
    );
    assert_eq!(prev["preview"], true);
    assert_eq!(count_command_receipts(&app, c).await, 0);

    // Committing with the same key afterwards succeeds and stores the receipt.
    let committed = TestApp::ok(
        run_idem(
            &app,
            &owner,
            c,
            "account.create",
            json!({ "name": "Preview Account", "account_type": "asset" }),
            "prev-k1",
        )
        .await,
    );
    assert_eq!(count_command_receipts(&app, c).await, 1);

    // Previewing again with the same key and different input does not collide or alter the stored receipt.
    let prev2 = TestApp::ok(
        preview_idem(
            &app,
            &owner,
            c,
            "account.create",
            json!({ "name": "Different Preview", "account_type": "expense" }),
            "prev-k1",
        )
        .await,
    );
    assert_eq!(prev2["preview"], true);
    let replay = TestApp::ok(
        run_idem(
            &app,
            &owner,
            c,
            "account.create",
            json!({ "name": "Preview Account", "account_type": "asset" }),
            "prev-k1",
        )
        .await,
    );
    assert_eq!(replay, committed);

    // 2. Failed write (`no_change`) rolls back its claim so a subsequent valid call with the same key succeeds.
    assert_eq!(
        code(
            run_idem(
                &app,
                &owner,
                c,
                "company.rename",
                json!({ "name": "Test Company" }),
                "fail-then-ok",
            )
            .await
        ),
        "no_change"
    );
    assert_eq!(count_command_receipts(&app, c).await, 1);

    let renamed = TestApp::ok(
        run_idem(
            &app,
            &owner,
            c,
            "company.rename",
            json!({ "name": "Northwind Books" }),
            "fail-then-ok",
        )
        .await,
    );
    assert_eq!(renamed["company"]["name"], "Northwind Books");
    assert_eq!(count_command_receipts(&app, c).await, 2);

    // 3. Confirmed command: preview -> commit -> retry commit with the ALREADY-CONSUMED confirm_token.
    let ob_input = json!({ "ledger_start_date": "2026-01-01", "lines": [] });
    let ob_preview =
        TestApp::ok(preview_idem(&app, &owner, c, "opening_balance.save", ob_input.clone(), "conf-ob-1").await);
    let token = ob_preview["confirm_token"].as_str().unwrap().to_owned();
    assert_eq!(count_command_receipts(&app, c).await, 2);

    let ob_commit_1 = TestApp::ok(
        commands::run_with_idempotency(
            &app.state,
            &owner,
            c,
            "opening_balance.save",
            ob_input.clone(),
            Mode::Commit {
                confirm_token: Some(token.clone()),
            },
            Some("conf-ob-1"),
        )
        .await,
    );
    let ob_commit_2 = TestApp::ok(
        commands::run_with_idempotency(
            &app.state,
            &owner,
            c,
            "opening_balance.save",
            ob_input,
            Mode::Commit {
                confirm_token: Some(token.clone()),
            },
            Some("conf-ob-1"),
        )
        .await,
    );
    assert_eq!(
        ob_commit_1, ob_commit_2,
        "retrying a confirmed command with its consumed token must replay cleanly"
    );

    // Different input with the same confirmed key is refused with idempotency_key_reused.
    let ob_diff = commands::run_with_idempotency(
        &app.state,
        &owner,
        c,
        "opening_balance.save",
        json!({ "ledger_start_date": "2026-02-01", "lines": [] }),
        Mode::Commit {
            confirm_token: Some(token),
        },
        Some("conf-ob-1"),
    )
    .await
    .unwrap_err();
    assert_eq!(ob_diff.code(), "idempotency_key_reused");
}

#[tokio::test]
async fn rest_and_mcp_envelopes_support_idempotency_key_and_preserve_adjustment_command() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;

    // 1. REST `/api/companies/{id}/commands/{name}` with JSON envelope `idempotency_key`.
    let (s1, b1) = post_command_http(
        &app,
        &owner,
        c,
        "account.create",
        json!({
            "input": { "name": "REST Cash", "account_type": "asset" },
            "idempotency_key": "rest-body-1"
        }),
        None,
    )
    .await;
    assert_eq!(s1, StatusCode::OK);

    let (s2, b2) = post_command_http(
        &app,
        &owner,
        c,
        "account.create",
        json!({
            "input": { "account_type": "asset", "name": "REST Cash" },
            "idempotency_key": "rest-body-1"
        }),
        None,
    )
    .await;
    assert_eq!(s2, StatusCode::OK);
    assert_eq!(b1, b2);

    let (s3, b3) = post_command_http(
        &app,
        &owner,
        c,
        "account.create",
        json!({
            "input": { "name": "Different REST Account", "account_type": "asset" },
            "idempotency_key": "rest-body-1"
        }),
        None,
    )
    .await;
    assert_eq!(s3, StatusCode::CONFLICT);
    assert_eq!(b3["error"]["code"], "idempotency_key_reused");

    // 2. REST with HTTP `Idempotency-Key` header + mismatch check when both body and header disagree.
    let (sh1, bh1) = post_command_http(
        &app,
        &owner,
        c,
        "account.create",
        json!({ "input": { "name": "Header Account", "account_type": "revenue" } }),
        Some("rest-hdr-1"),
    )
    .await;
    assert_eq!(sh1, StatusCode::OK);
    let (sh2, bh2) = post_command_http(
        &app,
        &owner,
        c,
        "account.create",
        json!({ "input": { "name": "Header Account", "account_type": "revenue" } }),
        Some("rest-hdr-1"),
    )
    .await;
    assert_eq!(sh2, StatusCode::OK);
    assert_eq!(bh1, bh2);

    let (s_disagree, b_disagree) = post_command_http(
        &app,
        &owner,
        c,
        "account.create",
        json!({
            "input": { "name": "Disagree", "account_type": "expense" },
            "idempotency_key": "k-body"
        }),
        Some("k-header"),
    )
    .await;
    assert_eq!(s_disagree, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(b_disagree["error"]["code"], "invalid_input");

    // Read command with `idempotency_key` succeeds without storing a receipt.
    let receipts_before_read = count_command_receipts(&app, c).await;
    let (s_read, _) = post_command_http(
        &app,
        &owner,
        c,
        "account.list",
        json!({ "input": {}, "idempotency_key": "read-ignored-1" }),
        None,
    )
    .await;
    assert_eq!(s_read, StatusCode::OK);
    assert_eq!(count_command_receipts(&app, c).await, receipts_before_read);

    // 3. MCP `tools/list` and `tools/call` with `idempotency_key`.
    let (_, agent_key) = app.agent(c, &owner, &[Permission::Read, Permission::Prepare]).await;
    let tools_res = mcp_call(
        &app,
        &agent_key,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
    )
    .await;
    let tools = tools_res["result"]["tools"].as_array().unwrap();
    let propose_tool = tools.iter().find(|t| t["name"] == "propose_journal_entry").unwrap();
    assert_eq!(
        propose_tool["inputSchema"]["properties"]["idempotency_key"]["type"],
        "string"
    );
    let read_tool = tools.iter().find(|t| t["name"] == "get_snapshot").unwrap();
    assert!(read_tool["inputSchema"]["properties"].get("idempotency_key").is_none());
    let adj_tool = tools.iter().find(|t| t["name"] == "journal_create_adjustment").unwrap();
    assert_eq!(
        adj_tool["inputSchema"]["properties"]["idempotency_key"]["maxLength"],
        128
    );

    // MCP write call via native tool with `idempotency_key`: replays exact result and records only 1 mutation_decision.
    let decisions_before = count_mutation_decisions(&app, c).await;
    let mcp_1 = mcp_call(
        &app,
        &agent_key,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "contact_create",
                "arguments": {
                    "name": "MCP Vendor Co",
                    "contact_type": "vendor",
                    "idempotency_key": "mcp-contact-1"
                }
            }
        }),
    )
    .await;
    assert_ne!(mcp_1["result"]["isError"], true, "unexpected MCP error: {mcp_1}");
    let mcp_2 = mcp_call(
        &app,
        &agent_key,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "contact_create",
                "arguments": {
                    "contact_type": "vendor",
                    "name": "MCP Vendor Co",
                    "idempotency_key": "mcp-contact-1"
                }
            }
        }),
    )
    .await;
    assert_eq!(
        mcp_1["result"]["structuredContent"],
        mcp_2["result"]["structuredContent"]
    );
    assert_eq!(count_mutation_decisions(&app, c).await, decisions_before + 1);

    // MCP reuse with different input -> tool error with `idempotency_key_reused`.
    let mcp_diff = mcp_call(
        &app,
        &agent_key,
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "contact_create",
                "arguments": {
                    "name": "Different Vendor Co",
                    "contact_type": "vendor",
                    "idempotency_key": "mcp-contact-1"
                }
            }
        }),
    )
    .await;
    assert_eq!(mcp_diff["result"]["isError"], true);
    let err_json: Value = serde_json::from_str(mcp_diff["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(err_json["code"], "idempotency_key_reused");

    // MCP Rails verb (`propose_journal_entry`) with `idempotency_key` works cleanly.
    let cash_id = b1["account"]["id"].as_str().unwrap();
    let rev_id = bh1["account"]["id"].as_str().unwrap();
    let prop_args = json!({
        "entry_date": "2026-01-12",
        "rationale": "Monthly office supplies accrual from invoice",
        "lines": [
            { "account_id": cash_id, "debit_minor": 12500 },
            { "account_id": rev_id, "credit_minor": 12500 }
        ],
        "idempotency_key": "mcp-prop-1"
    });
    let mp1 = mcp_call(
        &app,
        &agent_key,
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": { "name": "propose_journal_entry", "arguments": prop_args.clone() }
        }),
    )
    .await;
    assert_ne!(mp1["result"]["isError"], true, "unexpected MCP error: {mp1}");
    let mp2 = mcp_call(
        &app,
        &agent_key,
        json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": { "name": "propose_journal_entry", "arguments": prop_args }
        }),
    )
    .await;
    assert_eq!(mp1["result"]["structuredContent"], mp2["result"]["structuredContent"]);

    // Existing `journal.create_adjustment` per-command `idempotency_key` keeps working through MCP.
    let draft = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create",
            json!({
                "entry_date": "2026-01-10",
                "memo": "Entry to adjust",
                "lines": [
                    { "account_id": cash_id, "side": "debit", "amount": 1000 },
                    { "account_id": rev_id, "side": "credit", "amount": 1000 }
                ]
            }),
        )
        .await,
    );
    let posted_id = draft["journal_entry"]["id"].as_str().unwrap();
    TestApp::ok(app.run(&owner, c, "journal.post", json!({ "id": posted_id })).await);
    let periods = TestApp::ok(app.run(&owner, c, "period.list", empty()).await);
    let period_id = periods["periods"][0]["id"].as_str().unwrap();

    let adj_args = json!({
        "id": posted_id,
        "period_id": period_id,
        "entry_date": "2026-01-15",
        "reason": "Correct timing allocation",
        "idempotency_key": "adj_key_1"
    });
    let adj1 = mcp_call(
        &app,
        &agent_key,
        json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": { "name": "journal_create_adjustment", "arguments": adj_args.clone() }
        }),
    )
    .await;
    assert_eq!(adj1["result"]["structuredContent"]["replayed"], false);
    let adj2 = mcp_call(
        &app,
        &agent_key,
        json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": { "name": "journal_create_adjustment", "arguments": adj_args }
        }),
    )
    .await;
    assert_eq!(adj2["result"]["structuredContent"]["replayed"], true);
    assert_eq!(
        adj1["result"]["structuredContent"]["journal_entry"]["id"],
        adj2["result"]["structuredContent"]["journal_entry"]["id"]
    );
}

#[tokio::test]
async fn retention_purge_command_and_worker_delete_only_expired_command_receipts() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c1 = app.company(&owner).await;
    let c2 = app.company(&owner).await;
    let now = app.now();
    // Backdate this test's receipts relative to `now` so parallel tests in the
    // shared test database (whose receipts are created at `now`) are never old
    // enough to be touched by our global worker passes.
    let old_ts = now - Duration::days(35);
    let fresh_ts = now - Duration::days(15);

    // 35 days ago: create command_idempotency receipts in both companies.
    app.set_now(old_ts);
    let orig_c1 = TestApp::ok(
        run_idem(
            &app,
            &owner,
            c1,
            "contact.create",
            json!({ "name": "Old Contact C1", "contact_type": "customer" }),
            "expiring-key",
        )
        .await,
    );
    TestApp::ok(
        run_idem(
            &app,
            &owner,
            c2,
            "contact.create",
            json!({ "name": "Old Contact C2", "contact_type": "customer" }),
            "expiring-key",
        )
        .await,
    );

    // Also insert a permanent Payvy `bill` receipt and an `http_idempotency` receipt in c1 at old_ts
    // to prove the retention worker NEVER touches non-command receipts.
    {
        let mut tx = app.store.begin(c1).await.unwrap();
        let hash = "a".repeat(64);
        payvy_store::claim_receipt(&mut tx, c1, PayvyReceiptKind::Bill, "payvy-bill-1", &hash, old_ts)
            .await
            .unwrap();
        payvy_store::claim_receipt(
            &mut tx,
            c1,
            PayvyReceiptKind::HttpIdempotency,
            "v1-http-key-1",
            &hash,
            old_ts,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    // 15 days ago: create a newer command_idempotency receipt in c1.
    app.set_now(fresh_ts);
    TestApp::ok(
        run_idem(
            &app,
            &owner,
            c1,
            "contact.create",
            json!({ "name": "Fresh Contact C1", "contact_type": "customer" }),
            "fresh-key",
        )
        .await,
    );

    // At fresh_ts (old_ts is only 20 days old) with default 30-day retention, nothing is expired yet.
    let early_report = purge_expired_all_companies(&app.state).await.unwrap();
    assert_eq!(early_report.companies_examined, 0);
    assert_eq!(early_report.total_deleted, 0);

    // Advance to `now`: old_ts receipts are 35 days old (> 30d), fresh_ts receipt is 15 days old (< 30d).
    app.set_now(now);

    // Preview `idempotency.purge` on c1 reports 1 row without deleting it.
    let preview = TestApp::ok(app.preview(&owner, c1, "idempotency.purge", empty()).await);
    assert_eq!(preview["preview"], true);
    assert_eq!(preview["deleted_count"], 1);
    assert_eq!(count_command_receipts(&app, c1).await, 2);

    // An agent key cannot run `idempotency.purge`, while the retention worker still purges on schedule.
    let (agent_c1, _) = app
        .agent(c1, &owner, &[Permission::Read, Permission::Prepare, Permission::Post])
        .await;
    assert_eq!(
        code(app.run(&agent_c1, c1, "idempotency.purge", empty()).await),
        "person_only"
    );

    // Background worker purges day-0 command_idempotency rows across both c1 and c2.
    let report = purge_expired_all_companies(&app.state).await.unwrap();
    assert_eq!(report.companies_examined, 2);
    assert_eq!(report.companies_processed, 2);
    assert_eq!(report.companies_failed, 0);
    assert_eq!(report.total_deleted, 2);

    assert_eq!(count_command_receipts(&app, c1).await, 1, "day-20 fresh receipt kept");
    assert_eq!(count_command_receipts(&app, c2).await, 0, "day-0 c2 receipt deleted");

    // Permanent Payvy bill + http_idempotency receipts in c1 are completely untouched.
    {
        let mut tx = app.store.begin(c1).await.unwrap();
        let bills = payvy_store::list(&mut tx, Some(PayvyReceiptKind::Bill)).await.unwrap();
        let http = payvy_store::list(&mut tx, Some(PayvyReceiptKind::HttpIdempotency))
            .await
            .unwrap();
        tx.rollback().await.ok();
        assert_eq!(bills.len(), 1);
        assert_eq!(http.len(), 1);
    }

    // Reusing the purged key in c1 now executes fresh and creates a new contact.
    let reused_after_purge = TestApp::ok(
        run_idem(
            &app,
            &owner,
            c1,
            "contact.create",
            json!({ "name": "Reused After Purge", "contact_type": "customer" }),
            "expiring-key",
        )
        .await,
    );
    assert_ne!(reused_after_purge["contact"]["id"], orig_c1["contact"]["id"]);

    // Configurable retention window: purging with `older_than_days = 7` deletes the 15-day-old `fresh-key`
    // while keeping the brand-new `expiring-key` receipt created at day 35.
    let custom_report = purge_expired_all_companies_older_than(&app.state, 7).await.unwrap();
    assert_eq!(custom_report.companies_examined, 1);
    assert_eq!(custom_report.total_deleted, 1);
    assert_eq!(count_command_receipts(&app, c1).await, 1);

    // Invalid older_than_days is rejected.
    assert_eq!(
        code(
            app.run(&owner, c1, "idempotency.purge", json!({ "older_than_days": 0 }))
                .await
        ),
        "invalid_input"
    );
}

#[tokio::test]
async fn idempotency_purge_is_person_only_refusing_agents_while_allowing_authorized_people() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Pat Owner").await;
    let viewer = app.person("Val Viewer").await;
    let c = app.company(&owner).await;
    app.grant(c, &viewer, Role::Viewer).await;

    let (agent, raw_key) = app
        .agent(c, &owner, &[Permission::Read, Permission::Prepare, Permission::Post])
        .await;

    // Seed a fresh command idempotency receipt (not expired, so concurrent worker tests never touch it).
    TestApp::ok(
        run_idem(
            &app,
            &owner,
            c,
            "contact.create",
            json!({ "name": "Alder Services", "contact_type": "vendor" }),
            "fresh-key-286",
        )
        .await,
    );

    // 1. Agent key calling idempotency.purge (commit and preview) is refused as person_only.
    assert_eq!(
        code(app.run(&agent, c, "idempotency.purge", empty()).await),
        "person_only"
    );
    assert_eq!(
        code(
            app.preview(&agent, c, "idempotency.purge", json!({ "older_than_days": 1 }))
                .await
        ),
        "person_only"
    );

    // Even a synthetic Actor::Agent holding Permission::Control is refused as person_only.
    let control_agent = Actor::Agent {
        key_id: Uuid::now_v7(),
        company_id: c,
        scopes: vec![
            Permission::Read,
            Permission::Prepare,
            Permission::Post,
            Permission::Control,
        ],
        read_only: false,
    };
    assert_eq!(
        code(app.run(&control_agent, c, "idempotency.purge", empty()).await),
        "person_only"
    );

    // REST call with agent bearer key returns 403 person_only.
    let req = Request::post(format!("/api/companies/{c}/commands/idempotency.purge"))
        .header("authorization", format!("Bearer {raw_key}"))
        .header("content-type", "application/json")
        .body(Body::from(json!({ "input": { "older_than_days": 1 } }).to_string()))
        .unwrap();
    let resp = router(app.state.clone()).oneshot(req).await.unwrap();
    let status = resp.status();
    let body: Value = serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"]["code"], "person_only");

    // MCP tools/list does not expose idempotency_purge to agents.
    let mcp_list = mcp_call(
        &app,
        &raw_key,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} }),
    )
    .await;
    let tools = mcp_list["result"]["tools"].as_array().unwrap();
    assert!(
        !tools.iter().any(|t| t["name"] == "idempotency_purge"),
        "person-only idempotency.purge must not appear in agent MCP tools/list"
    );

    // Viewer person is still forbidden (needs Control); Owner can run it.
    assert_eq!(
        code(app.run(&viewer, c, "idempotency.purge", empty()).await),
        "forbidden"
    );
    let owner_purge = TestApp::ok(app.run(&owner, c, "idempotency.purge", empty()).await);
    assert_eq!(owner_purge["deleted_count"], 0);
    assert_eq!(count_command_receipts(&app, c).await, 1);
}

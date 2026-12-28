mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{NaiveDate, TimeZone, Utc};
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::Row;
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::permissions::{Permission, Role};
use visibooks_store::journal;

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).unwrap()
}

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
async fn create_draft(
    app: &TestApp,
    actor: &visibooks_server::Actor,
    company: Uuid,
    period_id: Option<Uuid>,
    entry_date: &str,
    memo: &str,
    debit_acct: Uuid,
    credit_acct: Uuid,
    amount: i64,
) -> Value {
    let mut input = json!({
        "entry_date": entry_date,
        "memo": memo,
        "lines": [
            { "account_id": debit_acct, "side": "debit", "amount": amount, "memo": "Debit line" },
            { "account_id": credit_acct, "side": "credit", "amount": amount, "memo": "Credit line" }
        ]
    });
    if let Some(pid) = period_id {
        input["period_id"] = json!(pid);
    }
    TestApp::ok(app.run(actor, company, "journal.create", input).await)["journal_entry"].clone()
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

#[tokio::test]
async fn create_get_list_filters_auto_period_and_rls() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let alice = app.person("Alice").await;
    let co_a = app.company(&alice).await;
    app.open_books(&alice, co_a, "2000-01-01").await;
    let co_b = app.company(&alice).await;

    let cash_a = create_account(
        &app,
        &alice,
        co_a,
        json!({ "name": "Cash", "number": "1000", "account_type": "asset", "sub_type": "cash" }),
    )
    .await;
    let rev_a = create_account(
        &app,
        &alice,
        co_a,
        json!({ "name": "Revenue", "number": "4000", "account_type": "revenue", "sub_type": "income" }),
    )
    .await;
    let exp_a = create_account(
        &app,
        &alice,
        co_a,
        json!({ "name": "Software", "number": "5100", "account_type": "expense", "sub_type": "software" }),
    )
    .await;

    let cash_b = create_account(
        &app,
        &alice,
        co_b,
        json!({ "name": "B Cash", "number": "1000", "account_type": "asset" }),
    )
    .await;
    let rev_b = create_account(
        &app,
        &alice,
        co_b,
        json!({ "name": "B Rev", "number": "4000", "account_type": "revenue" }),
    )
    .await;

    // 1. Omitting period_id auto-creates the calendar-month period ("January 2026").
    let e1 = create_draft(
        &app,
        &alice,
        co_a,
        None,
        "2026-01-15",
        "Client payment",
        cash_a,
        rev_a,
        50_000,
    )
    .await;
    assert_eq!(e1["status"], "draft");
    assert_eq!(e1["source"], "manual");
    assert_eq!(e1["kind"], "normal");
    assert_eq!(e1["entry_type"], "standard");
    assert_eq!(e1["total_debits"], 50_000);
    assert_eq!(e1["total_credits"], 50_000);
    assert_eq!(e1["lines"].as_array().unwrap().len(), 2);
    assert_eq!(e1["lines"][0]["account_number"], "1000");
    assert_eq!(e1["lines"][0]["segments"], json!([]));
    assert_eq!(e1["provenance"]["source"], "manual");
    assert_eq!(e1["provenance"]["created_by_name"], "Alice");
    assert!(
        e1["edit_version"]
            .as_str()
            .unwrap()
            .starts_with(&format!("je-{}-", e1["id"].as_str().unwrap()))
    );
    assert_eq!(e1["events"].as_array().unwrap().len(), 1);
    assert_eq!(e1["events"][0]["kind"], "journal.created");

    // 2. Explicit period_id + adjusting entry_type.
    let feb = create_period(&app, &alice, co_a, "February 2026", "2026-02-01", "2026-02-28").await;
    let e2 = TestApp::ok(
        app.run(
            &alice,
            co_a,
            "journal.create",
            json!({
                "period_id": feb,
                "entry_date": "2026-02-10",
                "memo": "Accrued software",
                "entry_type": "adjusting",
                "lines": [
                    { "account_id": exp_a, "side": "debit", "amount": 12_500 },
                    { "account_id": cash_a, "side": "credit", "amount": 12_500 }
                ]
            }),
        )
        .await,
    )["journal_entry"]
        .clone();
    assert_eq!(e2["entry_type"], "adjusting");
    TestApp::ok(app.run(&alice, co_a, "journal.post", json!({ "id": e2["id"] })).await);

    // 3. Client cannot spoof status, source, kind, or workflow-only entry types.
    assert_eq!(
        code(
            app.run(
                &alice,
                co_a,
                "journal.create",
                json!({
                    "entry_date": "2026-01-20",
                    "status": "posted",
                    "lines": [
                        { "account_id": cash_a, "side": "debit", "amount": 100 },
                        { "account_id": rev_a, "side": "credit", "amount": 100 }
                    ]
                })
            )
            .await
        ),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(
                &alice,
                co_a,
                "journal.create",
                json!({
                    "entry_date": "2026-01-20",
                    "source": "import",
                    "lines": [
                        { "account_id": cash_a, "side": "debit", "amount": 100 },
                        { "account_id": rev_a, "side": "credit", "amount": 100 }
                    ]
                })
            )
            .await
        ),
        "invalid_input"
    );
    for forbidden_type in ["closing", "reversing"] {
        assert_eq!(
            code(
                app.run(
                    &alice,
                    co_a,
                    "journal.create",
                    json!({
                        "entry_date": "2026-01-20",
                        "entry_type": forbidden_type,
                        "lines": [
                            { "account_id": cash_a, "side": "debit", "amount": 100 },
                            { "account_id": rev_a, "side": "credit", "amount": 100 }
                        ]
                    })
                )
                .await
            ),
            "invalid_input"
        );
    }

    // 4. Company B entry is isolated by RLS.
    create_draft(&app, &alice, co_b, None, "2026-01-20", "B sale", cash_b, rev_b, 99_000).await;

    // 5. journal.list: newest first + filters (status, from, to, account_id).
    let all_a = TestApp::ok(app.run(&alice, co_a, "journal.list", empty()).await);
    let rows = all_a["journal_entries"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["id"], e2["id"], "newest entry_date first");
    assert_eq!(rows[1]["id"], e1["id"]);
    assert_eq!(rows[0]["total_debits"], 12_500);
    assert_eq!(rows[0]["account_summaries"].as_array().unwrap().len(), 2);

    let drafts = TestApp::ok(
        app.run(&alice, co_a, "journal.list", json!({ "status": "draft" }))
            .await,
    );
    assert_eq!(drafts["journal_entries"].as_array().unwrap().len(), 1);
    assert_eq!(drafts["journal_entries"][0]["id"], e1["id"]);

    let posted = TestApp::ok(
        app.run(&alice, co_a, "journal.list", json!({ "status": "posted" }))
            .await,
    );
    assert_eq!(posted["journal_entries"].as_array().unwrap().len(), 1);
    assert_eq!(posted["journal_entries"][0]["id"], e2["id"]);

    let in_jan = TestApp::ok(
        app.run(
            &alice,
            co_a,
            "journal.list",
            json!({ "from": "2026-01-01", "to": "2026-01-31" }),
        )
        .await,
    );
    assert_eq!(in_jan["journal_entries"].as_array().unwrap().len(), 1);
    assert_eq!(in_jan["journal_entries"][0]["id"], e1["id"]);

    let by_exp = TestApp::ok(
        app.run(&alice, co_a, "journal.list", json!({ "account_id": exp_a }))
            .await,
    );
    assert_eq!(by_exp["journal_entries"].as_array().unwrap().len(), 1);
    assert_eq!(by_exp["journal_entries"][0]["id"], e2["id"]);

    assert_eq!(
        code(
            app.run(
                &alice,
                co_a,
                "journal.list",
                json!({ "from": "2026-02-01", "to": "2026-01-01" })
            )
            .await
        ),
        "invalid_input"
    );

    // 6. journal.get shows posted entry's related events (created + posted).
    let got_e2 =
        TestApp::ok(app.run(&alice, co_a, "journal.get", json!({ "id": e2["id"] })).await)["journal_entry"].clone();
    let event_kinds: Vec<&str> = got_e2["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|ev| ev["kind"].as_str().unwrap())
        .collect();
    assert_eq!(event_kinds, vec!["journal.posted", "journal.created"]);

    // 7. Cross-company journal.get returns not_found, and unscoped SQL returns 0 rows.
    assert_eq!(
        code(app.run(&alice, co_b, "journal.get", json!({ "id": e1["id"] })).await),
        "not_found"
    );
    let mut unscoped = app.store.begin_unscoped().await.unwrap();
    let je_count: i64 = sqlx::query("SELECT count(*) AS n FROM journal_entries")
        .fetch_one(&mut *unscoped)
        .await
        .unwrap()
        .get("n");
    let jl_count: i64 = sqlx::query("SELECT count(*) AS n FROM journal_lines")
        .fetch_one(&mut *unscoped)
        .await
        .unwrap()
        .get("n");
    assert_eq!(je_count, 0);
    assert_eq!(jl_count, 0);
}

#[tokio::test]
async fn validation_rules_porting_rails_journal_entries_spec() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let other_co = app.company(&owner).await;

    let jan = create_period(&app, &owner, c, "January 2026", "2026-01-01", "2026-01-31").await;
    let closed_dec = create_period(&app, &owner, c, "December 2025", "2025-12-01", "2025-12-31").await;
    TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": closed_dec })).await);

    let cash = create_account(&app, &owner, c, json!({ "name": "Cash", "account_type": "asset" })).await;
    let rev = create_account(&app, &owner, c, json!({ "name": "Revenue", "account_type": "revenue" })).await;
    let inactive = create_account(&app, &owner, c, json!({ "name": "Old", "account_type": "expense" })).await;
    TestApp::ok(
        app.run(&owner, c, "account.deactivate", json!({ "id": inactive }))
            .await,
    );
    let foreign_acct = create_account(
        &app,
        &owner,
        other_co,
        json!({ "name": "Foreign", "account_type": "asset" }),
    )
    .await;

    // Unbalanced lines rejected.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "journal.create",
                json!({
                    "period_id": jan,
                    "entry_date": "2026-01-15",
                    "lines": [
                        { "account_id": cash, "side": "debit", "amount": 50_000 },
                        { "account_id": rev, "side": "credit", "amount": 30_000 }
                    ]
                })
            )
            .await
        ),
        "unbalanced"
    );

    // Fewer than 2 lines rejected (0 and 1).
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "journal.create",
                json!({ "period_id": jan, "entry_date": "2026-01-15", "lines": [] })
            )
            .await
        ),
        "no_lines"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "journal.create",
                json!({
                    "period_id": jan,
                    "entry_date": "2026-01-15",
                    "lines": [{ "account_id": cash, "side": "debit", "amount": 50_000 }]
                })
            )
            .await
        ),
        "single_line"
    );

    // Zero and negative amounts rejected.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "journal.create",
                json!({
                    "period_id": jan,
                    "entry_date": "2026-01-15",
                    "lines": [
                        { "account_id": cash, "side": "debit", "amount": 0 },
                        { "account_id": rev, "side": "credit", "amount": 0 }
                    ]
                })
            )
            .await
        ),
        "zero_amount"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "journal.create",
                json!({
                    "period_id": jan,
                    "entry_date": "2026-01-15",
                    "lines": [
                        { "account_id": cash, "side": "debit", "amount": -100 },
                        { "account_id": rev, "side": "credit", "amount": -100 }
                    ]
                })
            )
            .await
        ),
        "negative_amount"
    );

    // Entry date outside period rejected.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "journal.create",
                json!({
                    "period_id": jan,
                    "entry_date": "2026-06-15",
                    "lines": [
                        { "account_id": cash, "side": "debit", "amount": 100 },
                        { "account_id": rev, "side": "credit", "amount": 100 }
                    ]
                })
            )
            .await
        ),
        "date_outside_period"
    );

    // Closed period rejected (explicit and auto-resolved).
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "journal.create",
                json!({
                    "period_id": closed_dec,
                    "entry_date": "2025-12-15",
                    "lines": [
                        { "account_id": cash, "side": "debit", "amount": 100 },
                        { "account_id": rev, "side": "credit", "amount": 100 }
                    ]
                })
            )
            .await
        ),
        "period_not_open"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "journal.create",
                json!({
                    "entry_date": "2025-12-15",
                    "lines": [
                        { "account_id": cash, "side": "debit", "amount": 100 },
                        { "account_id": rev, "side": "credit", "amount": 100 }
                    ]
                })
            )
            .await
        ),
        "period_not_open"
    );

    // Inactive and foreign accounts rejected.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "journal.create",
                json!({
                    "period_id": jan,
                    "entry_date": "2026-01-15",
                    "lines": [
                        { "account_id": inactive, "side": "debit", "amount": 100 },
                        { "account_id": rev, "side": "credit", "amount": 100 }
                    ]
                })
            )
            .await
        ),
        "account_inactive"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "journal.create",
                json!({
                    "period_id": jan,
                    "entry_date": "2026-01-15",
                    "lines": [
                        { "account_id": foreign_acct, "side": "debit", "amount": 100 },
                        { "account_id": rev, "side": "credit", "amount": 100 }
                    ]
                })
            )
            .await
        ),
        "account_not_found"
    );
}

#[tokio::test]
async fn edit_version_conflicts_updates_delete_and_sql_revision_trigger() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let cash = create_account(&app, &owner, c, json!({ "name": "Cash", "account_type": "asset" })).await;
    let rev = create_account(&app, &owner, c, json!({ "name": "Revenue", "account_type": "revenue" })).await;

    let draft = create_draft(&app, &owner, c, None, "2026-01-15", "Initial", cash, rev, 10_000).await;
    let id = Uuid::parse_str(draft["id"].as_str().unwrap()).unwrap();
    let v1 = draft["edit_version"].as_str().unwrap().to_owned();

    // No-op update is refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "journal.update",
                json!({ "id": id, "expected_edit_version": v1, "memo": "Initial" })
            )
            .await
        ),
        "no_change"
    );

    // Valid conditional update succeeds and advances edit_version.
    let updated = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.update",
            json!({
                "id": id,
                "expected_edit_version": v1,
                "memo": "Updated memo",
                "lines": [
                    { "account_id": cash, "side": "debit", "amount": 25_000 },
                    { "account_id": rev, "side": "credit", "amount": 25_000 }
                ]
            }),
        )
        .await,
    )["journal_entry"]
        .clone();
    let v2 = updated["edit_version"].as_str().unwrap().to_owned();
    assert_ne!(v1, v2);
    assert_eq!(updated["memo"], "Updated memo");
    assert_eq!(updated["total_debits"], 25_000);

    // Stale expected_edit_version on update returns edit_conflict with current_edit_version and changes nothing.
    let err = app
        .run(
            &owner,
            c,
            "journal.update",
            json!({ "id": id, "expected_edit_version": v1, "memo": "Lost write" }),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), "edit_conflict");
    assert!(
        err.to_string().contains(&v2),
        "error message should report current_edit_version: {err}"
    );

    let check = TestApp::ok(app.run(&owner, c, "journal.get", json!({ "id": id })).await)["journal_entry"].clone();
    assert_eq!(check["memo"], "Updated memo");

    // Direct SQL line mutation bumps edit_revision so v2 becomes stale.
    let mut tx = app.store.begin(c).await.unwrap();
    sqlx::query("UPDATE journal_lines SET memo = 'direct sql' WHERE journal_entry_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let after_sql = TestApp::ok(app.run(&owner, c, "journal.get", json!({ "id": id })).await)["journal_entry"].clone();
    let v3 = after_sql["edit_version"].as_str().unwrap().to_owned();
    assert_ne!(v2, v3, "direct SQL line edit must advance edit_version via trigger");

    // Stale delete refused with edit_conflict and leaves entry intact.
    let del_err = app
        .run(
            &owner,
            c,
            "journal.delete",
            json!({ "id": id, "expected_edit_version": v2 }),
        )
        .await
        .unwrap_err();
    assert_eq!(del_err.code(), "edit_conflict");
    assert!(del_err.to_string().contains(&v3));

    // Delete with current version succeeds and records journal.deleted event.
    let deleted = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.delete",
            json!({ "id": id, "expected_edit_version": v3 }),
        )
        .await,
    );
    assert_eq!(deleted["deleted"], true);
    assert_eq!(
        code(app.run(&owner, c, "journal.get", json!({ "id": id })).await),
        "not_found"
    );
    let evs = TestApp::ok(app.run(&owner, c, "event.list", json!({ "entity_id": id })).await);
    let kinds: Vec<&str> = evs["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, vec!["journal.deleted", "journal.updated", "journal.created"]);
}

#[tokio::test]
async fn post_immutability_and_database_balance_triggers() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2000-01-01").await;
    let t_post = Utc.with_ymd_and_hms(2026, 1, 20, 14, 30, 0).unwrap();

    let cash = create_account(&app, &owner, c, json!({ "name": "Cash", "account_type": "asset" })).await;
    let rev = create_account(&app, &owner, c, json!({ "name": "Revenue", "account_type": "revenue" })).await;
    let draft = create_draft(&app, &owner, c, None, "2026-01-15", "Sale", cash, rev, 10_000).await;
    let entry_id = Uuid::parse_str(draft["id"].as_str().unwrap()).unwrap();
    let period_id = Uuid::parse_str(draft["period_id"].as_str().unwrap()).unwrap();
    let version = draft["edit_version"].as_str().unwrap().to_owned();

    // Stale expected_edit_version on post refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "journal.post",
                json!({ "id": entry_id, "expected_edit_version": "je-wrong-0" })
            )
            .await
        ),
        "edit_conflict"
    );

    // Post succeeds and records posted_at from clock.
    app.set_now(t_post);
    let posted = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.post",
            json!({ "id": entry_id, "expected_edit_version": version }),
        )
        .await,
    )["journal_entry"]
        .clone();
    assert_eq!(posted["status"], "posted");
    assert_eq!(posted["posted_at"], json!(t_post));

    // Posted entry refuses update, delete, and second post with entry_not_draft.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "journal.update",
                json!({ "id": entry_id, "memo": "Changed" })
            )
            .await
        ),
        "entry_not_draft"
    );
    assert_eq!(
        code(app.run(&owner, c, "journal.delete", json!({ "id": entry_id })).await),
        "entry_not_draft"
    );
    assert_eq!(
        code(app.run(&owner, c, "journal.post", json!({ "id": entry_id })).await),
        "entry_not_draft"
    );

    // Direct SQL immutability guards on posted entry and its lines.
    {
        let mut tx = app.store.begin(c).await.unwrap();
        let err = sqlx::query("UPDATE journal_entries SET memo = 'tampered' WHERE id = $1")
            .bind(entry_id)
            .execute(&mut *tx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("immutable"), "{err}");
    }
    {
        let mut tx = app.store.begin(c).await.unwrap();
        let err = sqlx::query("DELETE FROM journal_entries WHERE id = $1")
            .bind(entry_id)
            .execute(&mut *tx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("cannot be deleted"), "{err}");
    }
    {
        let mut tx = app.store.begin(c).await.unwrap();
        let err = sqlx::query("UPDATE journal_lines SET amount_cents = 99999 WHERE journal_entry_id = $1")
            .bind(entry_id)
            .execute(&mut *tx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("cannot modify lines"), "{err}");
    }
    {
        let mut tx = app.store.begin(c).await.unwrap();
        let err = sqlx::query(
            "INSERT INTO journal_lines (id, company_id, journal_entry_id, account_id, side, amount_cents, position, created_at, updated_at)
             VALUES ($1, $2, $3, $4, 'debit', 100, 3, $5, $5)",
        )
        .bind(visibooks_store::new_id())
        .bind(c)
        .bind(entry_id)
        .bind(cash)
        .bind(t_post)
        .execute(&mut *tx)
        .await
        .unwrap_err();
        assert!(err.to_string().contains("cannot modify lines"), "{err}");
    }
    {
        // Moving posted -> reversed without reversed_by_id is refused.
        let mut tx = app.store.begin(c).await.unwrap();
        let err = sqlx::query("UPDATE journal_entries SET status = 'reversed' WHERE id = $1")
            .bind(entry_id)
            .execute(&mut *tx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("reversed_by_id"), "{err}");
    }

    // Direct SQL deferred balance constraint trigger:
    // 1. Inserting a posted entry with 0 lines fails at commit.
    {
        let mut tx = app.store.begin(c).await.unwrap();
        let bad_id = visibooks_store::new_id();
        sqlx::query(
            "INSERT INTO journal_entries (id, company_id, period_id, entry_date, status, entry_type, source, kind, edit_revision, created_at, updated_at)
             VALUES ($1, $2, $3, '2026-01-16', 'posted', 'standard', 'manual', 'normal', 0, $4, $4)",
        )
        .bind(bad_id)
        .bind(c)
        .bind(period_id)
        .bind(t_post)
        .execute(&mut *tx)
        .await
        .unwrap();
        let err = tx.commit().await.unwrap_err();
        assert!(err.to_string().contains("at least 2 lines"), "{err}");
    }

    // 2. Updating an unbalanced draft directly to posted fails at commit (ports double_entry_integrity_spec.rb).
    {
        let mut tx = app.store.begin(c).await.unwrap();
        let bad_id = visibooks_store::new_id();
        sqlx::query(
            "INSERT INTO journal_entries (id, company_id, period_id, entry_date, status, entry_type, source, kind, edit_revision, created_at, updated_at)
             VALUES ($1, $2, $3, '2026-01-16', 'draft', 'standard', 'manual', 'normal', 0, $4, $4)",
        )
        .bind(bad_id)
        .bind(c)
        .bind(period_id)
        .bind(t_post)
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO journal_lines (id, company_id, journal_entry_id, account_id, side, amount_cents, position, created_at, updated_at)
             VALUES ($1, $2, $3, $4, 'debit', 10000, 1, $6, $6),
                    ($5, $2, $3, $7, 'credit', 9000, 2, $6, $6)",
        )
        .bind(visibooks_store::new_id())
        .bind(c)
        .bind(bad_id)
        .bind(cash)
        .bind(visibooks_store::new_id())
        .bind(t_post)
        .bind(rev)
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query("UPDATE journal_entries SET status = 'posted' WHERE id = $1")
            .bind(bad_id)
            .execute(&mut *tx)
            .await
            .unwrap();
        let err = tx.commit().await.unwrap_err();
        assert!(err.to_string().contains("unbalanced"), "{err}");
    }

    // 3. Reversal transition (posted -> reversed with reversed_by_id) IS permitted by DB trigger.
    {
        let mut tx = app.store.begin(c).await.unwrap();
        let rev_entry_id = visibooks_store::new_id();
        sqlx::query(
            "INSERT INTO journal_entries (id, company_id, period_id, entry_date, status, entry_type, source, kind, reversal_of_id, edit_revision, created_at, updated_at)
             VALUES ($1, $2, $3, '2026-01-15', 'draft', 'reversing', 'manual', 'normal', $4, 0, $5, $5)",
        )
        .bind(rev_entry_id)
        .bind(c)
        .bind(period_id)
        .bind(entry_id)
        .bind(t_post)
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO journal_lines (id, company_id, journal_entry_id, account_id, side, amount_cents, position, created_at, updated_at)
             VALUES ($1, $2, $3, $4, 'credit', 10000, 1, $6, $6),
                    ($5, $2, $3, $7, 'debit', 10000, 2, $6, $6)",
        )
        .bind(visibooks_store::new_id())
        .bind(c)
        .bind(rev_entry_id)
        .bind(cash)
        .bind(visibooks_store::new_id())
        .bind(t_post)
        .bind(rev)
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query("UPDATE journal_entries SET status = 'posted', posted_at = $2 WHERE id = $1")
            .bind(rev_entry_id)
            .bind(t_post)
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("UPDATE journal_entries SET status = 'reversed', reversed_by_id = $2 WHERE id = $1")
            .bind(entry_id)
            .bind(rev_entry_id)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
}

#[tokio::test]
async fn concurrent_saves_and_posts_porting_journal_concurrency_spec() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2000-01-01").await;
    let cash = create_account(&app, &owner, c, json!({ "name": "Cash", "account_type": "asset" })).await;
    let rev = create_account(&app, &owner, c, json!({ "name": "Revenue", "account_type": "revenue" })).await;

    // 1. Two concurrent saves with the same expected_edit_version: exactly one succeeds, one gets edit_conflict.
    let draft1 = create_draft(&app, &owner, c, None, "2026-01-15", "Original", cash, rev, 10_000).await;
    let id1 = Uuid::parse_str(draft1["id"].as_str().unwrap()).unwrap();
    let v1 = draft1["edit_version"].as_str().unwrap().to_owned();

    let (r1, r2) = tokio::join!(
        app.run(
            &owner,
            c,
            "journal.update",
            json!({ "id": id1, "expected_edit_version": v1, "memo": "Writer 0" })
        ),
        app.run(
            &owner,
            c,
            "journal.update",
            json!({ "id": id1, "expected_edit_version": v1, "memo": "Writer 1" })
        )
    );

    let (winner, loser) = match (r1, r2) {
        (Ok(w), Err(l)) | (Err(l), Ok(w)) => (w, l),
        (Ok(_), Ok(_)) => panic!("both concurrent saves succeeded"),
        (Err(e1), Err(e2)) => panic!("both concurrent saves failed: {e1} / {e2}"),
    };
    assert_eq!(loser.code(), "edit_conflict");
    let persisted = TestApp::ok(app.run(&owner, c, "journal.get", json!({ "id": id1 })).await);
    assert_eq!(persisted["journal_entry"]["memo"], winner["journal_entry"]["memo"]);

    // 2. Two concurrent posts with the same expected_edit_version: exactly one posts, loser gets entry_not_draft.
    let draft2 = create_draft(&app, &owner, c, None, "2026-01-16", "To post", cash, rev, 20_000).await;
    let id2 = Uuid::parse_str(draft2["id"].as_str().unwrap()).unwrap();
    let v2 = draft2["edit_version"].as_str().unwrap().to_owned();

    let (p1, p2) = tokio::join!(
        app.run(
            &owner,
            c,
            "journal.post",
            json!({ "id": id2, "expected_edit_version": v2 })
        ),
        app.run(
            &owner,
            c,
            "journal.post",
            json!({ "id": id2, "expected_edit_version": v2 })
        )
    );

    let loser = match (p1, p2) {
        (Ok(_), Err(l)) | (Err(l), Ok(_)) => l,
        (Ok(_), Ok(_)) => panic!("both concurrent posts succeeded"),
        (Err(e1), Err(e2)) => panic!("both concurrent posts failed: {e1} / {e2}"),
    };
    assert_eq!(loser.code(), "entry_not_draft");

    let evs = TestApp::ok(app.run(&owner, c, "event.list", json!({ "entity_id": id2 })).await);
    let post_events = evs["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "journal.posted")
        .count();
    assert_eq!(post_events, 1, "exactly one journal.posted audit event");
}

#[tokio::test]
async fn duplicate_and_set_contact_work_across_statuses() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2000-01-01").await;
    let cash = create_account(&app, &owner, c, json!({ "name": "Cash", "account_type": "asset" })).await;
    let rev = create_account(&app, &owner, c, json!({ "name": "Revenue", "account_type": "revenue" })).await;

    let orig = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create",
            json!({
                "entry_date": "2026-01-15",
                "memo": "Monthly retainer",
                "entry_type": "adjusting",
                "lines": [
                    { "account_id": cash, "side": "debit", "amount": 40_000, "memo": "Cash" },
                    { "account_id": rev, "side": "credit", "amount": 40_000, "memo": "Retainer" }
                ]
            }),
        )
        .await,
    )["journal_entry"]
        .clone();
    let orig_id = Uuid::parse_str(orig["id"].as_str().unwrap()).unwrap();
    let period_id = Uuid::parse_str(orig["period_id"].as_str().unwrap()).unwrap();
    TestApp::ok(app.run(&owner, c, "journal.post", json!({ "id": orig_id })).await);

    // Duplicate posted adjusting entry -> new manual adjusting draft.
    let dup =
        TestApp::ok(app.run(&owner, c, "journal.duplicate", json!({ "id": orig_id })).await)["journal_entry"].clone();
    assert_ne!(dup["id"], orig["id"]);
    assert_eq!(dup["status"], "draft");
    assert_eq!(dup["source"], "manual");
    assert_eq!(dup["entry_type"], "adjusting");
    assert_eq!(dup["period_id"], orig["period_id"]);
    assert_eq!(dup["entry_date"], "2026-01-15");
    assert_eq!(dup["memo"], "Monthly retainer");
    assert_eq!(dup["lines"].as_array().unwrap().len(), 2);

    // Duplicate a reversing entry -> entry_type becomes standard.
    let rev_id = visibooks_store::new_id();
    {
        let mut tx = app.store.begin(c).await.unwrap();
        sqlx::query(
            "INSERT INTO journal_entries (id, company_id, period_id, entry_date, memo, status, entry_type, source, kind, edit_revision, created_at, updated_at)
             VALUES ($1, $2, $3, '2026-01-15', 'Reversal of: X', 'draft', 'reversing', 'import', 'normal', 0, $4, $4)",
        )
        .bind(rev_id)
        .bind(c)
        .bind(period_id)
        .bind(app.now())
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO journal_lines (id, company_id, journal_entry_id, account_id, side, amount_cents, position, created_at, updated_at)
             VALUES ($1, $2, $3, $4, 'credit', 1000, 1, $6, $6),
                    ($5, $2, $3, $7, 'debit', 1000, 2, $6, $6)",
        )
        .bind(visibooks_store::new_id())
        .bind(c)
        .bind(rev_id)
        .bind(cash)
        .bind(visibooks_store::new_id())
        .bind(app.now())
        .bind(rev)
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query("UPDATE journal_entries SET status = 'posted', posted_at = $2 WHERE id = $1")
            .bind(rev_id)
            .bind(app.now())
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    let dup_rev =
        TestApp::ok(app.run(&owner, c, "journal.duplicate", json!({ "id": rev_id })).await)["journal_entry"].clone();
    assert_eq!(dup_rev["entry_type"], "standard");
    assert_eq!(dup_rev["source"], "manual");
    assert_eq!(dup_rev["status"], "draft");

    // set_contact works on posted entry (and can clear back to null).
    let contact_id: Uuid = TestApp::ok(
        app.run(
            &owner,
            c,
            "contact.create",
            json!({ "name": "Test Contact", "contact_type": "vendor" }),
        )
        .await,
    )["contact"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let tagged = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.set_contact",
            json!({ "id": orig_id, "contact_id": contact_id }),
        )
        .await,
    )["journal_entry"]
        .clone();
    assert_eq!(tagged["contact_id"], contact_id.to_string());

    // Repeating same contact_id is a no_change.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "journal.set_contact",
                json!({ "id": orig_id, "contact_id": contact_id })
            )
            .await
        ),
        "no_change"
    );

    // Omitting contact_id is invalid_input (must pass explicit null to clear).
    assert_eq!(
        code(
            app.run(&owner, c, "journal.set_contact", json!({ "id": orig_id }))
                .await
        ),
        "invalid_input"
    );

    let cleared = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.set_contact",
            json!({ "id": orig_id, "contact_id": null }),
        )
        .await,
    )["journal_entry"]
        .clone();
    assert!(cleared["contact_id"].is_null());

    // Clear the draft duplicates so the period can close, then verify duplicate into closed period is refused.
    TestApp::ok(app.run(&owner, c, "journal.delete", json!({ "id": dup["id"] })).await);
    TestApp::ok(
        app.run(&owner, c, "journal.delete", json!({ "id": dup_rev["id"] }))
            .await,
    );
    TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": period_id })).await);
    assert_eq!(
        code(app.run(&owner, c, "journal.duplicate", json!({ "id": orig_id })).await),
        "period_not_open"
    );
}

#[tokio::test]
async fn account_balances_account_guards_and_period_delete_guard() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2000-01-01").await;

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Cash", "number": "1000", "account_type": "asset" }),
    )
    .await;
    let rev = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Revenue", "number": "4000", "account_type": "revenue" }),
    )
    .await;
    let draft_only = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Draft Only", "number": "5000", "account_type": "expense" }),
    )
    .await;

    // Draft entry: does NOT affect posted balances, DOES block account.delete & account_type change & period.delete.
    let e_draft = create_draft(
        &app,
        &owner,
        c,
        None,
        "2026-01-10",
        "Draft exp",
        draft_only,
        cash,
        5_000,
    )
    .await;
    let jan_id = Uuid::parse_str(e_draft["period_id"].as_str().unwrap()).unwrap();

    // Posted entries on Jan 15 (+500.00) and Jan 25 (-200.00).
    let e1 = create_draft(&app, &owner, c, Some(jan_id), "2026-01-15", "Sale 1", cash, rev, 50_000).await;
    TestApp::ok(app.run(&owner, c, "journal.post", json!({ "id": e1["id"] })).await);

    let e2 = create_draft(&app, &owner, c, Some(jan_id), "2026-01-25", "Refund", rev, cash, 20_000).await;
    TestApp::ok(app.run(&owner, c, "journal.post", json!({ "id": e2["id"] })).await);

    // Store account_balances respects as_of and ignores drafts.
    {
        let mut tx = app.store.begin(c).await.unwrap();
        let bal_mid = journal::account_balances(&mut tx, Some(d(2026, 1, 20))).await.unwrap();
        assert_eq!(bal_mid.get(&draft_only), None, "draft lines excluded");
        assert_eq!(bal_mid[&cash].debit, Cents(50_000));
        assert_eq!(bal_mid[&cash].credit, Cents::ZERO);
        assert_eq!(bal_mid[&rev].credit, Cents(50_000));

        let bal_all = journal::account_balances(&mut tx, None).await.unwrap();
        assert_eq!(bal_all[&cash].net_debit(), Cents(30_000));
        assert_eq!(bal_all[&rev].net_credit(), Cents(30_000));
    }

    // account.list and account.get report live normal-balance-signed balances.
    let list = TestApp::ok(app.run(&owner, c, "account.list", empty()).await);
    let accts = list["accounts"].as_array().unwrap();
    assert_eq!(accts[0]["number"], "1000");
    assert_eq!(accts[0]["balance"], 30_000);
    assert_eq!(accts[1]["number"], "4000");
    assert_eq!(accts[1]["balance"], 30_000);
    assert_eq!(accts[2]["number"], "5000");
    assert_eq!(accts[2]["balance"], 0);

    let get_cash = TestApp::ok(app.run(&owner, c, "account.get", json!({ "id": cash })).await);
    assert_eq!(get_cash["account"]["balance"], 30_000);
    assert_eq!(get_cash["recent_lines"].as_array().unwrap().len(), 2);

    // account.deactivate refused on non-zero posted balance, allowed on zero-balance account.
    assert_eq!(
        code(app.run(&owner, c, "account.deactivate", json!({ "id": cash })).await),
        "account_has_balance"
    );
    // Zero out cash & revenue with a balancing entry -> deactivation now succeeds.
    let e3 = create_draft(
        &app,
        &owner,
        c,
        Some(jan_id),
        "2026-01-30",
        "Zero out",
        rev,
        cash,
        30_000,
    )
    .await;
    TestApp::ok(app.run(&owner, c, "journal.post", json!({ "id": e3["id"] })).await);
    TestApp::ok(app.run(&owner, c, "account.deactivate", json!({ "id": cash })).await);

    // account.update refuses changing account_type or normal_balance when journal lines exist (even draft).
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "account.update",
                json!({ "id": draft_only, "account_type": "asset" })
            )
            .await
        ),
        "account_has_journal_lines"
    );

    // account.delete refuses deleting an account with journal lines (even draft).
    assert_eq!(
        code(
            app.confirm(&owner, c, "account.delete", json!({ "id": draft_only }))
                .await
        ),
        "conflict"
    );

    // period.delete refuses deleting a period referenced by journal entries.
    assert_eq!(
        code(app.run(&owner, c, "period.delete", json!({ "id": jan_id })).await),
        "period_has_entries"
    );
}

#[tokio::test]
async fn permissions_preview_and_mcp_agent_boundaries() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let viewer = app.person("Viewer").await;
    let accountant = app.person("Accountant").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2000-01-01").await;
    app.grant(c, &viewer, Role::Viewer).await;
    app.grant(c, &accountant, Role::Accountant).await;

    let cash = create_account(&app, &owner, c, json!({ "name": "Cash", "account_type": "asset" })).await;
    let rev = create_account(&app, &owner, c, json!({ "name": "Revenue", "account_type": "revenue" })).await;

    // Preview of journal.create returns preview: true and creates nothing.
    let prev = TestApp::ok(
        app.preview(
            &accountant,
            c,
            "journal.create",
            json!({
                "entry_date": "2026-01-15",
                "memo": "Preview only",
                "lines": [
                    { "account_id": cash, "side": "debit", "amount": 5_000 },
                    { "account_id": rev, "side": "credit", "amount": 5_000 }
                ]
            }),
        )
        .await,
    );
    assert_eq!(prev["preview"], true);
    assert_eq!(
        TestApp::ok(app.run(&owner, c, "journal.list", empty()).await)["journal_entries"]
            .as_array()
            .unwrap()
            .len(),
        0
    );

    // Agent with Read + Prepare + Post can prepare drafts via MCP, CANNOT post (person_only).
    let (agent, key) = app
        .agent(c, &owner, &[Permission::Read, Permission::Prepare, Permission::Post])
        .await;
    let tools = mcp(&app, &key, json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })).await;
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"journal_list"));
    assert!(names.contains(&"journal_get"));
    assert!(names.contains(&"journal_create"));
    assert!(names.contains(&"journal_update"));
    assert!(names.contains(&"journal_delete"));
    assert!(names.contains(&"journal_duplicate"));
    assert!(names.contains(&"journal_set_contact"));
    assert!(!names.contains(&"journal_post"), "journal.post is person_only");

    // Agent creates draft via command (created_by is null).
    let agent_draft = create_draft(&app, &agent, c, None, "2026-01-15", "Agent draft", cash, rev, 8_000).await;
    assert!(agent_draft["created_by"].is_null());

    // Agent refused on journal.post (person_only); Accountant person signs off and posts!
    assert_eq!(
        code(
            app.run(&agent, c, "journal.post", json!({ "id": agent_draft["id"] }))
                .await
        ),
        "person_only"
    );
    let posted = TestApp::ok(
        app.run(&accountant, c, "journal.post", json!({ "id": agent_draft["id"] }))
            .await,
    );
    assert_eq!(posted["journal_entry"]["status"], "posted");

    // Viewer can read, refused on writes.
    TestApp::ok(app.run(&viewer, c, "journal.list", empty()).await);
    TestApp::ok(
        app.run(&viewer, c, "journal.get", json!({ "id": agent_draft["id"] }))
            .await,
    );
    assert_eq!(
        code(
            app.run(
                &viewer,
                c,
                "journal.create",
                json!({
                    "entry_date": "2026-01-15",
                    "lines": [
                        { "account_id": cash, "side": "debit", "amount": 100 },
                        { "account_id": rev, "side": "credit", "amount": 100 }
                    ]
                })
            )
            .await
        ),
        "forbidden"
    );
    assert_eq!(
        code(
            app.run(&viewer, c, "journal.post", json!({ "id": agent_draft["id"] }))
                .await
        ),
        "forbidden"
    );
    assert_eq!(
        code(
            app.run(
                &viewer,
                c,
                "journal.set_contact",
                json!({ "id": agent_draft["id"], "contact_id": Uuid::new_v4() })
            )
            .await
        ),
        "forbidden"
    );
}

#[tokio::test]
async fn posting_respects_the_ledger_start_date_in_settings() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let cash = create_account(&app, &owner, c, json!({ "name": "Cash", "account_type": "asset" })).await;
    let rev = create_account(&app, &owner, c, json!({ "name": "Revenue", "account_type": "revenue" })).await;
    let early = create_draft(&app, &owner, c, None, "2026-01-05", "Before start", cash, rev, 1_000).await;
    let late = create_draft(&app, &owner, c, None, "2026-01-20", "After start", cash, rev, 1_000).await;

    let mut tx = app.store.begin(c).await.unwrap();
    visibooks_store::settings::set_ledger_start_date(&mut tx, c, Some(d(2026, 1, 10)), app.now())
        .await
        .unwrap();
    tx.commit().await.unwrap();

    assert_eq!(
        code(app.run(&owner, c, "journal.post", json!({ "id": early["id"] })).await),
        "date_before_ledger_start"
    );
    TestApp::ok(app.run(&owner, c, "journal.post", json!({ "id": late["id"] })).await);
}

#[tokio::test]
async fn posting_is_refused_until_the_books_are_opened() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let cash = create_account(&app, &owner, c, json!({ "name": "Cash", "account_type": "asset" })).await;
    let rev = create_account(&app, &owner, c, json!({ "name": "Revenue", "account_type": "revenue" })).await;
    let entry = create_draft(&app, &owner, c, None, "2026-02-03", "First sale", cash, rev, 2_500).await;

    // Drafts can be prepared, but nothing posts until opening balances exist.
    assert_eq!(
        code(app.run(&owner, c, "journal.post", json!({ "id": entry["id"] })).await),
        "ledger_start_date_missing"
    );

    // "Start fresh": an opening balance of zero opens the books.
    app.open_books(&owner, c, "2026-01-01").await;
    let posted = TestApp::ok(app.run(&owner, c, "journal.post", json!({ "id": entry["id"] })).await);
    assert_eq!(posted["journal_entry"]["status"], "posted");
}

#[tokio::test]
async fn reverse_posts_swapped_reversing_entry_links_original_and_emits_event() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2000-01-01").await;
    let t_post = Utc.with_ymd_and_hms(2026, 1, 15, 9, 0, 0).unwrap();
    let t_rev = Utc.with_ymd_and_hms(2026, 1, 20, 15, 45, 0).unwrap();

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Cash", "number": "1000", "account_type": "asset" }),
    )
    .await;
    let rev = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Revenue", "number": "4000", "account_type": "revenue" }),
    )
    .await;
    let fee = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Fees", "number": "5200", "account_type": "expense" }),
    )
    .await;

    // Multi-line posted entry with custom positions and line memos.
    app.set_now(t_post);
    let draft = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create",
            json!({
                "entry_date": "2026-01-15",
                "memo": "Client invoice settlement",
                "lines": [
                    { "account_id": cash, "side": "debit", "amount": 9_700, "memo": "Net deposit", "position": 10 },
                    { "account_id": fee, "side": "debit", "amount": 300, "memo": "Processing fee", "position": 20 },
                    { "account_id": rev, "side": "credit", "amount": 10_000, "memo": "Gross sale", "position": 30 }
                ]
            }),
        )
        .await,
    )["journal_entry"]
        .clone();
    let orig_id = Uuid::parse_str(draft["id"].as_str().unwrap()).unwrap();
    TestApp::ok(app.run(&owner, c, "journal.post", json!({ "id": orig_id })).await);

    // Unconfirmed commit is refused (Confirmed tier).
    assert_eq!(
        code(app.run(&owner, c, "journal.reverse", json!({ "id": orig_id })).await),
        "needs_confirmation"
    );

    // Preview shows the exact reversing entry that would be posted, and rolls back cleanly.
    app.set_now(t_rev);
    let preview = TestApp::ok(
        app.preview(&owner, c, "journal.reverse", json!({ "id": orig_id }))
            .await,
    );
    assert_eq!(preview["preview"], true);
    let token = preview["confirm_token"]
        .as_str()
        .expect("preview returns confirm_token")
        .to_owned();
    assert_eq!(preview["journal_entry"]["status"], "reversed");
    assert_eq!(preview["journal_entry"]["reversed_by_id"], preview["reversal"]["id"]);
    assert_eq!(preview["reversal"]["status"], "posted");
    assert_eq!(preview["reversal"]["entry_type"], "reversing");
    assert_eq!(preview["reversal"]["memo"], "Reversal of: Client invoice settlement");
    assert_eq!(preview["reversal"]["entry_date"], "2026-01-15");
    assert_eq!(preview["reversal"]["reversal_of_id"], orig_id.to_string());
    assert_eq!(preview["reversal"]["lines"][0]["side"], "credit");
    assert_eq!(preview["reversal"]["lines"][0]["amount"], 9_700);
    assert_eq!(preview["reversal"]["lines"][0]["position"], 10);

    // After preview, DB is untouched: original is still posted, only 1 entry exists, balances intact.
    let still_posted =
        TestApp::ok(app.run(&owner, c, "journal.get", json!({ "id": orig_id })).await)["journal_entry"].clone();
    assert_eq!(still_posted["status"], "posted");
    assert!(still_posted["reversed_by_id"].is_null());
    assert_eq!(
        TestApp::ok(app.run(&owner, c, "journal.list", empty()).await)["journal_entries"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // Commit with the confirm_token (ports journal_entries_spec.rb POST reverse).
    let committed = TestApp::ok(
        visibooks_server::commands::run(
            &app.state,
            &owner,
            c,
            "journal.reverse",
            json!({ "id": orig_id }),
            visibooks_server::commands::Mode::Commit {
                confirm_token: Some(token.clone()),
            },
        )
        .await,
    );
    let orig_after = &committed["journal_entry"];
    let reversal = &committed["reversal"];
    let reversal_id = Uuid::parse_str(reversal["id"].as_str().unwrap()).unwrap();

    assert_eq!(orig_after["status"], "reversed");
    assert_eq!(orig_after["reversed_by_id"], reversal_id.to_string());

    assert_eq!(reversal["status"], "posted");
    assert_eq!(reversal["entry_type"], "reversing");
    assert_eq!(reversal["source"], "manual");
    assert_eq!(reversal["kind"], "normal");
    assert_eq!(reversal["period_id"], orig_after["period_id"]);
    assert_eq!(reversal["entry_date"], "2026-01-15");
    assert_eq!(reversal["memo"], "Reversal of: Client invoice settlement");
    assert_eq!(reversal["reversal_of_id"], orig_id.to_string());
    assert!(reversal["reversed_by_id"].is_null());
    assert_eq!(reversal["posted_at"], json!(t_rev));
    assert_eq!(reversal["total_debits"], 10_000);
    assert_eq!(reversal["total_credits"], 10_000);

    // Lines are swapped in exact same positions with original memos preserved.
    let rev_lines = reversal["lines"].as_array().unwrap();
    assert_eq!(rev_lines.len(), 3);
    assert_eq!(rev_lines[0]["account_id"], cash.to_string());
    assert_eq!(rev_lines[0]["side"], "credit");
    assert_eq!(rev_lines[0]["amount"], 9_700);
    assert_eq!(rev_lines[0]["memo"], "Net deposit");
    assert_eq!(rev_lines[0]["position"], 10);

    assert_eq!(rev_lines[1]["account_id"], fee.to_string());
    assert_eq!(rev_lines[1]["side"], "credit");
    assert_eq!(rev_lines[1]["amount"], 300);
    assert_eq!(rev_lines[1]["memo"], "Processing fee");
    assert_eq!(rev_lines[1]["position"], 20);

    assert_eq!(rev_lines[2]["account_id"], rev.to_string());
    assert_eq!(rev_lines[2]["side"], "debit");
    assert_eq!(rev_lines[2]["amount"], 10_000);
    assert_eq!(rev_lines[2]["memo"], "Gross sale");
    assert_eq!(rev_lines[2]["position"], 30);

    // Audit event journal.reversed with journal_entry_id and reversal_id appears on both entries.
    assert_eq!(committed["event_ids"].as_array().unwrap().len(), 1);
    let orig_events = orig_after["events"].as_array().unwrap();
    assert_eq!(orig_events[0]["kind"], "journal.reversed");
    assert_eq!(orig_events[0]["payload"]["journal_entry_id"], orig_id.to_string());
    assert_eq!(orig_events[0]["payload"]["reversal_id"], reversal_id.to_string());
    assert!(orig_events[0]["payload"].get("void_reversal").is_none());

    let rev_events = reversal["events"].as_array().unwrap();
    assert_eq!(rev_events.len(), 1);
    assert_eq!(rev_events[0]["kind"], "journal.reversed");
    assert_eq!(rev_events[0]["payload"]["reversal_id"], reversal_id.to_string());

    // Same-date reversal nets every affected account balance to zero.
    {
        let mut tx = app.store.begin(c).await.unwrap();
        let bals = journal::account_balances(&mut tx, Some(d(2026, 1, 15))).await.unwrap();
        assert_eq!(bals[&cash].net_debit(), Cents::ZERO);
        assert_eq!(bals[&fee].net_debit(), Cents::ZERO);
        assert_eq!(bals[&rev].net_credit(), Cents::ZERO);
    }

    // Reusing confirm_token is refused.
    assert_eq!(
        code(
            visibooks_server::commands::run(
                &app.state,
                &owner,
                c,
                "journal.reverse",
                json!({ "id": orig_id }),
                visibooks_server::commands::Mode::Commit {
                    confirm_token: Some(token),
                },
            )
            .await
        ),
        "bad_confirm_token"
    );

    // Preserves non-manual source and handles blank memo as "Reversal".
    let period_id = Uuid::parse_str(orig_after["period_id"].as_str().unwrap()).unwrap();
    let imported_id = visibooks_store::new_id();
    {
        let mut tx = app.store.begin(c).await.unwrap();
        sqlx::query(
            "INSERT INTO journal_entries (id, company_id, period_id, entry_date, memo, status, entry_type, source, kind, edit_revision, created_at, updated_at)
             VALUES ($1, $2, $3, '2026-01-18', NULL, 'draft', 'standard', 'import', 'normal', 0, $4, $4)",
        )
        .bind(imported_id)
        .bind(c)
        .bind(period_id)
        .bind(t_post)
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO journal_lines (id, company_id, journal_entry_id, account_id, side, amount_cents, position, created_at, updated_at)
             VALUES ($1, $2, $3, $4, 'debit', 2500, 1, $6, $6),
                    ($5, $2, $3, $7, 'credit', 2500, 2, $6, $6)",
        )
        .bind(visibooks_store::new_id())
        .bind(c)
        .bind(imported_id)
        .bind(cash)
        .bind(visibooks_store::new_id())
        .bind(t_post)
        .bind(rev)
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query("UPDATE journal_entries SET status = 'posted', posted_at = $2 WHERE id = $1")
            .bind(imported_id)
            .bind(t_post)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    let imp_rev = TestApp::ok(
        app.confirm(&owner, c, "journal.reverse", json!({ "id": imported_id }))
            .await,
    )["reversal"]
        .clone();
    assert_eq!(imp_rev["source"], "import");
    assert_eq!(imp_rev["memo"], "Reversal");
}

#[tokio::test]
async fn reverse_refuses_draft_already_reversed_reversing_entry_and_closed_period() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2000-01-01").await;
    let jan = create_period(&app, &owner, c, "January 2026", "2026-01-01", "2026-01-31").await;
    let cash = create_account(&app, &owner, c, json!({ "name": "Cash", "account_type": "asset" })).await;
    let rev = create_account(&app, &owner, c, json!({ "name": "Revenue", "account_type": "revenue" })).await;

    // 1. Draft entry refused with entry_not_posted.
    let draft = create_draft(&app, &owner, c, Some(jan), "2026-01-10", "Draft", cash, rev, 5_000).await;
    assert_eq!(
        code(
            app.preview(&owner, c, "journal.reverse", json!({ "id": draft["id"] }))
                .await
        ),
        "entry_not_posted"
    );

    // 2. Post and reverse once -> reversing again refused with entry_already_reversed.
    TestApp::ok(app.run(&owner, c, "journal.post", json!({ "id": draft["id"] })).await);
    let rev_res = TestApp::ok(
        app.confirm(&owner, c, "journal.reverse", json!({ "id": draft["id"] }))
            .await,
    );
    let reversal_id = rev_res["reversal"]["id"].as_str().unwrap();

    assert_eq!(
        code(
            app.preview(&owner, c, "journal.reverse", json!({ "id": draft["id"] }))
                .await
        ),
        "entry_already_reversed"
    );

    // 3. Cannot reverse a reversing entry.
    assert_eq!(
        code(
            app.preview(&owner, c, "journal.reverse", json!({ "id": reversal_id }))
                .await
        ),
        "cannot_reverse_reversal"
    );

    // 4. Closed period refuses normal reverse with period_not_open.
    let e2 = create_draft(
        &app,
        &owner,
        c,
        Some(jan),
        "2026-01-20",
        "Before close",
        cash,
        rev,
        8_000,
    )
    .await;
    TestApp::ok(app.run(&owner, c, "journal.post", json!({ "id": e2["id"] })).await);
    TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": jan })).await);

    assert_eq!(
        code(
            app.preview(&owner, c, "journal.reverse", json!({ "id": e2["id"] }))
                .await
        ),
        "period_not_open"
    );
}

#[tokio::test]
async fn void_reverse_in_open_period_preserves_closed_period_balances_porting_period_lock_void_spec() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2000-01-01").await;

    // Matches spec/services/books/period_lock_void_spec.rb:
    // January period (will be closed) and March period (current open period).
    let jan = create_period(&app, &owner, c, "January 2026", "2026-01-01", "2026-01-31").await;
    let mar = create_period(&app, &owner, c, "March 2026", "2026-03-01", "2026-03-31").await;

    let expense = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Office Supplies", "number": "5100", "account_type": "expense" }),
    )
    .await;
    let ap = create_account(
        &app,
        &owner,
        c,
        json!({
            "name": "Accounts Payable",
            "number": "2000",
            "account_type": "liability",
            "sub_type": "other_liability"
        }),
    )
    .await;

    // 1. Post bill-like entry in January (Dr Expense $1,000, Cr AP $1,000).
    let bill_je = create_draft(
        &app,
        &owner,
        c,
        Some(jan),
        "2026-01-15",
        "Bill #1001 - Vendor",
        expense,
        ap,
        100_000,
    )
    .await;
    let bill_je_id = Uuid::parse_str(bill_je["id"].as_str().unwrap()).unwrap();
    TestApp::ok(app.run(&owner, c, "journal.post", json!({ "id": bill_je_id })).await);

    // 2. Close January period.
    TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": jan })).await);

    // Normal reverse is refused because January is closed.
    assert_eq!(
        code(
            app.preview(&owner, c, "journal.reverse", json!({ "id": bill_je_id }))
                .await
        ),
        "period_not_open"
    );

    // 3. Void-reverse on March 2 in March open period (explicit period_id).
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 2, 11, 0, 0).unwrap());
    let void_input = json!({
        "id": bill_je_id,
        "void_date": "2026-03-02",
        "period_id": mar
    });

    // Unconfirmed commit refused.
    assert_eq!(
        code(app.run(&owner, c, "journal.void_reverse", void_input.clone()).await),
        "needs_confirmation"
    );

    // Preview shows the void reversal in March without modifying the DB.
    let preview = TestApp::ok(app.preview(&owner, c, "journal.void_reverse", void_input.clone()).await);
    assert_eq!(preview["preview"], true);
    assert_eq!(preview["reversal"]["period_id"], mar.to_string());
    assert_eq!(preview["reversal"]["entry_date"], "2026-03-02");
    assert_eq!(preview["reversal"]["memo"], "Void reversal of: Bill #1001 - Vendor");

    // Commit void reversal.
    let res = TestApp::ok(app.confirm(&owner, c, "journal.void_reverse", void_input).await);
    let orig_after = &res["journal_entry"];
    let reversal = &res["reversal"];
    let reversal_id = Uuid::parse_str(reversal["id"].as_str().unwrap()).unwrap();

    // 4. Original JE is marked reversed, linked to reversal, and stays dated in closed January.
    assert_eq!(orig_after["status"], "reversed");
    assert_eq!(orig_after["period_id"], jan.to_string());
    assert_eq!(orig_after["entry_date"], "2026-01-15");
    assert_eq!(orig_after["reversed_by_id"], reversal_id.to_string());

    // 5. Reversal JE is posted in March period, dated March 2, type reversing, lines swapped.
    assert_eq!(reversal["status"], "posted");
    assert_eq!(reversal["entry_type"], "reversing");
    assert_eq!(reversal["period_id"], mar.to_string());
    assert_eq!(reversal["entry_date"], "2026-03-02");
    assert_eq!(reversal["memo"], "Void reversal of: Bill #1001 - Vendor");
    assert_eq!(reversal["reversal_of_id"], bill_je_id.to_string());
    assert_eq!(reversal["lines"][0]["account_id"], expense.to_string());
    assert_eq!(reversal["lines"][0]["side"], "credit");
    assert_eq!(reversal["lines"][0]["amount"], 100_000);
    assert_eq!(reversal["lines"][1]["account_id"], ap.to_string());
    assert_eq!(reversal["lines"][1]["side"], "debit");
    assert_eq!(reversal["lines"][1]["amount"], 100_000);

    // Event payload flags void_reversal: true.
    let ev = &orig_after["events"][0];
    assert_eq!(ev["kind"], "journal.reversed");
    assert_eq!(ev["payload"]["journal_entry_id"], bill_je_id.to_string());
    assert_eq!(ev["payload"]["reversal_id"], reversal_id.to_string());
    assert_eq!(ev["payload"]["void_reversal"], true);

    // 6. As-of Jan 31 (closed period end): AP & Expense STILL reflect the bill ($1,000)!
    // 7. As-of March 2 (void date): AP & Expense net to zero!
    {
        let mut tx = app.store.begin(c).await.unwrap();
        let jan_bals = journal::account_balances(&mut tx, Some(d(2026, 1, 31))).await.unwrap();
        assert_eq!(jan_bals[&ap].net_credit(), Cents(100_000));
        assert_eq!(jan_bals[&expense].net_debit(), Cents(100_000));

        let mar_bals = journal::account_balances(&mut tx, Some(d(2026, 3, 2))).await.unwrap();
        assert_eq!(mar_bals[&ap].net_credit(), Cents::ZERO);
        assert_eq!(mar_bals[&expense].net_debit(), Cents::ZERO);
    }

    // Cannot void-reverse again or void-reverse the reversing entry.
    assert_eq!(
        code(
            app.preview(
                &owner,
                c,
                "journal.void_reverse",
                json!({ "id": bill_je_id, "void_date": "2026-03-03", "period_id": mar })
            )
            .await
        ),
        "entry_already_reversed"
    );
    assert_eq!(
        code(
            app.preview(
                &owner,
                c,
                "journal.void_reverse",
                json!({ "id": reversal_id, "void_date": "2026-03-03", "period_id": mar })
            )
            .await
        ),
        "cannot_reverse_reversal"
    );
}

#[tokio::test]
async fn void_reverse_validation_auto_period_ledger_start_and_closed_target() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    let jan = create_period(&app, &owner, c, "January 2026", "2026-01-01", "2026-01-31").await;
    let feb = create_period(&app, &owner, c, "February 2026", "2026-02-01", "2026-02-28").await;
    let cash = create_account(&app, &owner, c, json!({ "name": "Cash", "account_type": "asset" })).await;
    let rev = create_account(&app, &owner, c, json!({ "name": "Revenue", "account_type": "revenue" })).await;

    let mut tx = app.store.begin(c).await.unwrap();
    visibooks_store::settings::set_ledger_start_date(&mut tx, c, Some(d(2026, 1, 1)), app.now())
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let e1 = create_draft(
        &app,
        &owner,
        c,
        Some(jan),
        "2026-01-20",
        "Debit note",
        cash,
        rev,
        30_000,
    )
    .await;
    let e1_id = Uuid::parse_str(e1["id"].as_str().unwrap()).unwrap();
    // Draft refused even when period_id is omitted (and does not auto-create April period).
    assert_eq!(
        code(
            app.preview(
                &owner,
                c,
                "journal.void_reverse",
                json!({ "id": e1_id, "void_date": "2026-04-05" })
            )
            .await
        ),
        "entry_not_posted"
    );
    assert_eq!(
        TestApp::ok(app.run(&owner, c, "period.list", empty()).await)["periods"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    TestApp::ok(app.run(&owner, c, "journal.post", json!({ "id": e1_id })).await);
    TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": jan })).await);

    // Closed target period refused (explicit and omitted).
    assert_eq!(
        code(
            app.preview(
                &owner,
                c,
                "journal.void_reverse",
                json!({ "id": e1_id, "void_date": "2026-01-25", "period_id": jan })
            )
            .await
        ),
        "period_not_open"
    );
    assert_eq!(
        code(
            app.preview(
                &owner,
                c,
                "journal.void_reverse",
                json!({ "id": e1_id, "void_date": "2026-01-25" })
            )
            .await
        ),
        "period_not_open"
    );

    // void_date outside chosen period refused.
    assert_eq!(
        code(
            app.preview(
                &owner,
                c,
                "journal.void_reverse",
                json!({ "id": e1_id, "void_date": "2026-03-05", "period_id": feb })
            )
            .await
        ),
        "date_outside_period"
    );

    // void_date before ledger_start_date refused.
    let dec = create_period(&app, &owner, c, "December 2025", "2025-12-01", "2025-12-31").await;
    assert_eq!(
        code(
            app.preview(
                &owner,
                c,
                "journal.void_reverse",
                json!({ "id": e1_id, "void_date": "2025-12-15", "period_id": dec })
            )
            .await
        ),
        "date_before_ledger_start"
    );

    // Omitting period_id auto-creates the open calendar-month period ("March 2026").
    let res = TestApp::ok(
        app.confirm(
            &owner,
            c,
            "journal.void_reverse",
            json!({ "id": e1_id, "void_date": "2026-03-05" }),
        )
        .await,
    );
    assert_eq!(res["reversal"]["entry_date"], "2026-03-05");
    assert_eq!(res["reversal"]["memo"], "Void reversal of: Debit note");
    let periods = TestApp::ok(app.run(&owner, c, "period.list", empty()).await);
    assert!(
        periods["periods"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["name"] == "March 2026")
    );
}

#[tokio::test]
async fn reversal_permissions_person_only_rls_and_concurrency() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let viewer = app.person("Viewer").await;
    let accountant = app.person("Accountant").await;
    let c1 = app.company(&owner).await;
    app.open_books(&owner, c1, "2000-01-01").await;
    let c2 = app.company(&owner).await;
    app.grant(c1, &viewer, Role::Viewer).await;
    app.grant(c1, &accountant, Role::Accountant).await;

    let cash = create_account(&app, &owner, c1, json!({ "name": "Cash", "account_type": "asset" })).await;
    let rev = create_account(
        &app,
        &owner,
        c1,
        json!({ "name": "Revenue", "account_type": "revenue" }),
    )
    .await;
    let foreign_period = create_period(&app, &owner, c2, "March 2026", "2026-03-01", "2026-03-31").await;

    let e1 = create_draft(&app, &owner, c1, None, "2026-01-15", "Entry 1", cash, rev, 15_000).await;
    let e1_id = Uuid::parse_str(e1["id"].as_str().unwrap()).unwrap();
    TestApp::ok(app.run(&owner, c1, "journal.post", json!({ "id": e1_id })).await);

    // Agent with Read + Prepare + Post does NOT see journal_reverse or journal_void_reverse in MCP,
    // and direct calls are refused with person_only.
    let (agent, key) = app
        .agent(c1, &owner, &[Permission::Read, Permission::Prepare, Permission::Post])
        .await;
    let tools = mcp(&app, &key, json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })).await;
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(!names.contains(&"journal_reverse"), "journal.reverse is person_only");
    assert!(
        !names.contains(&"journal_void_reverse"),
        "journal.void_reverse is person_only"
    );

    assert_eq!(
        code(app.preview(&agent, c1, "journal.reverse", json!({ "id": e1_id })).await),
        "person_only"
    );
    assert_eq!(
        code(
            app.preview(
                &agent,
                c1,
                "journal.void_reverse",
                json!({ "id": e1_id, "void_date": "2026-03-01" })
            )
            .await
        ),
        "person_only"
    );

    // Viewer lacks Post permission -> forbidden.
    assert_eq!(
        code(
            app.preview(&viewer, c1, "journal.reverse", json!({ "id": e1_id }))
                .await
        ),
        "forbidden"
    );
    assert_eq!(
        code(
            app.preview(
                &viewer,
                c1,
                "journal.void_reverse",
                json!({ "id": e1_id, "void_date": "2026-03-01" })
            )
            .await
        ),
        "forbidden"
    );

    // RLS isolation: cannot reverse c1 entry from c2, cannot void-reverse into c2's period.
    assert_eq!(
        code(app.preview(&owner, c2, "journal.reverse", json!({ "id": e1_id })).await),
        "not_found"
    );
    assert_eq!(
        code(
            app.preview(
                &owner,
                c1,
                "journal.void_reverse",
                json!({ "id": e1_id, "void_date": "2026-03-10", "period_id": foreign_period })
            )
            .await
        ),
        "period_not_found"
    );

    // Accountant (has Post) can preview and commit a reversal.
    // Two concurrent commits with distinct confirm tokens: exactly one wins, loser gets entry_already_reversed.
    let p1 = TestApp::ok(
        app.preview(&accountant, c1, "journal.reverse", json!({ "id": e1_id }))
            .await,
    );
    let t1 = p1["confirm_token"].as_str().unwrap().to_owned();
    // Advance clock by 1s so second confirm_token has a distinct signature/hash.
    app.set_now(app.now() + chrono::Duration::seconds(1));
    let p2 = TestApp::ok(app.preview(&owner, c1, "journal.reverse", json!({ "id": e1_id })).await);
    let t2 = p2["confirm_token"].as_str().unwrap().to_owned();
    assert_ne!(t1, t2);

    let (r1, r2) = tokio::join!(
        visibooks_server::commands::run(
            &app.state,
            &accountant,
            c1,
            "journal.reverse",
            json!({ "id": e1_id }),
            visibooks_server::commands::Mode::Commit {
                confirm_token: Some(t1),
            },
        ),
        visibooks_server::commands::run(
            &app.state,
            &owner,
            c1,
            "journal.reverse",
            json!({ "id": e1_id }),
            visibooks_server::commands::Mode::Commit {
                confirm_token: Some(t2),
            },
        ),
    );
    let loser = match (r1, r2) {
        (Ok(_), Err(l)) | (Err(l), Ok(_)) => l,
        (Ok(_), Ok(_)) => panic!("both concurrent reversals succeeded"),
        (Err(a), Err(b)) => panic!("both concurrent reversals failed: {a} / {b}"),
    };
    assert_eq!(loser.code(), "entry_already_reversed");

    let evs = TestApp::ok(app.run(&owner, c1, "event.list", json!({ "entity_id": e1_id })).await);
    let rev_events = evs["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "journal.reversed")
        .count();
    assert_eq!(rev_events, 1, "exactly one journal.reversed audit event");
}

async fn rest_command(app: &TestApp, person_id: Uuid, company: Uuid, name: &str, input: Value) -> (StatusCode, Value) {
    let req = Request::post(format!("/api/companies/{company}/commands/{name}"))
        .header("x-dev-person", person_id.to_string())
        .header("content-type", "application/json")
        .body(Body::from(json!({ "input": input }).to_string()))
        .unwrap();
    let res = visibooks_server::router(app.state.clone()).oneshot(req).await.unwrap();
    let status = res.status();
    let body: Value = serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    (status, body)
}

#[tokio::test]
async fn edit_conflict_and_entry_not_draft_return_409_with_current_edit_version_for_rest_and_mcp() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let owner_id = match owner {
        visibooks_server::Actor::Person { person_id } => person_id,
        _ => unreachable!(),
    };
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2000-01-01").await;
    let cash = create_account(&app, &owner, c, json!({ "name": "Cash", "account_type": "asset" })).await;
    let rev = create_account(&app, &owner, c, json!({ "name": "Revenue", "account_type": "revenue" })).await;
    let (_, agent_key) = app.agent(c, &owner, &[Permission::Read, Permission::Prepare]).await;

    let draft = create_draft(&app, &owner, c, None, "2026-01-15", "Initial", cash, rev, 10_000).await;
    let id = draft["id"].as_str().unwrap().to_owned();
    let v1 = draft["edit_version"].as_str().unwrap().to_owned();

    // Advance revision to v2.
    let updated = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.update",
            json!({ "id": id, "expected_edit_version": v1, "memo": "Second" }),
        )
        .await,
    )["journal_entry"]
        .clone();
    let v2 = updated["edit_version"].as_str().unwrap().to_owned();
    assert_ne!(v1, v2);

    // 1. REST edit_conflict on update -> HTTP 409 with structured current_edit_version.
    let (status, body) = rest_command(
        &app,
        owner_id,
        c,
        "journal.update",
        json!({ "id": id, "expected_edit_version": v1, "memo": "Stale" }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "edit_conflict");
    assert_eq!(body["error"]["current_edit_version"], v2);

    // 2. REST edit_conflict on delete and post -> HTTP 409 with structured current_edit_version.
    let (status, body) = rest_command(
        &app,
        owner_id,
        c,
        "journal.delete",
        json!({ "id": id, "expected_edit_version": v1 }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "edit_conflict");
    assert_eq!(body["error"]["current_edit_version"], v2);

    let (status, body) = rest_command(
        &app,
        owner_id,
        c,
        "journal.post",
        json!({ "id": id, "expected_edit_version": v1 }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "edit_conflict");
    assert_eq!(body["error"]["current_edit_version"], v2);

    // 3. MCP edit_conflict on journal_update -> isError with structured current_edit_version.
    let mcp_res = mcp(
        &app,
        &agent_key,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "journal_update",
                "arguments": { "id": id, "expected_edit_version": v1, "memo": "Stale MCP" }
            }
        }),
    )
    .await;
    assert_eq!(mcp_res["result"]["isError"], true);
    let mcp_err: Value = serde_json::from_str(mcp_res["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(mcp_err["code"], "edit_conflict");
    assert_eq!(mcp_err["current_edit_version"], v2);

    // Post the entry -> revision advances to v3 and status becomes posted.
    let posted = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.post",
            json!({ "id": id, "expected_edit_version": v2 }),
        )
        .await,
    )["journal_entry"]
        .clone();
    let v3 = posted["edit_version"].as_str().unwrap().to_owned();
    assert_ne!(v2, v3);

    // 4. REST entry_not_draft on update, delete, post -> HTTP 409 with structured current_edit_version.
    for (cmd, input) in [
        ("journal.update", json!({ "id": id, "memo": "After post" })),
        ("journal.delete", json!({ "id": id })),
        ("journal.post", json!({ "id": id })),
    ] {
        let (status, body) = rest_command(&app, owner_id, c, cmd, input).await;
        assert_eq!(status, StatusCode::CONFLICT, "{cmd}");
        assert_eq!(body["error"]["code"], "entry_not_draft", "{cmd}");
        assert_eq!(body["error"]["current_edit_version"], v3, "{cmd}");
    }

    // 5. MCP entry_not_draft on journal_delete -> isError with structured current_edit_version.
    let mcp_res = mcp(
        &app,
        &agent_key,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "journal_delete",
                "arguments": { "id": id }
            }
        }),
    )
    .await;
    assert_eq!(mcp_res["result"]["isError"], true);
    let mcp_err: Value = serde_json::from_str(mcp_res["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(mcp_err["code"], "entry_not_draft");
    assert_eq!(mcp_err["current_edit_version"], v3);
}

// ── Issue #18: Linked journal adjustments ─────────────────────────────────────

#[tokio::test]
async fn linked_adjustment_lifecycle_idempotency_tombstone_and_post_retry() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let accountant = app.person("Accountant").await;
    let c = app.company(&owner).await;
    app.grant(c, &accountant, Role::Accountant).await;
    app.open_books(&owner, c, "2000-01-01").await;

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1000", "name": "Cash", "account_type": "asset" }),
    )
    .await;
    let income = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "4000", "name": "Revenue", "account_type": "revenue" }),
    )
    .await;
    let period = create_period(&app, &owner, c, "January 2026", "2026-01-01", "2026-01-31").await;

    // 1. Capabilities advertise linked_adjustment_drafts and conditional_journal_edits.
    let caps = TestApp::ok(app.run(&owner, c, "capabilities.get", empty()).await);
    assert_eq!(caps["capabilities"]["linked_adjustment_drafts"], true);
    assert_eq!(caps["capabilities"]["conditional_journal_edits"], true);

    // 2. Post an eligible manual journal entry.
    let src_draft = create_draft(&app, &owner, c, Some(period), "2026-01-15", "Sale", cash, income, 1000).await;
    let src_id = Uuid::parse_str(src_draft["id"].as_str().unwrap()).unwrap();

    // Draft is not eligible yet.
    assert_eq!(src_draft["can_create_adjustment"], false);
    assert_eq!(src_draft["adjustment_unavailable_reason"], "entry_not_posted");

    let posted = TestApp::ok(app.run(&owner, c, "journal.post", json!({ "id": src_id })).await);
    assert_eq!(posted["journal_entry"]["can_create_adjustment"], true);
    assert_eq!(posted["journal_entry"]["adjustment_unavailable_reason"], Value::Null);

    // 3. Preview does not persist the adjustment or idempotency key.
    let prev = TestApp::ok(
        app.preview(
            &owner,
            c,
            "journal.create_adjustment",
            json!({
                "id": src_id,
                "period_id": period,
                "entry_date": "2026-01-20",
                "reason": "  Reclass expense  ",
                "idempotency_key": "test-key",
            }),
        )
        .await,
    );
    assert_eq!(prev["preview"], true);
    assert_eq!(prev["journal_entry"]["status"], "draft");
    let src_after_preview = TestApp::ok(app.run(&owner, c, "journal.get", json!({ "id": src_id })).await);
    assert_eq!(src_after_preview["journal_entry"]["adjustment_ids"], json!([]));

    // 4. Create the empty linked adjusting draft.
    let created = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create_adjustment",
            json!({
                "id": src_id,
                "period_id": period,
                "entry_date": "2026-01-20",
                "reason": "  Reclass expense  ",
                "idempotency_key": "test-key",
            }),
        )
        .await,
    );
    assert_eq!(created["replayed"], false);
    let draft = &created["journal_entry"];
    let draft_id = Uuid::parse_str(draft["id"].as_str().unwrap()).unwrap();
    assert_eq!(draft["status"], "draft");
    assert_eq!(draft["entry_type"], "adjusting");
    assert_eq!(draft["source"], "manual");
    assert_eq!(draft["kind"], "normal");
    assert_eq!(draft["adjusts_entry_id"], src_id.to_string());
    assert_eq!(draft["adjustment_reason"], "Reclass expense");
    assert_eq!(draft["memo"], format!("Adjustment of #{src_id}: Reclass expense"));
    assert_eq!(draft["lines"], json!([]));

    // 5. Idempotent retry returns the same draft without emitting another journal.adjustment_created.
    let retried = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create_adjustment",
            json!({
                "id": src_id,
                "period_id": period,
                "entry_date": "2026-01-20",
                "reason": "Reclass expense",
                "idempotency_key": "test-key",
            }),
        )
        .await,
    );
    assert_eq!(retried["replayed"], true);
    assert_eq!(retried["journal_entry"]["id"], draft["id"]);

    let evs = TestApp::ok(app.run(&owner, c, "event.list", json!({ "entity_id": draft_id })).await);
    let created_events = evs["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "journal.adjustment_created")
        .count();
    assert_eq!(created_events, 1);

    // 6. Different input or different actor with the same key -> idempotency_conflict.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "journal.create_adjustment",
                json!({
                    "id": src_id,
                    "period_id": period,
                    "entry_date": "2026-01-20",
                    "reason": "Different",
                    "idempotency_key": "test-key",
                }),
            )
            .await
        ),
        "idempotency_conflict"
    );
    assert_eq!(
        code(
            app.run(
                &accountant,
                c,
                "journal.create_adjustment",
                json!({
                    "id": src_id,
                    "period_id": period,
                    "entry_date": "2026-01-20",
                    "reason": "Reclass expense",
                    "idempotency_key": "test-key",
                }),
            )
            .await
        ),
        "idempotency_conflict"
    );

    // Source detail lists adjustment_ids and includes the adjustment_created event.
    let src_detail = TestApp::ok(app.run(&owner, c, "journal.get", json!({ "id": src_id })).await);
    assert_eq!(src_detail["journal_entry"]["adjustment_ids"], json!([draft_id]));
    assert!(
        src_detail["journal_entry"]["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["kind"] == "journal.adjustment_created")
    );

    // 7. Deleting the draft leaves a tombstone; reusing the key refuses idempotency_conflict.
    TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.delete",
            json!({ "id": draft_id, "expected_edit_version": draft["edit_version"] }),
        )
        .await,
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "journal.create_adjustment",
                json!({
                    "id": src_id,
                    "period_id": period,
                    "entry_date": "2026-01-20",
                    "reason": "Reclass expense",
                    "idempotency_key": "test-key",
                }),
            )
            .await
        ),
        "idempotency_conflict"
    );
    let src_after_del = TestApp::ok(app.run(&owner, c, "journal.get", json!({ "id": src_id })).await);
    assert_eq!(src_after_del["journal_entry"]["adjustment_ids"], json!([]));

    // 8. Retries remain valid after the adjustment is posted AND after the source becomes ineligible (reversed).
    let adj2 = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create_adjustment",
            json!({
                "id": src_id,
                "period_id": period,
                "entry_date": "2026-01-21",
                "reason": "Post and retry",
                "idempotency_key": "post-retry-key",
            }),
        )
        .await,
    );
    let adj2_id = Uuid::parse_str(adj2["journal_entry"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.update",
            json!({
                "id": adj2_id,
                "lines": [
                    { "account_id": cash, "side": "credit", "amount": 100 },
                    { "account_id": income, "side": "debit", "amount": 100 },
                ]
            }),
        )
        .await,
    );
    TestApp::ok(app.run(&owner, c, "journal.post", json!({ "id": adj2_id })).await);

    // Reverse the source so it is no longer eligible for new adjustments.
    TestApp::ok(app.confirm(&owner, c, "journal.reverse", json!({ "id": src_id })).await);

    // Retry with the same key and inputs STILL returns the existing posted adjustment.
    let retry_after_post_and_rev = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create_adjustment",
            json!({
                "id": src_id,
                "period_id": period,
                "entry_date": "2026-01-21",
                "reason": "Post and retry",
                "idempotency_key": "post-retry-key",
            }),
        )
        .await,
    );
    assert_eq!(retry_after_post_and_rev["replayed"], true);
    assert_eq!(retry_after_post_and_rev["journal_entry"]["id"], adj2_id.to_string());
    assert_eq!(retry_after_post_and_rev["journal_entry"]["status"], "posted");
}

#[tokio::test]
async fn linked_adjustment_eligibility_reasons_closed_origin_and_cross_company() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let other_owner = app.person("Other").await;
    let c = app.company(&owner).await;
    let c_other = app.company(&other_owner).await;
    app.open_books(&owner, c, "2000-01-01").await;
    app.open_books(&other_owner, c_other, "2000-01-01").await;

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1000", "name": "Cash", "account_type": "asset", "sub_type": "cash" }),
    )
    .await;
    let income = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "4000", "name": "Revenue", "account_type": "revenue" }),
    )
    .await;
    let ar = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1100", "name": "Accounts Receivable", "account_type": "asset", "sub_type": "accounts_receivable" }),
    )
    .await;
    let jan = create_period(&app, &owner, c, "January 2026", "2026-01-01", "2026-01-31").await;
    let feb = create_period(&app, &owner, c, "February 2026", "2026-02-01", "2026-02-28").await;
    let foreign_period = create_period(&app, &other_owner, c_other, "Jan Other", "2026-01-01", "2026-01-31").await;

    // 1. Draft entry -> entry_not_posted.
    let draft = create_draft(&app, &owner, c, Some(jan), "2026-01-15", "Sale", cash, income, 1000).await;
    let src_id = Uuid::parse_str(draft["id"].as_str().unwrap()).unwrap();
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "journal.create_adjustment",
                json!({
                    "id": src_id,
                    "period_id": jan,
                    "entry_date": "2026-01-20",
                    "reason": "Draft check",
                    "idempotency_key": "k-draft",
                }),
            )
            .await
        ),
        "entry_not_posted"
    );

    TestApp::ok(app.run(&owner, c, "journal.post", json!({ "id": src_id })).await);

    // 2. Input validations: blank reason, >2000 chars, invalid key, date outside period, invalid date/period types.
    for bad in [
        json!({ "id": src_id, "period_id": jan, "entry_date": "2026-01-20", "reason": "   ", "idempotency_key": "k-v1" }),
        json!({ "id": src_id, "period_id": jan, "entry_date": "2026-01-20", "reason": "x".repeat(2001), "idempotency_key": "k-v2" }),
        json!({ "id": src_id, "period_id": jan, "entry_date": "2026-02-30", "reason": "Bad date", "idempotency_key": "k-v3" }),
        json!({ "id": src_id, "period_id": [jan], "entry_date": "2026-01-20", "reason": "Bad period", "idempotency_key": "k-v4" }),
        json!({ "id": src_id, "period_id": jan, "entry_date": "2026-01-20", "reason": "Missing key", "idempotency_key": Value::Null }),
        json!({ "id": src_id, "period_id": jan, "entry_date": "2026-01-20", "reason": "Bad key", "idempotency_key": "bad key!" }),
        json!({ "id": src_id, "period_id": jan, "entry_date": "2026-01-20", "reason": "Too long key", "idempotency_key": "a".repeat(129) }),
    ] {
        assert_eq!(
            code(app.run(&owner, c, "journal.create_adjustment", bad).await),
            "invalid_input"
        );
    }

    // Date outside target period -> date_outside_period.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "journal.create_adjustment",
                json!({
                    "id": src_id,
                    "period_id": jan,
                    "entry_date": "2026-02-15",
                    "reason": "Wrong month",
                    "idempotency_key": "k-outside",
                }),
            )
            .await
        ),
        "date_outside_period"
    );

    // 3. Cross-company source and cross-company target period are rejected.
    assert_eq!(
        code(
            app.run(
                &other_owner,
                c_other,
                "journal.create_adjustment",
                json!({
                    "id": src_id,
                    "period_id": foreign_period,
                    "entry_date": "2026-01-20",
                    "reason": "Cross company source",
                    "idempotency_key": "k-cross-src",
                }),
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
                "journal.create_adjustment",
                json!({
                    "id": src_id,
                    "period_id": foreign_period,
                    "entry_date": "2026-01-20",
                    "reason": "Cross company period",
                    "idempotency_key": "k-cross-period",
                }),
            )
            .await
        ),
        "period_not_found"
    );

    // 4. Control account source -> restricted_account.
    let ar_draft = create_draft(&app, &owner, c, Some(jan), "2026-01-16", "AR entry", ar, income, 500).await;
    let ar_id = Uuid::parse_str(ar_draft["id"].as_str().unwrap()).unwrap();
    let ar_posted = TestApp::ok(app.run(&owner, c, "journal.post", json!({ "id": ar_id })).await);
    assert_eq!(ar_posted["journal_entry"]["can_create_adjustment"], false);
    assert_eq!(
        ar_posted["journal_entry"]["adjustment_unavailable_reason"],
        "restricted_account"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "journal.create_adjustment",
                json!({
                    "id": ar_id,
                    "period_id": jan,
                    "entry_date": "2026-01-20",
                    "reason": "AR adjust",
                    "idempotency_key": "k-ar",
                }),
            )
            .await
        ),
        "restricted_account"
    );

    // 5. Inactive account on source -> restricted_account.
    //    Zero out the account's net balance with a second posted entry so
    //    account.deactivate succeeds while misc_id remains posted and unreversed.
    let misc = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "5010", "name": "Misc Expense", "account_type": "expense" }),
    )
    .await;
    let misc_draft = create_draft(&app, &owner, c, Some(jan), "2026-01-16", "Misc", misc, cash, 300).await;
    let misc_id = Uuid::parse_str(misc_draft["id"].as_str().unwrap()).unwrap();
    TestApp::ok(app.run(&owner, c, "journal.post", json!({ "id": misc_id })).await);
    let misc_offset = create_draft(&app, &owner, c, Some(jan), "2026-01-16", "Misc offset", cash, misc, 300).await;
    let misc_offset_id = Uuid::parse_str(misc_offset["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.run(&owner, c, "journal.post", json!({ "id": misc_offset_id }))
            .await,
    );
    TestApp::ok(app.run(&owner, c, "account.deactivate", json!({ "id": misc })).await);
    let misc_detail = TestApp::ok(app.run(&owner, c, "journal.get", json!({ "id": misc_id })).await);
    assert_eq!(misc_detail["journal_entry"]["can_create_adjustment"], false);
    assert_eq!(
        misc_detail["journal_entry"]["adjustment_unavailable_reason"],
        "restricted_account"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "journal.create_adjustment",
                json!({
                    "id": misc_id,
                    "period_id": jan,
                    "entry_date": "2026-01-20",
                    "reason": "Inactive source",
                    "idempotency_key": "k-inactive",
                }),
            )
            .await
        ),
        "restricted_account"
    );

    // 6. CSV-imported entry -> source_workflow_entry.
    use base64::Engine;
    let csv_bytes = "date,account,debit,credit,memo\n2026-01-17,1000,25.00,,CSV in\n2026-01-17,4000,,25.00,CSV in\n";
    let csv_prev = TestApp::ok(
        app.run(
            &owner,
            c,
            "csv_import.preview",
            json!({
                "filename": "import.csv",
                "content_base64": base64::engine::general_purpose::STANDARD.encode(csv_bytes),
            }),
        )
        .await,
    );
    let upload_id = csv_prev["csv_upload_id"].as_str().unwrap();
    let csv_conf = TestApp::ok(
        app.run(&owner, c, "csv_import.confirm", json!({ "id": upload_id }))
            .await,
    );
    let csv_entry_id = Uuid::parse_str(csv_conf["journal_entries"][0]["id"].as_str().unwrap()).unwrap();
    let csv_posted = TestApp::ok(app.run(&owner, c, "journal.post", json!({ "id": csv_entry_id })).await);
    assert_eq!(csv_posted["journal_entry"]["can_create_adjustment"], false);
    assert_eq!(
        csv_posted["journal_entry"]["adjustment_unavailable_reason"],
        "source_workflow_entry"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "journal.create_adjustment",
                json!({
                    "id": csv_entry_id,
                    "period_id": jan,
                    "entry_date": "2026-01-20",
                    "reason": "CSV adjust",
                    "idempotency_key": "k-csv",
                }),
            )
            .await
        ),
        "source_workflow_entry"
    );

    // 7. Reversed original -> entry_reversed; reversing entry -> source_workflow_entry.
    let to_rev = create_draft(
        &app,
        &owner,
        c,
        Some(jan),
        "2026-01-18",
        "To reverse",
        cash,
        income,
        400,
    )
    .await;
    let to_rev_id = Uuid::parse_str(to_rev["id"].as_str().unwrap()).unwrap();
    TestApp::ok(app.run(&owner, c, "journal.post", json!({ "id": to_rev_id })).await);
    let rev_res = TestApp::ok(
        app.confirm(&owner, c, "journal.reverse", json!({ "id": to_rev_id }))
            .await,
    );
    let reversal_id = Uuid::parse_str(rev_res["reversal"]["id"].as_str().unwrap()).unwrap();

    assert_eq!(
        rev_res["journal_entry"]["adjustment_unavailable_reason"],
        "entry_reversed"
    );
    assert_eq!(
        rev_res["reversal"]["adjustment_unavailable_reason"],
        "source_workflow_entry"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "journal.create_adjustment",
                json!({
                    "id": to_rev_id,
                    "period_id": jan,
                    "entry_date": "2026-01-20",
                    "reason": "Reversed adjust",
                    "idempotency_key": "k-rev-orig",
                }),
            )
            .await
        ),
        "entry_reversed"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "journal.create_adjustment",
                json!({
                    "id": reversal_id,
                    "period_id": jan,
                    "entry_date": "2026-01-20",
                    "reason": "Reversal adjust",
                    "idempotency_key": "k-rev-entry",
                }),
            )
            .await
        ),
        "source_workflow_entry"
    );

    // 8. Closed original period with an explicitly selected open target period succeeds.
    TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": jan })).await);
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "journal.create_adjustment",
                json!({
                    "id": src_id,
                    "period_id": jan,
                    "entry_date": "2026-01-20",
                    "reason": "Into closed Jan",
                    "idempotency_key": "k-closed-jan",
                }),
            )
            .await
        ),
        "period_not_open"
    );
    let feb_adj = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create_adjustment",
            json!({
                "id": src_id,
                "period_id": feb,
                "entry_date": "2026-02-10",
                "reason": "Adjust closed Jan in Feb",
                "idempotency_key": "k-open-feb",
            }),
        )
        .await,
    );
    assert_eq!(feb_adj["journal_entry"]["period_id"], feb.to_string());
    assert_eq!(feb_adj["journal_entry"]["entry_date"], "2026-02-10");
}

#[tokio::test]
async fn linked_adjustment_validates_target_accounts_segments_immutability_and_source_recheck() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let other = app.person("Other").await;
    let c = app.company(&owner).await;
    let c_other = app.company(&other).await;
    app.open_books(&owner, c, "2000-01-01").await;

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1000", "name": "Cash", "account_type": "asset", "sub_type": "cash" }),
    )
    .await;
    let income = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "4000", "name": "Revenue", "account_type": "revenue" }),
    )
    .await;
    let control_ar = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1100", "name": "AR", "account_type": "asset", "sub_type": "accounts_receivable" }),
    )
    .await;
    let foreign_acct = create_account(
        &app,
        &other,
        c_other,
        json!({ "number": "1000", "name": "Other Cash", "account_type": "asset" }),
    )
    .await;
    let period = create_period(&app, &owner, c, "January 2026", "2026-01-01", "2026-01-31").await;

    let src = create_draft(
        &app,
        &owner,
        c,
        Some(period),
        "2026-01-15",
        "Original",
        cash,
        income,
        1000,
    )
    .await;
    let src_id = Uuid::parse_str(src["id"].as_str().unwrap()).unwrap();
    TestApp::ok(app.run(&owner, c, "journal.post", json!({ "id": src_id })).await);

    // 1. Cannot forge adjustment link through journal.create.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "journal.create",
                json!({
                    "period_id": period,
                    "entry_date": "2026-01-20",
                    "adjusts_entry_id": src_id,
                    "adjustment_reason": "Forged",
                    "lines": [
                        { "account_id": cash, "side": "credit", "amount": 100 },
                        { "account_id": income, "side": "debit", "amount": 100 },
                    ]
                }),
            )
            .await
        ),
        "invalid_input"
    );

    let created = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create_adjustment",
            json!({
                "id": src_id,
                "period_id": period,
                "entry_date": "2026-01-20",
                "reason": "Reclass expense",
                "idempotency_key": "k-edit-rules",
            }),
        )
        .await,
    );
    let draft_id = Uuid::parse_str(created["journal_entry"]["id"].as_str().unwrap()).unwrap();
    let v0 = created["journal_entry"]["edit_version"].as_str().unwrap().to_owned();

    // 2. Cannot mutate adjusts_entry_id / adjustment_reason via journal.update or direct SQL;
    //    cannot change entry_type away from adjusting.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "journal.update",
                json!({ "id": draft_id, "adjustment_reason": "Tampered" }),
            )
            .await
        ),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "journal.update",
                json!({ "id": draft_id, "entry_type": "standard" }),
            )
            .await
        ),
        "adjustment_entry_type_immutable"
    );
    {
        let mut tx = app.store.begin(c).await.unwrap();
        let err = sqlx::query("UPDATE journal_entries SET adjustment_reason = 'SQL tamper' WHERE id = $1")
            .bind(draft_id)
            .execute(&mut *tx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("immutable"), "unexpected SQL error: {err}");
        tx.rollback().await.unwrap();
    }

    // 3. Rejected target accounts (control or foreign) roll back without advancing edit_version.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "journal.update",
                json!({
                    "id": draft_id,
                    "expected_edit_version": v0,
                    "lines": [
                        { "account_id": control_ar, "side": "debit", "amount": 100 },
                        { "account_id": income, "side": "credit", "amount": 100 },
                    ]
                }),
            )
            .await
        ),
        "restricted_account"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "journal.update",
                json!({
                    "id": draft_id,
                    "expected_edit_version": v0,
                    "lines": [
                        { "account_id": foreign_acct, "side": "debit", "amount": 100 },
                        { "account_id": income, "side": "credit", "amount": 100 },
                    ]
                }),
            )
            .await
        ),
        "account_not_found"
    );
    let after_reject = TestApp::ok(app.run(&owner, c, "journal.get", json!({ "id": draft_id })).await);
    assert_eq!(after_reject["journal_entry"]["edit_version"], v0);
    assert_eq!(after_reject["journal_entry"]["lines"], json!([]));

    // 4. Empty linked draft cannot post, but can update its memo while source is eligible.
    assert_eq!(
        code(app.run(&owner, c, "journal.post", json!({ "id": draft_id })).await),
        "no_lines"
    );
    let memo_updated = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.update",
            json!({ "id": draft_id, "expected_edit_version": v0, "memo": "Refined memo" }),
        )
        .await,
    );
    assert_eq!(memo_updated["journal_entry"]["memo"], "Refined memo");

    // 5. Segments: enable segmentation, require a segment type on cash, verify closed segment
    //    is refused on edit, missing required segment is refused on post, and open segment posts cleanly.
    TestApp::ok(
        app.run(&owner, c, "settings.update", json!({ "segmentation_enabled": true }))
            .await,
    );
    let seg_type = TestApp::ok(
        app.run(
            &owner,
            c,
            "segment_type.create",
            json!({ "name": "Department", "code": "dept" }),
        )
        .await,
    );
    let seg_type_id = Uuid::parse_str(seg_type["segment_type"]["id"].as_str().unwrap()).unwrap();
    let open_seg = TestApp::ok(
        app.run(
            &owner,
            c,
            "segment.create",
            json!({ "segment_type_id": seg_type_id, "name": "Ops", "code": "OPS" }),
        )
        .await,
    );
    let open_seg_id = Uuid::parse_str(open_seg["segment"]["id"].as_str().unwrap()).unwrap();
    let closed_seg = TestApp::ok(
        app.run(
            &owner,
            c,
            "segment.create",
            json!({ "segment_type_id": seg_type_id, "name": "Legacy", "code": "OLD", "status": "closed" }),
        )
        .await,
    );
    let closed_seg_id = Uuid::parse_str(closed_seg["segment"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.run(
            &owner,
            c,
            "segment_requirement.set",
            json!({ "account_id": cash, "segment_type_ids": [seg_type_id] }),
        )
        .await,
    );

    // Closed segment refused on linked adjustment edit.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "journal.update",
                json!({
                    "id": draft_id,
                    "lines": [
                        {
                            "account_id": cash,
                            "side": "credit",
                            "amount": 100,
                            "segments": [{ "segment_type_id": seg_type_id, "segment_id": closed_seg_id }],
                        },
                        { "account_id": income, "side": "debit", "amount": 100 },
                    ]
                }),
            )
            .await
        ),
        "closed_segment"
    );

    // Save lines without required segment -> succeeds as draft, refused at post.
    let saved_no_seg = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.update",
            json!({
                "id": draft_id,
                "lines": [
                    { "account_id": cash, "side": "credit", "amount": 100 },
                    { "account_id": income, "side": "debit", "amount": 100 },
                ]
            }),
        )
        .await,
    );
    let v_no_seg = saved_no_seg["journal_entry"]["edit_version"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "journal.post",
                json!({ "id": draft_id, "expected_edit_version": v_no_seg }),
            )
            .await
        ),
        "missing_required_segment"
    );

    // Attach open segment and post -> succeeds, source unchanged, balance nets to 900.
    let saved_with_seg = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.update",
            json!({
                "id": draft_id,
                "expected_edit_version": v_no_seg,
                "lines": [
                    {
                        "account_id": cash,
                        "side": "credit",
                        "amount": 100,
                        "segments": [{ "segment_type_id": seg_type_id, "segment_id": open_seg_id }],
                    },
                    { "account_id": income, "side": "debit", "amount": 100 },
                ]
            }),
        )
        .await,
    );
    let v_with_seg = saved_with_seg["journal_entry"]["edit_version"]
        .as_str()
        .unwrap()
        .to_owned();
    let posted_adj = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.post",
            json!({ "id": draft_id, "expected_edit_version": v_with_seg }),
        )
        .await,
    );
    assert_eq!(posted_adj["journal_entry"]["status"], "posted");

    let src_still = TestApp::ok(app.run(&owner, c, "journal.get", json!({ "id": src_id })).await);
    assert_eq!(src_still["journal_entry"]["total_debits"], 1000);
    let tb = TestApp::ok(
        app.run(&owner, c, "report.trial_balance", json!({ "as_of": "2026-01-31" }))
            .await,
    );
    let cash_row = tb["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["account_id"] == cash.to_string())
        .unwrap();
    assert_eq!(cash_row["balance"], 900);

    // 6. Re-checks source eligibility on save and post (reversing source invalidates pending draft).
    let pending = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create_adjustment",
            json!({
                "id": src_id,
                "period_id": period,
                "entry_date": "2026-01-22",
                "reason": "Pending before reversal",
                "idempotency_key": "k-recheck",
            }),
        )
        .await,
    );
    let pending_id = Uuid::parse_str(pending["journal_entry"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.update",
            json!({
                "id": pending_id,
                "lines": [
                    {
                        "account_id": cash,
                        "side": "credit",
                        "amount": 50,
                        "segments": [{ "segment_type_id": seg_type_id, "segment_id": open_seg_id }],
                    },
                    { "account_id": income, "side": "debit", "amount": 50 },
                ]
            }),
        )
        .await,
    );
    TestApp::ok(app.confirm(&owner, c, "journal.reverse", json!({ "id": src_id })).await);

    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "journal.update",
                json!({ "id": pending_id, "memo": "Not valid now" }),
            )
            .await
        ),
        "entry_reversed"
    );
    assert_eq!(
        code(app.run(&owner, c, "journal.post", json!({ "id": pending_id })).await),
        "entry_reversed"
    );
    let pending_after = TestApp::ok(app.run(&owner, c, "journal.get", json!({ "id": pending_id })).await);
    assert_eq!(pending_after["journal_entry"]["status"], "draft");
    assert_ne!(pending_after["journal_entry"]["memo"], "Not valid now");

    // 7. Re-checks target line accounts on post if an account becomes a control sub-type after save,
    //    even while the source entry itself remains eligible.
    let bank = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1020", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let mut_acct = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1090", "name": "Other Asset", "account_type": "asset", "sub_type": "other_asset" }),
    )
    .await;
    let src2 = create_draft(&app, &owner, c, Some(period), "2026-01-23", "Src2", bank, income, 500).await;
    let src2_id = Uuid::parse_str(src2["id"].as_str().unwrap()).unwrap();
    TestApp::ok(app.run(&owner, c, "journal.post", json!({ "id": src2_id })).await);
    let adj3 = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create_adjustment",
            json!({
                "id": src2_id,
                "period_id": period,
                "entry_date": "2026-01-24",
                "reason": "Later restricted",
                "idempotency_key": "k-later-restricted",
            }),
        )
        .await,
    );
    let adj3_id = Uuid::parse_str(adj3["journal_entry"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.update",
            json!({
                "id": adj3_id,
                "lines": [
                    { "account_id": mut_acct, "side": "debit", "amount": 50 },
                    { "account_id": income, "side": "credit", "amount": 50 },
                ]
            }),
        )
        .await,
    );
    // Reclassify target account to a control sub-type -> posting the adjustment is refused.
    TestApp::ok(
        app.run(
            &owner,
            c,
            "account.update",
            json!({ "id": mut_acct, "sub_type": "fixed_asset" }),
        )
        .await,
    );
    assert_eq!(
        code(app.run(&owner, c, "journal.post", json!({ "id": adj3_id })).await),
        "restricted_account"
    );
}

#[tokio::test]
async fn linked_adjustment_permissions_agent_prepare_mcp_and_rls() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let viewer = app.person("Viewer").await;
    let c1 = app.company(&owner).await;
    let c2 = app.company(&owner).await;
    app.grant(c1, &viewer, Role::Viewer).await;
    app.open_books(&owner, c1, "2000-01-01").await;
    app.open_books(&owner, c2, "2000-01-01").await;

    let cash1 = create_account(&app, &owner, c1, json!({ "name": "Cash", "account_type": "asset" })).await;
    let rev1 = create_account(&app, &owner, c1, json!({ "name": "Rev", "account_type": "revenue" })).await;
    let p1 = create_period(&app, &owner, c1, "Jan 1", "2026-01-01", "2026-01-31").await;
    let e1 = create_draft(&app, &owner, c1, Some(p1), "2026-01-15", "E1", cash1, rev1, 1000).await;
    let e1_id = Uuid::parse_str(e1["id"].as_str().unwrap()).unwrap();
    TestApp::ok(app.run(&owner, c1, "journal.post", json!({ "id": e1_id })).await);

    let cash2 = create_account(&app, &owner, c2, json!({ "name": "Cash", "account_type": "asset" })).await;
    let rev2 = create_account(&app, &owner, c2, json!({ "name": "Rev", "account_type": "revenue" })).await;
    let p2 = create_period(&app, &owner, c2, "Jan 2", "2026-01-01", "2026-01-31").await;
    let e2 = create_draft(&app, &owner, c2, Some(p2), "2026-01-15", "E2", cash2, rev2, 2000).await;
    let e2_id = Uuid::parse_str(e2["id"].as_str().unwrap()).unwrap();
    TestApp::ok(app.run(&owner, c2, "journal.post", json!({ "id": e2_id })).await);

    // 1. Viewer cannot create adjustments and journal.get does not advertise the action.
    let viewer_get = TestApp::ok(app.run(&viewer, c1, "journal.get", json!({ "id": e1_id })).await);
    assert_eq!(viewer_get["journal_entry"]["can_create_adjustment"], false);
    assert_eq!(
        viewer_get["journal_entry"]["adjustment_unavailable_reason"],
        "insufficient_permission"
    );
    assert_eq!(
        code(
            app.run(
                &viewer,
                c1,
                "journal.create_adjustment",
                json!({
                    "id": e1_id,
                    "period_id": p1,
                    "entry_date": "2026-01-20",
                    "reason": "Viewer attempt",
                    "idempotency_key": "k-viewer",
                }),
            )
            .await
        ),
        "forbidden"
    );

    // 2. Read-only agent cannot create adjustments and does not see can_create_adjustment == true.
    let (read_agent, _) = app.agent(c1, &owner, &[Permission::Read]).await;
    let read_get = TestApp::ok(app.run(&read_agent, c1, "journal.get", json!({ "id": e1_id })).await);
    assert_eq!(read_get["journal_entry"]["can_create_adjustment"], false);
    assert_eq!(
        read_get["journal_entry"]["adjustment_unavailable_reason"],
        "insufficient_permission"
    );
    assert_eq!(
        code(
            app.run(
                &read_agent,
                c1,
                "journal.create_adjustment",
                json!({
                    "id": e1_id,
                    "period_id": p1,
                    "entry_date": "2026-01-20",
                    "reason": "Read agent",
                    "idempotency_key": "k-read-agent",
                }),
            )
            .await
        ),
        "mutation_not_authorized"
    );

    // 3. Prepare-scoped agent CAN create and edit a linked adjustment draft (including via MCP),
    //    while posting remains person-only.
    let (prep_agent, prep_key) = app.agent(c1, &owner, &[Permission::Read, Permission::Prepare]).await;
    let prep_get = TestApp::ok(app.run(&prep_agent, c1, "journal.get", json!({ "id": e1_id })).await);
    assert_eq!(prep_get["journal_entry"]["can_create_adjustment"], true);

    let tools = mcp(
        &app,
        &prep_key,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
    )
    .await;
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"journal_create_adjustment"));

    let mcp_call = mcp(
        &app,
        &prep_key,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "journal_create_adjustment",
                "arguments": {
                    "id": e1_id,
                    "period_id": p1,
                    "entry_date": "2026-01-20",
                    "reason": "Agent prepared",
                    "idempotency_key": "shared-key-across-companies",
                }
            }
        }),
    )
    .await;
    let agent_adj_id = Uuid::parse_str(
        mcp_call["result"]["structuredContent"]["journal_entry"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    TestApp::ok(
        app.run(
            &prep_agent,
            c1,
            "journal.update",
            json!({
                "id": agent_adj_id,
                "lines": [
                    { "account_id": cash1, "side": "credit", "amount": 50 },
                    { "account_id": rev1, "side": "debit", "amount": 50 },
                ]
            }),
        )
        .await,
    );
    assert_eq!(
        code(
            app.run(&prep_agent, c1, "journal.post", json!({ "id": agent_adj_id }))
                .await
        ),
        "person_only"
    );
    // Person signs off and posts the agent's adjustment draft.
    TestApp::ok(app.run(&owner, c1, "journal.post", json!({ "id": agent_adj_id })).await);

    // 4. RLS scopes adjustment_requests by company: c2 can reuse the same idempotency_key independently,
    //    and unscoped queries see 0 rows.
    let c2_adj = TestApp::ok(
        app.run(
            &owner,
            c2,
            "journal.create_adjustment",
            json!({
                "id": e2_id,
                "period_id": p2,
                "entry_date": "2026-01-20",
                "reason": "Company 2 adjustment",
                "idempotency_key": "shared-key-across-companies",
            }),
        )
        .await,
    );
    assert_eq!(c2_adj["replayed"], false);

    let mut unscoped = app.store.begin_unscoped().await.unwrap();
    let visible: i64 = sqlx::query_scalar("SELECT count(*) FROM adjustment_requests")
        .fetch_one(&mut *unscoped)
        .await
        .unwrap();
    assert_eq!(visible, 0, "unscoped query must see 0 adjustment_requests rows");
    unscoped.rollback().await.unwrap();
}

#[tokio::test]
async fn linked_adjustment_concurrent_retries_and_conflicting_key() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2000-01-01").await;

    let cash = create_account(&app, &owner, c, json!({ "name": "Cash", "account_type": "asset" })).await;
    let rev = create_account(&app, &owner, c, json!({ "name": "Revenue", "account_type": "revenue" })).await;
    let period = create_period(&app, &owner, c, "January 2026", "2026-01-01", "2026-01-31").await;

    let src = create_draft(&app, &owner, c, Some(period), "2026-01-15", "Original", cash, rev, 1000).await;
    let src_id = Uuid::parse_str(src["id"].as_str().unwrap()).unwrap();
    TestApp::ok(app.run(&owner, c, "journal.post", json!({ "id": src_id })).await);

    // 1. Port of journal_concurrency_spec.rb: simultaneous identical retries create
    //    exactly one adjustment draft and exactly one journal.adjustment_created event.
    let req = json!({
        "id": src_id,
        "period_id": period,
        "entry_date": "2026-01-20",
        "reason": "Reclass",
        "idempotency_key": "concurrent-key",
    });
    let (r1, r2) = tokio::join!(
        app.run(&owner, c, "journal.create_adjustment", req.clone()),
        app.run(&owner, c, "journal.create_adjustment", req),
    );
    let a = TestApp::ok(r1);
    let b = TestApp::ok(r2);
    let id_a = a["journal_entry"]["id"].as_str().unwrap();
    let id_b = b["journal_entry"]["id"].as_str().unwrap();
    assert_eq!(id_a, id_b, "both concurrent retries must return the same draft id");

    let src_detail = TestApp::ok(app.run(&owner, c, "journal.get", json!({ "id": src_id })).await);
    assert_eq!(
        src_detail["journal_entry"]["adjustment_ids"].as_array().unwrap().len(),
        1
    );

    let adj_uuid = Uuid::parse_str(id_a).unwrap();
    let evs = TestApp::ok(app.run(&owner, c, "event.list", json!({ "entity_id": adj_uuid })).await);
    let created_count = evs["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "journal.adjustment_created")
        .count();
    assert_eq!(created_count, 1, "exactly one journal.adjustment_created audit event");

    // 2. Simultaneous requests with the same key and different inputs: one wins, one gets idempotency_conflict.
    let (c1, c2) = tokio::join!(
        app.run(
            &owner,
            c,
            "journal.create_adjustment",
            json!({
                "id": src_id,
                "period_id": period,
                "entry_date": "2026-01-20",
                "reason": "Reason A",
                "idempotency_key": "concurrent-conflict-key",
            }),
        ),
        app.run(
            &owner,
            c,
            "journal.create_adjustment",
            json!({
                "id": src_id,
                "period_id": period,
                "entry_date": "2026-01-20",
                "reason": "Reason B",
                "idempotency_key": "concurrent-conflict-key",
            }),
        ),
    );
    let loser = match (c1, c2) {
        (Ok(_), Err(l)) | (Err(l), Ok(_)) => l,
        (Ok(_), Ok(_)) => panic!("both conflicting concurrent requests succeeded"),
        (Err(e1), Err(e2)) => panic!("both conflicting concurrent requests failed: {e1} / {e2}"),
    };
    assert_eq!(loser.code(), "idempotency_conflict");
}

/// Issue #272 part 1: Reversing an entry whose lines share duplicate `position`
/// values must pair reversal lines with original lines by creation order rather
/// than matching by `position`, so neither `duplicate_line_segment_type` nor
/// misassigned/missing segments occur on `journal.reverse` or
/// `journal.void_reverse`.
#[tokio::test]
async fn reversal_copies_segments_by_line_order_with_duplicate_positions() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;
    TestApp::ok(
        app.run(&owner, c, "settings.update", json!({ "segmentation_enabled": true }))
            .await,
    );

    let cash = create_account(&app, &owner, c, json!({ "name": "Cash", "account_type": "asset" })).await;
    let exp_repairs = create_account(&app, &owner, c, json!({ "name": "Repairs", "account_type": "expense" })).await;
    let exp_supplies = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Supplies", "account_type": "expense" }),
    )
    .await;

    let prop_type_id: Uuid = TestApp::ok(
        app.run(
            &owner,
            c,
            "segment_type.create",
            json!({ "name": "Property", "code": "property", "position": 0 }),
        )
        .await,
    )["segment_type"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let dept_type_id: Uuid = TestApp::ok(
        app.run(
            &owner,
            c,
            "segment_type.create",
            json!({ "name": "Department", "code": "department", "position": 1 }),
        )
        .await,
    )["segment_type"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    let seg_alpha: Uuid = TestApp::ok(
        app.run(
            &owner,
            c,
            "segment.create",
            json!({ "segment_type_id": prop_type_id, "name": "Northwind Plaza", "code": "northwind" }),
        )
        .await,
    )["segment"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let seg_beta: Uuid = TestApp::ok(
        app.run(
            &owner,
            c,
            "segment.create",
            json!({ "segment_type_id": prop_type_id, "name": "Harbor View", "code": "harbor" }),
        )
        .await,
    )["segment"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let seg_ops: Uuid = TestApp::ok(
        app.run(
            &owner,
            c,
            "segment.create",
            json!({ "segment_type_id": dept_type_id, "name": "Operations", "code": "ops" }),
        )
        .await,
    )["segment"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    // Case 1: Three lines all at the SAME position (1):
    // - Line 1 (Repairs, $100) has Property=Alpha
    // - Line 2 (Supplies, $200) has Property=Beta (same segment_type as Line 1; previously failed with duplicate_line_segment_type)
    // - Line 3 (Cash, $300) has Department=Ops (different segment_type; previously got copied onto Line 1 leaving Line 3 unsegmented)
    let created = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create",
            json!({
                "entry_date": "2026-01-15",
                "memo": "Duplicate position entry",
                "lines": [
                    {
                        "account_id": exp_repairs,
                        "side": "debit",
                        "amount": 10_000,
                        "memo": "Line A",
                        "position": 1,
                        "segments": [{ "segment_type_id": prop_type_id, "segment_id": seg_alpha }]
                    },
                    {
                        "account_id": exp_supplies,
                        "side": "debit",
                        "amount": 20_000,
                        "memo": "Line B",
                        "position": 1,
                        "segments": [{ "segment_type_id": prop_type_id, "segment_id": seg_beta }]
                    },
                    {
                        "account_id": cash,
                        "side": "credit",
                        "amount": 30_000,
                        "memo": "Line C",
                        "position": 1,
                        "segments": [{ "segment_type_id": dept_type_id, "segment_id": seg_ops }]
                    }
                ]
            }),
        )
        .await,
    );
    let orig_id: Uuid = created["journal_entry"]["id"].as_str().unwrap().parse().unwrap();
    TestApp::ok(app.run(&owner, c, "journal.post", json!({ "id": orig_id })).await);

    let rev = TestApp::ok(
        app.confirm(&owner, c, "journal.reverse", json!({ "id": orig_id }))
            .await,
    );
    let rev_lines = rev["reversal"]["lines"].as_array().unwrap();
    assert_eq!(rev_lines.len(), 3);

    // Match each reversal line by account_id and verify it got ONLY its paired original line's segments.
    let find_rev = |acct: Uuid| {
        rev_lines
            .iter()
            .find(|l| l["account_id"] == acct.to_string())
            .expect("reversal line for account")
    };
    let rev_repairs = find_rev(exp_repairs);
    assert_eq!(rev_repairs["side"], "credit");
    assert_eq!(rev_repairs["amount"], 10_000);
    let rev_repairs_segs: Vec<&str> = rev_repairs["segments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["segment_id"].as_str().unwrap())
        .collect();
    assert_eq!(rev_repairs_segs, vec![seg_alpha.to_string()]);

    let rev_supplies = find_rev(exp_supplies);
    assert_eq!(rev_supplies["side"], "credit");
    assert_eq!(rev_supplies["amount"], 20_000);
    let rev_supplies_segs: Vec<&str> = rev_supplies["segments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["segment_id"].as_str().unwrap())
        .collect();
    assert_eq!(rev_supplies_segs, vec![seg_beta.to_string()]);

    let rev_cash = find_rev(cash);
    assert_eq!(rev_cash["side"], "debit");
    assert_eq!(rev_cash["amount"], 30_000);
    let rev_cash_segs: Vec<&str> = rev_cash["segments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["segment_id"].as_str().unwrap())
        .collect();
    assert_eq!(rev_cash_segs, vec![seg_ops.to_string()]);

    // Segment P&L nets to zero for both Property segments after reversal.
    for seg_id in [seg_alpha, seg_beta] {
        let pl = TestApp::ok(
            app.run(
                &owner,
                c,
                "report.profit_loss",
                json!({
                    "from": "2026-01-01",
                    "to": "2026-01-31",
                    "segment_type_id": prop_type_id,
                    "segment_id": seg_id
                }),
            )
            .await,
        );
        assert_eq!(pl["expense_total"], 0);
        assert_eq!(pl["net_income"], 0);
    }

    // Case 2: Void reversal into a later open period with duplicate positions also pairs segments accurately.
    let created2 = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create",
            json!({
                "entry_date": "2026-01-20",
                "memo": "Duplicate position void test",
                "lines": [
                    {
                        "account_id": exp_repairs,
                        "side": "debit",
                        "amount": 5_000,
                        "position": 7,
                        "segments": [{ "segment_type_id": prop_type_id, "segment_id": seg_alpha }]
                    },
                    {
                        "account_id": exp_supplies,
                        "side": "debit",
                        "amount": 7_500,
                        "position": 7,
                        "segments": [
                            { "segment_type_id": prop_type_id, "segment_id": seg_beta },
                            { "segment_type_id": dept_type_id, "segment_id": seg_ops }
                        ]
                    },
                    {
                        "account_id": cash,
                        "side": "credit",
                        "amount": 12_500,
                        "position": 7
                    }
                ]
            }),
        )
        .await,
    );
    let orig2_id: Uuid = created2["journal_entry"]["id"].as_str().unwrap().parse().unwrap();
    let jan_period_id: Uuid = created2["journal_entry"]["period_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    TestApp::ok(app.run(&owner, c, "journal.post", json!({ "id": orig2_id })).await);
    TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": jan_period_id })).await);

    let void_rev = TestApp::ok(
        app.confirm(
            &owner,
            c,
            "journal.void_reverse",
            json!({ "id": orig2_id, "void_date": "2026-02-05" }),
        )
        .await,
    );
    let v_lines = void_rev["reversal"]["lines"].as_array().unwrap();
    assert_eq!(v_lines.len(), 3);
    let v_find = |acct: Uuid| v_lines.iter().find(|l| l["account_id"] == acct.to_string()).unwrap();

    let v_repairs_segs: Vec<&str> = v_find(exp_repairs)["segments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["segment_id"].as_str().unwrap())
        .collect();
    assert_eq!(v_repairs_segs, vec![seg_alpha.to_string()]);

    let mut v_supplies_segs: Vec<&str> = v_find(exp_supplies)["segments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["segment_id"].as_str().unwrap())
        .collect();
    v_supplies_segs.sort();
    let mut expected_supplies = vec![seg_beta.to_string(), seg_ops.to_string()];
    expected_supplies.sort();
    assert_eq!(v_supplies_segs, expected_supplies);

    assert!(v_find(cash)["segments"].as_array().unwrap().is_empty());
}

/// Issue #272 part 4: `journal.set_contact` must be refused with `period_closed`
/// when the entry belongs to a closed period (protecting closed-period P&L by
/// contact), while remaining allowed in open periods (and after reopening).
#[tokio::test]
async fn set_contact_refused_in_closed_period_and_allowed_in_open_period() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;

    let cash = create_account(&app, &owner, c, json!({ "name": "Cash", "account_type": "asset" })).await;
    let rev = create_account(&app, &owner, c, json!({ "name": "Sales", "account_type": "revenue" })).await;
    let (agent, _) = app
        .agent(c, &owner, &[Permission::Read, Permission::Prepare, Permission::Post])
        .await;

    let contact_a: Uuid = TestApp::ok(
        app.run(
            &owner,
            c,
            "contact.create",
            json!({ "name": "Northwind Client", "contact_type": "customer" }),
        )
        .await,
    )["contact"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let contact_b: Uuid = TestApp::ok(
        app.run(
            &owner,
            c,
            "contact.create",
            json!({ "name": "Harbor Client", "contact_type": "customer" }),
        )
        .await,
    )["contact"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    let draft = create_draft(&app, &owner, c, None, "2026-01-15", "Jan invoice", cash, rev, 50_000).await;
    let entry_id: Uuid = draft["id"].as_str().unwrap().parse().unwrap();
    let period_id: Uuid = draft["period_id"].as_str().unwrap().parse().unwrap();
    TestApp::ok(app.run(&owner, c, "journal.post", json!({ "id": entry_id })).await);

    // Allowed in open period (both for person and Post-scoped agent).
    let tagged = TestApp::ok(
        app.run(
            &agent,
            c,
            "journal.set_contact",
            json!({ "id": entry_id, "contact_id": contact_a }),
        )
        .await,
    );
    assert_eq!(tagged["journal_entry"]["contact_id"], contact_a.to_string());

    let pl_a_before = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.profit_loss",
            json!({ "from": "2026-01-01", "to": "2026-01-31", "contact_id": contact_a }),
        )
        .await,
    );
    assert_eq!(pl_a_before["revenue_total"], 50_000);

    // Close the period: changing, clearing, or repeating contact_id is refused with `period_closed`.
    TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": period_id })).await);

    for actor in [&owner, &agent] {
        assert_eq!(
            code(
                app.run(
                    actor,
                    c,
                    "journal.set_contact",
                    json!({ "id": entry_id, "contact_id": contact_b }),
                )
                .await
            ),
            "period_closed"
        );
        assert_eq!(
            code(
                app.run(
                    actor,
                    c,
                    "journal.set_contact",
                    json!({ "id": entry_id, "contact_id": null }),
                )
                .await
            ),
            "period_closed"
        );
    }

    // Closed-period entry and P&L-by-contact are untouched.
    let after_closed = TestApp::ok(app.run(&owner, c, "journal.get", json!({ "id": entry_id })).await);
    assert_eq!(after_closed["journal_entry"]["contact_id"], contact_a.to_string());
    let pl_a_after = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.profit_loss",
            json!({ "from": "2026-01-01", "to": "2026-01-31", "contact_id": contact_a }),
        )
        .await,
    );
    assert_eq!(pl_a_after["revenue_total"], 50_000);
    let pl_b_after = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.profit_loss",
            json!({ "from": "2026-01-01", "to": "2026-01-31", "contact_id": contact_b }),
        )
        .await,
    );
    assert_eq!(pl_b_after["revenue_total"], 0);

    // Reopening the period allows `journal.set_contact` again.
    TestApp::ok(
        app.confirm(&owner, c, "period.reopen", json!({ "id": period_id }))
            .await,
    );
    let retagged = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.set_contact",
            json!({ "id": entry_id, "contact_id": contact_b }),
        )
        .await,
    );
    assert_eq!(retagged["journal_entry"]["contact_id"], contact_b.to_string());
}

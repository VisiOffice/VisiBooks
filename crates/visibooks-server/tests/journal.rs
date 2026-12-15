mod common;

use axum::body::Body;
use axum::http::Request;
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
    let contact_id = Uuid::new_v4();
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

    // Closing period refuses duplicate into closed period.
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

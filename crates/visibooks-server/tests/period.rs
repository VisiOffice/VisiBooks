mod common;

use std::borrow::Cow;
use std::future::Future;
use std::pin::Pin;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{DateTime, NaiveDate, Utc};
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::close_readiness::{CloseFinding, FindingSeverity};
use visibooks_domain::period::PeriodStatus;
use visibooks_domain::permissions::{Permission, Role};
use visibooks_server::commands::period::{CloseCheck, CloseCheckOutput, close_checks, run_close_checks};
use visibooks_store::Tx;
use visibooks_store::periods::{self, Period, PeriodError};

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).unwrap()
}

async fn create_period(
    app: &TestApp,
    actor: &visibooks_server::Actor,
    company: Uuid,
    name: &str,
    start: &str,
    end: &str,
) -> Value {
    TestApp::ok(
        app.run(
            actor,
            company,
            "period.create",
            json!({ "name": name, "start_date": start, "end_date": end }),
        )
        .await,
    )
}

#[tokio::test]
async fn list_and_get_order_by_start_date_and_filter_by_status() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    let mar = create_period(&app, &owner, c, "March 2026", "2026-03-01", "2026-03-31").await;
    let jan = create_period(&app, &owner, c, "January 2026", "2026-01-01", "2026-01-31").await;
    let feb = create_period(&app, &owner, c, "February 2026", "2026-02-01", "2026-02-28").await;

    let jan_id = jan["period"]["id"].as_str().unwrap();
    let feb_id = feb["period"]["id"].as_str().unwrap();
    let mar_id = mar["period"]["id"].as_str().unwrap();

    // Ordered by start_date ascending.
    let all = TestApp::ok(app.run(&owner, c, "period.list", empty()).await);
    let ids: Vec<&str> = all["periods"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec![jan_id, feb_id, mar_id]);

    // Close January and verify status filters.
    TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": jan_id })).await);

    let open = TestApp::ok(app.run(&owner, c, "period.list", json!({ "status": "open" })).await);
    let open_ids: Vec<&str> = open["periods"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_str().unwrap())
        .collect();
    assert_eq!(open_ids, vec![feb_id, mar_id]);

    let closed = TestApp::ok(app.run(&owner, c, "period.list", json!({ "status": "closed" })).await);
    let closed_ids: Vec<&str> = closed["periods"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_str().unwrap())
        .collect();
    assert_eq!(closed_ids, vec![jan_id]);

    // Get existing and missing periods.
    let got = TestApp::ok(app.run(&owner, c, "period.get", json!({ "id": jan_id })).await);
    assert_eq!(got["period"]["name"], "January 2026");
    assert_eq!(got["period"]["status"], "closed");

    assert_eq!(
        code(app.run(&owner, c, "period.get", json!({ "id": Uuid::now_v7() })).await),
        "not_found"
    );
}

#[tokio::test]
async fn create_validates_inputs_and_rejects_overlaps() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    let jan = create_period(&app, &owner, c, "  January 2026  ", "2026-01-01", "2026-01-31").await;
    assert_eq!(jan["period"]["name"], "January 2026");
    assert_eq!(jan["period"]["status"], "open");
    assert!(!jan["event_ids"].as_array().unwrap().is_empty());

    // Adjacent period and single-day period succeed.
    create_period(&app, &owner, c, "Single Day", "2026-02-01", "2026-02-01").await;
    create_period(&app, &owner, c, "Rest of Feb", "2026-02-02", "2026-02-28").await;

    // Overlapping ranges are refused with 422 `period_overlap`.
    for (start, end) in [
        ("2026-01-15", "2026-02-15"), // partial overlap
        ("2026-01-01", "2026-01-31"), // exact duplicate
        ("2026-01-10", "2026-01-20"), // contained within
        ("2025-12-15", "2026-01-01"), // touches start boundary
        ("2026-01-31", "2026-03-01"), // touches end boundary
    ] {
        let err = app
            .run(
                &owner,
                c,
                "period.create",
                json!({ "name": "Overlap", "start_date": start, "end_date": end }),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), "period_overlap", "{start}..{end}");
        assert_eq!(err.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    // Invalid inputs.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "period.create",
                json!({ "name": "Backwards", "start_date": "2026-04-30", "end_date": "2026-04-01" }),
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
                "period.create",
                json!({ "name": "   ", "start_date": "2026-04-01", "end_date": "2026-04-30" }),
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
                "period.create",
                json!({ "name": "Extra", "start_date": "2026-04-01", "end_date": "2026-04-30", "unknown": true }),
            )
            .await
        ),
        "invalid_input"
    );

    // Event log recorded creation.
    let events = TestApp::ok(
        app.run(&owner, c, "event.list", json!({ "entity_id": jan["period"]["id"] }))
            .await,
    );
    assert_eq!(events["events"][0]["kind"], "period.created");
}

#[tokio::test]
async fn update_rules_for_open_and_closed_periods() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    let jan = create_period(&app, &owner, c, "Jan 2026", "2026-01-01", "2026-01-20").await;
    let feb = create_period(&app, &owner, c, "Feb 2026", "2026-02-01", "2026-02-28").await;
    let jan_id = jan["period"]["id"].as_str().unwrap();
    let _feb_id = feb["period"]["id"].as_str().unwrap();

    // Open period can rename and resize (overlapping its own previous range is allowed).
    let updated = TestApp::ok(
        app.run(
            &owner,
            c,
            "period.update",
            json!({ "id": jan_id, "name": "January 2026", "end_date": "2026-01-31" }),
        )
        .await,
    );
    assert_eq!(updated["period"]["name"], "January 2026");
    assert_eq!(updated["period"]["end_date"], "2026-01-31");

    // Overlapping another period on update is refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "period.update",
                json!({ "id": jan_id, "end_date": "2026-02-05" }),
            )
            .await
        ),
        "period_overlap"
    );

    // No-op update is refused as `no_change`.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "period.update",
                json!({ "id": jan_id, "name": "January 2026" }),
            )
            .await
        ),
        "no_change"
    );

    // Close January: renaming is still allowed, changing dates is refused ("Don't carry over").
    TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": jan_id })).await);

    let renamed = TestApp::ok(
        app.run(
            &owner,
            c,
            "period.update",
            json!({ "id": jan_id, "name": "2026-01 (Closed)" }),
        )
        .await,
    );
    assert_eq!(renamed["period"]["name"], "2026-01 (Closed)");

    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "period.update",
                json!({ "id": jan_id, "start_date": "2026-01-02" }),
            )
            .await
        ),
        "period_closed"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "period.update",
                json!({ "id": jan_id, "end_date": "2026-01-30" }),
            )
            .await
        ),
        "period_closed"
    );
}

#[tokio::test]
async fn delete_open_period_and_refuse_closed_period() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    let jan = create_period(&app, &owner, c, "January 2026", "2026-01-01", "2026-01-31").await;
    let feb = create_period(&app, &owner, c, "February 2026", "2026-02-01", "2026-02-28").await;
    let jan_id = jan["period"]["id"].as_str().unwrap();
    let feb_id = feb["period"]["id"].as_str().unwrap();

    // Deleting an open period succeeds and logs an event.
    let del = TestApp::ok(app.run(&owner, c, "period.delete", json!({ "id": jan_id })).await);
    assert_eq!(del["deleted"], true);
    assert_eq!(
        code(app.run(&owner, c, "period.get", json!({ "id": jan_id })).await),
        "not_found"
    );
    let events = TestApp::ok(app.run(&owner, c, "event.list", json!({ "entity_id": jan_id })).await);
    assert_eq!(events["events"][0]["kind"], "period.deleted");

    // Closing February prevents deletion until reopened.
    TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": feb_id })).await);
    assert_eq!(
        code(app.run(&owner, c, "period.delete", json!({ "id": feb_id })).await),
        "period_closed"
    );
    let still_there = TestApp::ok(app.run(&owner, c, "period.get", json!({ "id": feb_id })).await);
    assert_eq!(still_there["period"]["status"], "closed");
}

#[tokio::test]
async fn close_reopen_impact_and_confirmed_reopen_flow() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    let jan = create_period(&app, &owner, c, "January 2026", "2026-01-01", "2026-01-31").await;
    let feb = create_period(&app, &owner, c, "February 2026", "2026-02-01", "2026-02-28").await;
    let mar = create_period(&app, &owner, c, "March 2026", "2026-03-01", "2026-03-31").await;
    let apr = create_period(&app, &owner, c, "April 2026", "2026-04-01", "2026-04-30").await;

    let jan_id = jan["period"]["id"].as_str().unwrap();
    let feb_id = feb["period"]["id"].as_str().unwrap();
    let mar_id = mar["period"]["id"].as_str().unwrap();
    let apr_id = apr["period"]["id"].as_str().unwrap();

    // Previewing close shows closed status but leaves DB open.
    let preview_close = TestApp::ok(app.preview(&owner, c, "period.close", json!({ "id": jan_id })).await);
    assert_eq!(preview_close["preview"], true);
    assert_eq!(preview_close["period"]["status"], "closed");
    let check_open = TestApp::ok(app.run(&owner, c, "period.get", json!({ "id": jan_id })).await);
    assert_eq!(check_open["period"]["status"], "open");

    // Close Jan, Feb, Apr (leave Mar open).
    TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": jan_id })).await);
    TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": feb_id })).await);
    TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": apr_id })).await);

    // Closing an already closed period fails with 409 Conflict.
    let err = app
        .run(&owner, c, "period.close", json!({ "id": jan_id }))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "conflict");
    assert_eq!(err.status(), StatusCode::CONFLICT);

    // reopen_impact on open period fails with 409 Conflict.
    let err = app
        .run(&owner, c, "period.reopen_impact", json!({ "id": mar_id }))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "conflict");
    assert_eq!(err.status(), StatusCode::CONFLICT);

    // reopen_impact on Jan lists Feb and Apr (not open Mar).
    let impact_jan = TestApp::ok(
        app.run(&owner, c, "period.reopen_impact", json!({ "id": jan_id }))
            .await,
    );
    let downstream: Vec<&str> = impact_jan["downstream_periods"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_str().unwrap())
        .collect();
    assert_eq!(downstream, vec![feb_id, apr_id]);
    assert_eq!(impact_jan["affected_reconciliations"].as_array().unwrap().len(), 0);

    // reopen_impact on Feb lists only Apr (not earlier closed Jan).
    let impact_feb = TestApp::ok(
        app.run(&owner, c, "period.reopen_impact", json!({ "id": feb_id }))
            .await,
    );
    let downstream_feb: Vec<&str> = impact_feb["downstream_periods"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_str().unwrap())
        .collect();
    assert_eq!(downstream_feb, vec![apr_id]);

    // period.reopen is Confirmed: direct commit without token is refused.
    assert_eq!(
        code(app.run(&owner, c, "period.reopen", json!({ "id": jan_id })).await),
        "needs_confirmation"
    );

    // Preview returns confirm_token and downstream_periods, leaving Jan closed.
    let preview = TestApp::ok(app.preview(&owner, c, "period.reopen", json!({ "id": jan_id })).await);
    assert_eq!(preview["preview"], true);
    assert_eq!(preview["period"]["status"], "open");
    assert_eq!(preview["downstream_periods"].as_array().unwrap().len(), 2);
    let token = preview["confirm_token"].as_str().unwrap().to_owned();

    let still_closed = TestApp::ok(app.run(&owner, c, "period.get", json!({ "id": jan_id })).await);
    assert_eq!(still_closed["period"]["status"], "closed");

    // Commit with token succeeds and appends `period.reopened`.
    let reopened = TestApp::ok(
        visibooks_server::commands::run(
            &app.state,
            &owner,
            c,
            "period.reopen",
            json!({ "id": jan_id }),
            visibooks_server::commands::Mode::Commit {
                confirm_token: Some(token.clone()),
            },
        )
        .await,
    );
    assert_eq!(reopened["period"]["status"], "open");
    assert!(!reopened["event_ids"].as_array().unwrap().is_empty());

    let events = TestApp::ok(app.run(&owner, c, "event.list", json!({ "entity_id": jan_id })).await);
    assert_eq!(events["events"][0]["kind"], "period.reopened");
    assert_eq!(events["events"][0]["payload"]["invalidated_reconciliation_count"], 0);
    assert_eq!(events["events"][0]["payload"]["downstream_closed_period_count"], 2);
    assert_eq!(events["events"][1]["kind"], "period.closed");

    // Reusing the token is refused.
    assert_eq!(
        code(
            visibooks_server::commands::run(
                &app.state,
                &owner,
                c,
                "period.reopen",
                json!({ "id": jan_id }),
                visibooks_server::commands::Mode::Commit {
                    confirm_token: Some(token),
                },
            )
            .await
        ),
        "bad_confirm_token"
    );

    // Reopening an open period is refused with 409 Conflict (even on preview).
    let err = app
        .preview(&owner, c, "period.reopen", json!({ "id": jan_id }))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "conflict");
    assert_eq!(err.status(), StatusCode::CONFLICT);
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
async fn permissions_person_only_and_mcp_visibility() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let accountant = app.person("Accountant").await;
    let viewer = app.person("Viewer").await;
    let c = app.company(&owner).await;
    app.grant(c, &accountant, Role::Accountant).await;
    app.grant(c, &viewer, Role::Viewer).await;

    let (agent, agent_key) = app
        .agent(c, &owner, &[Permission::Read, Permission::Prepare, Permission::Post])
        .await;

    // Accountant has Control permission and can create, close, and reopen periods.
    let p = create_period(&app, &accountant, c, "January 2026", "2026-01-01", "2026-01-31").await;
    let pid = p["period"]["id"].as_str().unwrap();
    TestApp::ok(app.run(&accountant, c, "period.close", json!({ "id": pid })).await);

    // Viewer can read and inspect reopen_impact, but cannot mutate, close, or reopen.
    TestApp::ok(app.run(&viewer, c, "period.list", empty()).await);
    TestApp::ok(app.run(&viewer, c, "period.get", json!({ "id": pid })).await);
    TestApp::ok(app.run(&viewer, c, "period.reopen_impact", json!({ "id": pid })).await);

    assert_eq!(
        code(
            app.run(
                &viewer,
                c,
                "period.create",
                json!({ "name": "Feb", "start_date": "2026-02-01", "end_date": "2026-02-28" }),
            )
            .await
        ),
        "forbidden"
    );
    assert_eq!(
        code(
            app.run(&viewer, c, "period.update", json!({ "id": pid, "name": "Nope" }))
                .await
        ),
        "forbidden"
    );
    assert_eq!(
        code(app.run(&viewer, c, "period.delete", json!({ "id": pid })).await),
        "forbidden"
    );
    assert_eq!(
        code(app.run(&viewer, c, "period.close", json!({ "id": pid })).await),
        "forbidden"
    );
    assert_eq!(
        code(app.preview(&viewer, c, "period.reopen", json!({ "id": pid })).await),
        "forbidden"
    );

    // Agent can read and inspect reopen_impact, but close/reopen are person_only and
    // create/update/delete require Control (never granted to agents).
    TestApp::ok(app.run(&agent, c, "period.list", empty()).await);
    TestApp::ok(app.run(&agent, c, "period.get", json!({ "id": pid })).await);
    TestApp::ok(app.run(&agent, c, "period.reopen_impact", json!({ "id": pid })).await);

    assert_eq!(
        code(app.run(&agent, c, "period.close", json!({ "id": pid })).await),
        "person_only"
    );
    assert_eq!(
        code(app.preview(&agent, c, "period.reopen", json!({ "id": pid })).await),
        "person_only"
    );
    assert_eq!(
        code(
            app.run(
                &agent,
                c,
                "period.create",
                json!({ "name": "Feb", "start_date": "2026-02-01", "end_date": "2026-02-28" }),
            )
            .await
        ),
        "mutation_not_authorized"
    );

    // Accountant confirms reopen.
    let reopened = TestApp::ok(app.confirm(&accountant, c, "period.reopen", json!({ "id": pid })).await);
    assert_eq!(reopened["period"]["status"], "open");

    // MCP only exposes read period tools to the agent.
    let list = mcp(
        &app,
        &agent_key,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
    )
    .await;
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"period_list"));
    assert!(names.contains(&"period_get"));
    assert!(names.contains(&"period_reopen_impact"));
    for hidden in [
        "period_create",
        "period_update",
        "period_delete",
        "period_close",
        "period_reopen",
    ] {
        assert!(!names.contains(&hidden), "{hidden} should be hidden from agent MCP");
    }
}

#[tokio::test]
async fn rls_isolates_periods_across_companies() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let alice = app.person("Alice").await;
    let a = app.company(&alice).await;
    let b = app.company(&alice).await;

    // Identical date ranges in two separate companies do not collide.
    let pa = create_period(&app, &alice, a, "January 2026", "2026-01-01", "2026-01-31").await;
    let pb = create_period(&app, &alice, b, "January 2026", "2026-01-01", "2026-01-31").await;
    let pa_id = pa["period"]["id"].as_str().unwrap();
    let pb_id = pb["period"]["id"].as_str().unwrap();
    assert_ne!(pa_id, pb_id);

    // Company B cannot see or touch Company A's period.
    assert_eq!(
        code(app.run(&alice, b, "period.get", json!({ "id": pa_id })).await),
        "not_found"
    );
    assert_eq!(
        code(
            app.run(&alice, b, "period.update", json!({ "id": pa_id, "name": "Stolen" }))
                .await
        ),
        "not_found"
    );
    assert_eq!(
        code(app.run(&alice, b, "period.close", json!({ "id": pa_id })).await),
        "not_found"
    );
    assert_eq!(
        code(app.run(&alice, b, "period.delete", json!({ "id": pa_id })).await),
        "not_found"
    );

    let list_b = TestApp::ok(app.run(&alice, b, "period.list", empty()).await);
    assert_eq!(list_b["periods"].as_array().unwrap().len(), 1);
    assert_eq!(list_b["periods"][0]["id"], pb_id);
}

struct StubCheck {
    name: &'static str,
    severity: FindingSeverity,
    finding: Option<CloseFinding>,
}

impl StubCheck {
    fn blocker(name: &'static str, code: &'static str, title: &str) -> Self {
        Self {
            name,
            severity: FindingSeverity::Blocking,
            finding: Some(CloseFinding {
                code: Cow::Borrowed(code),
                category: code.to_owned(),
                severity: FindingSeverity::Blocking,
                title: title.to_owned(),
                count: 1,
                evidence: json!({}),
                fix_hint: "Fix it.".to_owned(),
                resolve_path: None,
                fix_action: None,
            }),
        }
    }

    fn warning(name: &'static str, code: &'static str, title: &str) -> Self {
        Self {
            name,
            severity: FindingSeverity::Warning,
            finding: Some(CloseFinding {
                code: Cow::Borrowed(code),
                category: code.to_owned(),
                severity: FindingSeverity::Warning,
                title: title.to_owned(),
                count: 1,
                evidence: json!({}),
                fix_hint: "Review it.".to_owned(),
                resolve_path: None,
                fix_action: None,
            }),
        }
    }

    fn passing(name: &'static str) -> Self {
        Self {
            name,
            severity: FindingSeverity::Blocking,
            finding: None,
        }
    }
}

impl CloseCheck for StubCheck {
    fn name(&self) -> &'static str {
        self.name
    }

    fn severity(&self) -> FindingSeverity {
        self.severity
    }

    fn check<'a>(
        &'a self,
        _tx: &'a mut Tx,
        _company_id: Uuid,
        _period: &'a Period,
        _now: DateTime<Utc>,
    ) -> Pin<Box<dyn Future<Output = Result<CloseCheckOutput, anyhow::Error>> + Send + 'a>> {
        let findings = self.finding.clone().into_iter().collect();
        Box::pin(async move {
            Ok(CloseCheckOutput {
                findings,
                invariant_report: None,
            })
        })
    }
}

#[tokio::test]
async fn pluggable_close_checks_run_in_order_and_block_on_blockers_only() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    // Default close checks register ledger invariants first, then reconciliation
    // gates, then pending transactions, then draft entries, then overdue
    // scheduled entries.
    let registered: Vec<(&str, FindingSeverity)> = close_checks()
        .iter()
        .map(|check| (check.name(), check.severity()))
        .collect();
    assert_eq!(
        registered,
        vec![
            ("ledger_invariants", FindingSeverity::Blocking),
            ("invalidated_reconciliations", FindingSeverity::Blocking),
            ("unreconciled_accounts", FindingSeverity::Blocking),
            ("pending_transactions", FindingSeverity::Blocking),
            ("draft_entries", FindingSeverity::Blocking),
            ("overdue_scheduled_entries", FindingSeverity::Warning),
        ]
    );

    let mut tx = app.store.begin(c).await.unwrap();
    let period = periods::create(&mut tx, c, "January 2026", d(2026, 1, 1), d(2026, 1, 31), app.now())
        .await
        .unwrap();

    // Passing checks and warning-only checks allow close.
    let passing_and_warning: Vec<Box<dyn CloseCheck>> = vec![
        Box::new(StubCheck::passing("pass")),
        Box::new(StubCheck::warning(
            "overdue_bills",
            "overdue_bills",
            "2 unpaid bills due in period",
        )),
    ];
    run_close_checks(&passing_and_warning, &mut tx, c, &period, app.now())
        .await
        .unwrap();

    // Ordered gates: reconciliation check runs before pending transactions check,
    // and the refusal names BOTH blockers while using the first blocker's code.
    let both_failing: Vec<Box<dyn CloseCheck>> = vec![
        Box::new(StubCheck::blocker(
            "reconciliation",
            "reconciliation_incomplete",
            "Checking account has uncleared lines",
        )),
        Box::new(StubCheck::blocker(
            "pending_transactions",
            "pending_transactions",
            "3 pending bank transactions in period",
        )),
    ];
    let err = run_close_checks(&both_failing, &mut tx, c, &period, app.now())
        .await
        .unwrap_err();
    assert_eq!(err.code(), "reconciliation_incomplete");
    assert_eq!(err.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let msg = err.to_string();
    assert!(msg.contains("reconciliation_incomplete"), "msg={msg}");
    assert!(msg.contains("pending_transactions"), "msg={msg}");

    // When the first gate passes, the second gate blocks.
    let second_failing: Vec<Box<dyn CloseCheck>> = vec![
        Box::new(StubCheck::passing("reconciliation")),
        Box::new(StubCheck::blocker(
            "pending_transactions",
            "pending_transactions",
            "3 pending bank transactions in period",
        )),
    ];
    let err = run_close_checks(&second_failing, &mut tx, c, &period, app.now())
        .await
        .unwrap_err();
    assert_eq!(err.code(), "pending_transactions");
    assert_eq!(err.status(), StatusCode::UNPROCESSABLE_ENTITY);

    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn ensure_open_period_for_finds_creates_and_refuses_closed() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    // 1. Auto-creates calendar-month period when none covers the date.
    let mut tx = app.store.begin(c).await.unwrap();
    let jan = periods::ensure_open_period_for(&mut tx, c, d(2026, 1, 15), app.now())
        .await
        .unwrap();
    assert!(jan.created);
    assert_eq!(jan.period.name, "January 2026");
    assert_eq!(jan.period.start_date, d(2026, 1, 1));
    assert_eq!(jan.period.end_date, d(2026, 1, 31));
    assert_eq!(jan.period.status, PeriodStatus::Open);

    // 2. Subsequent call in the same month reuses the existing open period.
    let jan_again = periods::ensure_open_period_for(&mut tx, c, d(2026, 1, 25), app.now())
        .await
        .unwrap();
    assert!(!jan_again.created);
    assert_eq!(jan_again.period.id, jan.period.id);

    // 3. Handles leap-year and non-leap-year February accurately.
    let feb_leap = periods::ensure_open_period_for(&mut tx, c, d(2024, 2, 10), app.now())
        .await
        .unwrap();
    assert!(feb_leap.created);
    assert_eq!(feb_leap.period.name, "February 2024");
    assert_eq!(feb_leap.period.end_date, d(2024, 2, 29));

    let feb_non_leap = periods::ensure_open_period_for(&mut tx, c, d(2026, 2, 10), app.now())
        .await
        .unwrap();
    assert!(feb_non_leap.created);
    assert_eq!(feb_non_leap.period.name, "February 2026");
    assert_eq!(feb_non_leap.period.end_date, d(2026, 2, 28));
    tx.commit().await.unwrap();

    // 4. Closing January causes ensure_open_period_for to refuse any date in January,
    //    while dates in March still auto-create an open period (void-reversal pattern).
    TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": jan.period.id })).await);

    let mut tx = app.store.begin(c).await.unwrap();
    let err = periods::ensure_open_period_for(&mut tx, c, d(2026, 1, 15), app.now())
        .await
        .unwrap_err();
    match err {
        PeriodError::Closed(p) => assert_eq!(p.id, jan.period.id),
        other => panic!("expected PeriodError::Closed, got {other:?}"),
    }

    let mar = periods::ensure_open_period_for(&mut tx, c, d(2026, 3, 2), app.now())
        .await
        .unwrap();
    assert!(mar.created);
    assert_eq!(mar.period.name, "March 2026");
    assert_eq!(mar.period.start_date, d(2026, 3, 1));
    assert_eq!(mar.period.end_date, d(2026, 3, 31));
    tx.commit().await.unwrap();

    // 5. Reopening January allows ensure_open_period_for to succeed again.
    TestApp::ok(
        app.confirm(&owner, c, "period.reopen", json!({ "id": jan.period.id }))
            .await,
    );
    let mut tx = app.store.begin(c).await.unwrap();
    let jan_reopened = periods::ensure_open_period_for(&mut tx, c, d(2026, 1, 15), app.now())
        .await
        .unwrap();
    assert!(!jan_reopened.created);
    assert_eq!(jan_reopened.period.id, jan.period.id);

    // 6. Partial-month period overlap returns PeriodError::Overlap without aborting the outer tx.
    periods::create(&mut tx, c, "Early April", d(2026, 4, 1), d(2026, 4, 10), app.now())
        .await
        .unwrap();
    let overlap_err = periods::ensure_open_period_for(&mut tx, c, d(2026, 4, 20), app.now())
        .await
        .unwrap_err();
    assert!(matches!(overlap_err, PeriodError::Overlap), "{overlap_err:?}");

    // Outer transaction is still alive and healthy after the savepoint rollback.
    let may = periods::ensure_open_period_for(&mut tx, c, d(2026, 5, 5), app.now())
        .await
        .unwrap();
    assert!(may.created);
    assert_eq!(may.period.name, "May 2026");
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn ensure_open_period_for_is_safe_under_concurrent_callers() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let now = app.now();

    let store1 = app.store.clone();
    let store2 = app.store.clone();

    let t1 = tokio::spawn(async move {
        let mut tx = store1.begin(c).await.unwrap();
        let res = periods::ensure_open_period_for(&mut tx, c, d(2026, 6, 10), now)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        res
    });
    let t2 = tokio::spawn(async move {
        let mut tx = store2.begin(c).await.unwrap();
        let res = periods::ensure_open_period_for(&mut tx, c, d(2026, 6, 20), now)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        res
    });

    let (r1, r2) = tokio::join!(t1, t2);
    let r1 = r1.unwrap();
    let r2 = r2.unwrap();
    assert_eq!(r1.period.id, r2.period.id);
    assert_eq!(r1.period.name, "June 2026");
    assert_ne!(
        r1.created, r2.created,
        "exactly one concurrent caller creates the period"
    );
}

async fn create_account(app: &TestApp, actor: &visibooks_server::Actor, company: Uuid, input: Value) -> Uuid {
    let v = TestApp::ok(app.run(actor, company, "account.create", input).await);
    Uuid::parse_str(v["account"]["id"].as_str().unwrap()).unwrap()
}

#[allow(clippy::too_many_arguments)]
async fn create_draft_entry(
    app: &TestApp,
    actor: &visibooks_server::Actor,
    company: Uuid,
    period_id: &str,
    date: &str,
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
                "memo": "Test entry",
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

#[tokio::test]
async fn close_refuses_draft_entries_in_period_and_allows_after_clearing() {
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

    let jan_list = TestApp::ok(app.run(&owner, c, "period.list", empty()).await);
    let jan_id = jan_list["periods"][0]["id"].as_str().unwrap().to_owned();
    let feb = create_period(&app, &owner, c, "February 2026", "2026-02-01", "2026-02-28").await;
    let feb_id = feb["period"]["id"].as_str().unwrap().to_owned();

    // Draft in January blocks closing January, but does not block closing February.
    let jan_draft_1 = create_draft_entry(&app, &owner, c, &jan_id, "2026-01-10", cash, rev, 1_000).await;
    let jan_draft_2 = create_draft_entry(&app, &owner, c, &jan_id, "2026-01-20", cash, rev, 2_000).await;

    let err = app
        .run(&owner, c, "period.close", json!({ "id": jan_id }))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "draft_entries");
    assert_eq!(err.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // February has no drafts so it closes cleanly.
    TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": feb_id })).await);

    // Posting one draft still leaves the other blocking January.
    TestApp::ok(app.run(&owner, c, "journal.post", json!({ "id": jan_draft_1 })).await);
    assert_eq!(
        code(app.run(&owner, c, "period.close", json!({ "id": jan_id })).await),
        "draft_entries"
    );

    // Deleting the remaining draft clears the gate and January closes.
    TestApp::ok(app.run(&owner, c, "journal.delete", json!({ "id": jan_draft_2 })).await);
    let closed = TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": jan_id })).await);
    assert_eq!(closed["period"]["status"], "closed");
}

#[tokio::test]
async fn close_refuses_failing_ledger_invariants_and_allows_warnings() {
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

    let jan_list = TestApp::ok(app.run(&owner, c, "period.list", empty()).await);
    let jan_id = jan_list["periods"][0]["id"].as_str().unwrap().to_owned();

    // Simulate an inactive account with a lingering posted balance -> critical invariant failure (`balances_visible_in_reports`).
    let entry_id = create_draft_entry(&app, &owner, c, &jan_id, "2026-01-10", cogs, bank, 5_000).await;
    TestApp::ok(app.run(&owner, c, "journal.post", json!({ "id": entry_id })).await);
    {
        let mut tx = app.store.begin(c).await.unwrap();
        visibooks_store::accounts::set_active(&mut tx, bank, false, app.now())
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }

    // Even when a draft also exists, ledger invariants gate runs first.
    let draft_id = create_draft_entry(&app, &owner, c, &jan_id, "2026-01-12", cogs, ap, 1_500).await;
    let err = app
        .run(&owner, c, "period.close", json!({ "id": jan_id }))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "ledger_invariant_failed");
    assert_eq!(err.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // Reactivating bank clears the critical invariant; draft now blocks close.
    TestApp::ok(app.run(&owner, c, "account.reactivate", json!({ "id": bank })).await);
    assert_eq!(
        code(app.run(&owner, c, "period.close", json!({ "id": jan_id })).await),
        "draft_entries"
    );

    // Remove the draft, post a real vendor bill (so AP control ties out), and switch to cash basis ->
    // warning-only invariants (`basis_matches_the_books` + `funded_accounts_have_feeds`) must NOT block close.
    TestApp::ok(app.run(&owner, c, "journal.delete", json!({ "id": draft_id })).await);
    TestApp::ok(
        app.run(
            &owner,
            c,
            "settings.update",
            json!({ "default_basis": "cash", "ap_account_id": ap }),
        )
        .await,
    );
    let vendor_id = TestApp::ok(
        app.run(
            &owner,
            c,
            "contact.create",
            json!({ "name": "Period Vendor", "contact_type": "vendor" }),
        )
        .await,
    )["contact"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let bill_id = TestApp::ok(
        app.run(
            &owner,
            c,
            "bill.create",
            json!({
                "contact_id": vendor_id,
                "issue_date": "2026-01-12",
                "due_date": "2026-02-11",
                "lines": [{ "account_id": cogs, "quantity": "1", "unit_price_cents": 1_500 }]
            }),
        )
        .await,
    )["bill"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    TestApp::ok(app.confirm(&owner, c, "bill.post", json!({ "id": bill_id })).await);
    let report = TestApp::ok(app.run(&owner, c, "ledger.check_invariants", empty()).await);
    assert_eq!(report["ok"], true);
    // `basis_matches_the_books` + `funded_accounts_have_feeds` are both warning-only.
    assert_eq!(report["warning_count"], 2);

    let closed = TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": jan_id })).await);
    assert_eq!(closed["period"]["status"], "closed");
}

#[tokio::test]
async fn update_refuses_resize_leaving_draft_or_posted_entries_outside_range() {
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
    let mar_id = mar["period"]["id"].as_str().unwrap().to_owned();

    // Draft entry on 2026-03-05 and posted entry on 2026-03-25.
    let _draft = create_draft_entry(&app, &owner, c, &mar_id, "2026-03-05", cash, rev, 1_000).await;
    let posted = create_draft_entry(&app, &owner, c, &mar_id, "2026-03-25", cash, rev, 2_000).await;
    TestApp::ok(app.run(&owner, c, "journal.post", json!({ "id": posted })).await);

    // Moving start_date past the draft entry is refused.
    let err = app
        .run(
            &owner,
            c,
            "period.update",
            json!({ "id": mar_id, "start_date": "2026-03-06" }),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), "period_entries_outside_range");
    assert_eq!(err.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // Moving end_date before the posted entry is refused.
    let err = app
        .run(
            &owner,
            c,
            "period.update",
            json!({ "id": mar_id, "end_date": "2026-03-24" }),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), "period_entries_outside_range");
    assert_eq!(err.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // Resizing to a tighter range that still includes both entries [2026-03-05, 2026-03-25] succeeds.
    let tightened = TestApp::ok(
        app.run(
            &owner,
            c,
            "period.update",
            json!({ "id": mar_id, "start_date": "2026-03-05", "end_date": "2026-03-25" }),
        )
        .await,
    );
    assert_eq!(tightened["period"]["start_date"], "2026-03-05");
    assert_eq!(tightened["period"]["end_date"], "2026-03-25");

    // Renaming without changing dates still succeeds.
    let renamed = TestApp::ok(
        app.run(
            &owner,
            c,
            "period.update",
            json!({ "id": mar_id, "name": "Mar 2026 (Tight)" }),
        )
        .await,
    );
    assert_eq!(renamed["period"]["name"], "Mar 2026 (Tight)");
}

#[tokio::test]
async fn close_refuses_pending_bank_transactions_and_draft_entries_in_order() {
    use visibooks_domain::Cents;
    use visibooks_domain::bank_transaction::TransactionStatus;
    use visibooks_domain::close_readiness::{CODE_DRAFT_ENTRIES, CODE_PENDING_TRANSACTIONS};
    use visibooks_store::bank_transactions::{self, NewImportedTransaction, OpenPostingLink};
    use visibooks_store::events::ActorKind;

    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c1 = app.company(&owner).await;
    let c2 = app.company(&owner).await;
    app.open_books(&owner, c1, "2026-01-01").await;
    app.open_books(&owner, c2, "2026-01-01").await;

    let bank1 = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                c1,
                "account.create",
                json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
            )
            .await,
        )["account"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let exp1 = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                c1,
                "account.create",
                json!({ "number": "6000", "name": "Supplies", "account_type": "expense" }),
            )
            .await,
        )["account"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();

    let bank1_feb = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                c1,
                "account.create",
                json!({ "number": "1015", "name": "Savings", "account_type": "asset", "sub_type": "bank" }),
            )
            .await,
        )["account"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let accrued1 = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                c1,
                "account.create",
                json!({ "number": "2150", "name": "Accrued Expenses", "account_type": "liability", "sub_type": "other_liability" }),
            )
            .await,
        )["account"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();

    let conn1 = TestApp::ok(
        app.run(
            &owner,
            c1,
            "connection.create",
            json!({ "provider": "csv", "account_ids": [bank1, bank1_feb] }),
        )
        .await,
    );
    let conn1_id = Uuid::parse_str(conn1["connection"]["id"].as_str().unwrap()).unwrap();
    let feed_accounts = conn1["connection"]["feed_accounts"].as_array().unwrap();
    let feed1_id = Uuid::parse_str(
        feed_accounts
            .iter()
            .find(|f| f["account_id"] == bank1.to_string())
            .unwrap()["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let feed1_feb_id = Uuid::parse_str(
        feed_accounts
            .iter()
            .find(|f| f["account_id"] == bank1_feb.to_string())
            .unwrap()["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();

    let bank2 = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                c2,
                "account.create",
                json!({ "number": "1010", "name": "Checking C2", "account_type": "asset", "sub_type": "bank" }),
            )
            .await,
        )["account"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let conn2 = TestApp::ok(
        app.run(
            &owner,
            c2,
            "connection.create",
            json!({ "provider": "csv", "account_ids": [bank2] }),
        )
        .await,
    );
    let conn2_id = Uuid::parse_str(conn2["connection"]["id"].as_str().unwrap()).unwrap();
    let feed2_id = Uuid::parse_str(conn2["connection"]["feed_accounts"][0]["id"].as_str().unwrap()).unwrap();

    let feb1 = create_period(&app, &owner, c1, "February 2026", "2026-02-01", "2026-02-28").await;
    let mar1 = create_period(&app, &owner, c1, "March 2026", "2026-03-01", "2026-03-31").await;
    let mar2 = create_period(&app, &owner, c2, "March 2026", "2026-03-01", "2026-03-31").await;
    let feb1_id = feb1["period"]["id"].as_str().unwrap();
    let mar1_id = mar1["period"]["id"].as_str().unwrap();
    let mar2_id = mar2["period"]["id"].as_str().unwrap();

    let insert_pending = |company: Uuid, conn_id: Uuid, feed_id: Uuid, ext: &str, date: NaiveDate, desc: &str| {
        let store = app.store.clone();
        let now = app.now();
        let ext = ext.to_owned();
        let desc = desc.to_owned();
        async move {
            let mut tx = store.begin(company).await.unwrap();
            let out = bank_transactions::insert_imported(
                &mut tx,
                company,
                &NewImportedTransaction {
                    connection_id: conn_id,
                    feed_account_id: feed_id,
                    external_id: &ext,
                    posted_on: date,
                    description: Some(&desc),
                    amount: Cents(-2_500),
                    currency: "USD",
                    raw_payload: &json!({}),
                    memo: None,
                    contact_id: None,
                    batch_ref: None,
                },
                now,
            )
            .await
            .unwrap();
            tx.commit().await.unwrap();
            out.into_transaction().id
        }
    };

    // Pending txns in c1: one before March (on a separate feed so March bank1 can reconcile),
    // two on March boundary dates, one after March.
    let _tx_before = insert_pending(c1, conn1_id, feed1_feb_id, "ext-feb", d(2026, 2, 28), "Feb Coffee").await;
    let tx_start = insert_pending(c1, conn1_id, feed1_id, "ext-mar-1", d(2026, 3, 1), "Mar Start").await;
    let tx_end = insert_pending(c1, conn1_id, feed1_id, "ext-mar-31", d(2026, 3, 31), "Mar End").await;
    let _tx_after = insert_pending(c1, conn1_id, feed1_id, "ext-apr", d(2026, 4, 1), "Apr Coffee").await;

    // Pending txn in c2 dated inside March must never affect c1 (RLS).
    let _tx_c2 = insert_pending(c2, conn2_id, feed2_id, "ext-c2", d(2026, 3, 15), "C2 Item").await;

    // Draft journal entry in c1 dated in March.
    let draft = TestApp::ok(
        app.run(
            &owner,
            c1,
            "journal.create",
            json!({
                "period_id": mar1_id,
                "entry_date": "2026-03-15",
                "memo": "March accrual draft",
                "lines": [
                    { "account_id": exp1, "side": "debit", "amount": 5_000 },
                    { "account_id": accrued1, "side": "credit", "amount": 5_000 },
                ]
            }),
        )
        .await,
    );
    let draft_id = draft["journal_entry"]["id"].as_str().unwrap();

    // 1. Both pending_transactions and draft_entries appear in report.close_readiness,
    //    with pending_transactions ordered before draft_entries.
    let readiness = TestApp::ok(
        app.run(&owner, c1, "report.close_readiness", json!({ "period_id": mar1_id }))
            .await,
    );
    assert_eq!(readiness["ready"], false);
    assert_eq!(readiness["books_ok"], true);
    assert_eq!(readiness["readiness_score"], 50); // 100 - 25*2
    let blockers = readiness["blockers"].as_array().unwrap();
    assert_eq!(blockers.len(), 2);
    assert_eq!(blockers[0]["code"], CODE_PENDING_TRANSACTIONS);
    assert_eq!(blockers[0]["category"], CODE_PENDING_TRANSACTIONS);
    assert_eq!(blockers[0]["count"], 2);
    assert_eq!(blockers[0]["title"], "2 pending transactions in period");
    assert_eq!(blockers[0]["resolve_path"], "/accounts");
    assert_eq!(blockers[0]["evidence"]["count"], 2);
    let sample = blockers[0]["evidence"]["transactions"].as_array().unwrap();
    assert_eq!(sample.len(), 2);
    assert_eq!(sample[0]["id"], tx_start.to_string());
    assert_eq!(sample[1]["id"], tx_end.to_string());
    assert_eq!(blockers[1]["code"], CODE_DRAFT_ENTRIES);
    assert_eq!(blockers[1]["count"], 1);

    // Quick fixes include navigation fixes for both blockers.
    let nav_paths: Vec<&str> = readiness["quick_fixes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["action"] == "navigate")
        .filter_map(|f| f["resolve_path"].as_str())
        .collect();
    assert_eq!(nav_paths, vec!["/accounts", "/journal?status=draft"]);

    // 2. period.close refuses with `pending_transactions` (first chore blocker)
    //    and names BOTH pending_transactions and draft_entries in its message.
    let err = app
        .run(&owner, c1, "period.close", json!({ "id": mar1_id }))
        .await
        .unwrap_err();
    assert_eq!(err.code(), CODE_PENDING_TRANSACTIONS);
    assert_eq!(err.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let msg = err.to_string();
    assert!(msg.contains(CODE_PENDING_TRANSACTIONS), "msg={msg}");
    assert!(msg.contains(CODE_DRAFT_ENTRIES), "msg={msg}");

    // 3. Ignoring one pending transaction drops pending count to 1 (still blocks).
    TestApp::ok(
        app.run(&owner, c1, "bank_transaction.ignore", json!({ "id": tx_start }))
            .await,
    );
    let r_one = TestApp::ok(
        app.run(&owner, c1, "report.close_readiness", json!({ "period_id": mar1_id }))
            .await,
    );
    assert_eq!(r_one["blockers"][0]["code"], CODE_PENDING_TRANSACTIONS);
    assert_eq!(r_one["blockers"][0]["count"], 1);
    assert_eq!(r_one["blockers"][0]["title"], "1 pending transaction in period");
    assert_eq!(
        code(app.run(&owner, c1, "period.close", json!({ "id": mar1_id })).await),
        CODE_PENDING_TRANSACTIONS
    );

    // 4. Categorizing/linking the remaining pending transaction clears pending_transactions;
    //    now draft_entries is the sole blocker and refusal code.
    let posted_je = TestApp::ok(
        app.run(
            &owner,
            c1,
            "journal.create",
            json!({
                "period_id": mar1_id,
                "entry_date": "2026-03-31",
                "memo": "Mar End categorized",
                "lines": [
                    { "account_id": exp1, "side": "debit", "amount": 2_500 },
                    { "account_id": bank1, "side": "credit", "amount": 2_500 },
                ]
            }),
        )
        .await,
    );
    let posted_je_id = Uuid::parse_str(posted_je["journal_entry"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(app.run(&owner, c1, "journal.post", json!({ "id": posted_je_id })).await);
    {
        let mut tx = app.store.begin(c1).await.unwrap();
        bank_transactions::link_to_journal_entry(
            &mut tx,
            c1,
            tx_end,
            TransactionStatus::Categorized,
            posted_je_id,
            &OpenPostingLink {
                created_by_kind: Some(ActorKind::System),
                created_by_id: None,
                mutation_decision_id: None,
                rule_type: None,
                rule_id: None,
                rule_version: None,
                rule_version_id: None,
                evidence: &json!({}),
            },
            app.now(),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    // Reconcile the feed-backed bank account for March so the #60 unreconciled_accounts
    // gate passes and only the draft journal entry remains blocking.
    let bank_line_id: Uuid =
        TestApp::ok(app.run(&owner, c1, "journal.get", json!({ "id": posted_je_id })).await)["journal_entry"]["lines"]
            .as_array()
            .unwrap()
            .iter()
            .find(|l| l["account_id"] == bank1.to_string())
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
    let mar_rec = TestApp::ok(
        app.run(
            &owner,
            c1,
            "reconciliation.draft",
            json!({
                "account_id": bank1,
                "end_date": "2026-03-31",
                "ending_balance_cents": -2_500,
                "journal_line_ids": [bank_line_id]
            }),
        )
        .await,
    );
    TestApp::ok(
        app.run(
            &owner,
            c1,
            "reconciliation.complete",
            json!({ "id": mar_rec["reconciliation_id"] }),
        )
        .await,
    );

    let r_draft_only = TestApp::ok(
        app.run(&owner, c1, "report.close_readiness", json!({ "period_id": mar1_id }))
            .await,
    );
    assert_eq!(r_draft_only["ready"], false);
    assert_eq!(r_draft_only["books_ok"], true);
    assert_eq!(r_draft_only["readiness_score"], 75);
    assert_eq!(r_draft_only["blockers"].as_array().unwrap().len(), 1);
    assert_eq!(r_draft_only["blockers"][0]["code"], CODE_DRAFT_ENTRIES);

    let err2 = app
        .run(&owner, c1, "period.close", json!({ "id": mar1_id }))
        .await
        .unwrap_err();
    assert_eq!(err2.code(), CODE_DRAFT_ENTRIES);
    assert_eq!(err2.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // 5. Posting the draft clears all blockers for March (pending txns in Feb/Apr
    //    and in c2 do not affect March in c1).
    TestApp::ok(app.run(&owner, c1, "journal.post", json!({ "id": draft_id })).await);
    let r_ready = TestApp::ok(
        app.run(&owner, c1, "report.close_readiness", json!({ "period_id": mar1_id }))
            .await,
    );
    assert_eq!(r_ready["ready"], true);
    assert_eq!(r_ready["books_ok"], true);
    assert_eq!(r_ready["readiness_score"], 100);
    assert_eq!(r_ready["blockers"], json!([]));

    let closed = TestApp::ok(app.run(&owner, c1, "period.close", json!({ "id": mar1_id })).await);
    assert_eq!(closed["period"]["status"], "closed");

    // February in c1 (with tx_before on 2026-02-28) and March in c2 (with tx_c2)
    // remain blocked by their own pending transactions.
    assert_eq!(
        code(app.run(&owner, c1, "period.close", json!({ "id": feb1_id })).await),
        CODE_PENDING_TRANSACTIONS
    );
    assert_eq!(
        code(app.run(&owner, c2, "period.close", json!({ "id": mar2_id })).await),
        CODE_PENDING_TRANSACTIONS
    );
}

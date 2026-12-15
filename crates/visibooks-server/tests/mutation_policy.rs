mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::{TestApp, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::Row;
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::commands::{CommandSpec, NO_INPUT, RiskTier};
use visibooks_domain::mutation_policy::Outcome;
use visibooks_domain::permissions::Permission;
use visibooks_server::Actor;
use visibooks_server::commands::{self, CommandError, Mode};
use visibooks_store::mutation_decisions;

const AGENT_WRITE_SPEC: CommandSpec = CommandSpec {
    name: "draft.prepare",
    summary: "Test-only agent-writable command exercised via run_spec.",
    tier: RiskTier::Routine,
    person_only: false,
    permission: Permission::Prepare,
    input_schema: NO_INPUT,
};

fn agent_key_id(actor: &Actor) -> Uuid {
    match actor {
        Actor::Agent { key_id, .. } => *key_id,
        _ => panic!("expected Actor::Agent"),
    }
}

#[tokio::test]
async fn agent_write_records_one_decision_linked_from_every_event() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let (agent, _) = app.agent(c, &owner, &[Permission::Read, Permission::Prepare]).await;
    let key_id = agent_key_id(&agent);

    let saw_decision_in_handler = Arc::new(AtomicBool::new(false));
    let saw_flag = saw_decision_in_handler.clone();
    let entity_a = Uuid::now_v7();
    let entity_b = Uuid::now_v7();

    let res = TestApp::ok(
        commands::run_spec(
            &app.state,
            &agent,
            c,
            &AGENT_WRITE_SPEC,
            json!({ "memo": "prepare draft" }),
            Mode::Commit { confirm_token: None },
            move |cx, _input| {
                Box::pin(async move {
                    // Decision is inserted before the handler runs, in the same tx.
                    saw_flag.store(cx.mutation_decision_id.is_some(), Ordering::SeqCst);
                    cx.emit("draft.prepared", Some(entity_a), json!({ "step": 1 })).await?;
                    cx.emit("draft.line_added", Some(entity_b), json!({ "step": 2 }))
                        .await?;
                    Ok(json!({ "ok": true }))
                })
            },
        )
        .await,
    );

    assert!(
        saw_decision_in_handler.load(Ordering::SeqCst),
        "mutation_decision_id must be set before handler executes"
    );

    let decision_id: Uuid = res["mutation_decision_id"]
        .as_str()
        .expect("response carries mutation_decision_id")
        .parse()
        .unwrap();
    assert_eq!(res["event_ids"].as_array().unwrap().len(), 2);

    // Exactly one decision row was recorded.
    let mut tx = app.store.begin(c).await.unwrap();
    let decisions = mutation_decisions::list(&mut tx, None, 50).await.unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(decisions.len(), 1);
    let d = &decisions[0];
    assert_eq!(d.id, decision_id);
    assert_eq!(d.company_id, c);
    assert_eq!(d.policy_name, "AGENT_COMMAND");
    assert_eq!(d.policy_version, 1);
    assert_eq!(d.action, "draft.prepare");
    assert_eq!(d.outcome, "auto_execute");
    assert_eq!(d.reason, "scoped_direct");
    assert_eq!(d.source, "agent.draft.prepare");
    assert_eq!(d.initiator_kind, "agent");
    assert_eq!(d.initiator_id, Some(key_id));
    assert_eq!(d.subject_id, Some(c));
    assert_eq!(d.created_at, app.now());
    assert_eq!(d.evidence["agent_key_id"], key_id.to_string());
    assert_eq!(d.evidence["input_sha256"].as_str().unwrap().len(), 64);
    assert!(d.evidence.get("model_confidence").is_none());

    // Every event emitted by that command links to the single decision id.
    let events = TestApp::ok(app.run(&owner, c, "event.list", empty()).await);
    let evs = events["events"].as_array().unwrap();
    assert_eq!(evs.len(), 2);
    for ev in evs {
        assert_eq!(ev["mutation_decision_id"], decision_id.to_string());
        assert_eq!(ev["actor_kind"], "agent");
        assert_eq!(ev["actor_id"], key_id.to_string());
    }
}

#[tokio::test]
async fn preview_records_no_decision_and_no_events() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let (agent, _) = app.agent(c, &owner, &[Permission::Read, Permission::Prepare]).await;
    let (readonly_agent, _) = app.agent(c, &owner, &[Permission::Read]).await;

    let res = TestApp::ok(
        commands::run_spec(
            &app.state,
            &agent,
            c,
            &AGENT_WRITE_SPEC,
            empty(),
            Mode::Preview,
            |cx, _input| {
                Box::pin(async move {
                    assert!(cx.preview);
                    assert!(cx.mutation_decision_id.is_none());
                    cx.emit("draft.prepared", None, json!({})).await?;
                    Ok(json!({ "ok": true }))
                })
            },
        )
        .await,
    );
    assert_eq!(res["preview"], true);
    assert!(res.get("mutation_decision_id").is_none());

    // Even a scope-rejected preview records nothing.
    let err = commands::run_spec(
        &app.state,
        &readonly_agent,
        c,
        &AGENT_WRITE_SPEC,
        empty(),
        Mode::Preview,
        |_cx, _input| Box::pin(async { unreachable!("handler must not run on scope rejection") }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), "mutation_not_authorized");
    assert_eq!(err.decision().unwrap().reason, "scope_missing");

    let mut tx = app.store.begin(c).await.unwrap();
    let decisions = mutation_decisions::list(&mut tx, None, 50).await.unwrap();
    tx.rollback().await.unwrap();
    assert!(decisions.is_empty(), "previews must record no decisions");

    let events = TestApp::ok(app.run(&owner, c, "event.list", empty()).await);
    assert!(events["events"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn person_writes_and_agent_reads_record_no_decisions() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let (agent, _) = app.agent(c, &owner, &[Permission::Read]).await;

    // Person writes through both a real registry command and run_spec.
    TestApp::ok(
        app.run(&owner, c, "company.rename", json!({ "name": "Renamed Co" }))
            .await,
    );
    let r = TestApp::ok(
        commands::run_spec(
            &app.state,
            &owner,
            c,
            &AGENT_WRITE_SPEC,
            empty(),
            Mode::Commit { confirm_token: None },
            |cx, _input| {
                Box::pin(async move {
                    assert!(cx.mutation_decision_id.is_none());
                    cx.emit("draft.prepared", None, json!({})).await?;
                    Ok(json!({ "ok": true }))
                })
            },
        )
        .await,
    );
    assert!(r.get("mutation_decision_id").is_none());

    // Agent read command records no decision.
    TestApp::ok(app.run(&agent, c, "company.get", empty()).await);

    let mut tx = app.store.begin(c).await.unwrap();
    let decisions = mutation_decisions::list(&mut tx, None, 50).await.unwrap();
    tx.rollback().await.unwrap();
    assert!(decisions.is_empty());

    // Person events have null mutation_decision_id.
    let events = TestApp::ok(app.run(&owner, c, "event.list", empty()).await);
    let evs = events["events"].as_array().unwrap();
    assert_eq!(evs.len(), 2);
    for ev in evs {
        assert!(ev["mutation_decision_id"].is_null());
    }
}

#[tokio::test]
async fn rejected_scope_records_rejection_and_writes_nothing() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let (agent, raw_key) = app.agent(c, &owner, &[Permission::Read]).await;
    let key_id = agent_key_id(&agent);

    let handler_called = Arc::new(AtomicBool::new(false));
    let flag = handler_called.clone();

    let err = commands::run_spec(
        &app.state,
        &agent,
        c,
        &AGENT_WRITE_SPEC,
        json!({ "x": 1 }),
        Mode::Commit { confirm_token: None },
        move |cx, _input| {
            Box::pin(async move {
                flag.store(true, Ordering::SeqCst);
                cx.emit("draft.prepared", None, json!({})).await?;
                Ok(json!({}))
            })
        },
    )
    .await
    .unwrap_err();

    assert!(!handler_called.load(Ordering::SeqCst), "handler must not execute");
    assert_eq!(err.code(), "mutation_not_authorized");
    assert_eq!(err.status(), StatusCode::FORBIDDEN);
    let decision = err.decision().expect("error carries policy decision");
    assert_eq!(decision.policy_id, "AGENT_COMMAND_V1");
    assert_eq!(decision.outcome, Outcome::Reject);
    assert_eq!(decision.reason, "scope_missing");

    // Rejection is persisted, while zero events were written.
    let mut tx = app.store.begin(c).await.unwrap();
    let decisions = mutation_decisions::list(&mut tx, None, 50).await.unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(decisions.len(), 1);
    assert_eq!(decisions[0].outcome, "reject");
    assert_eq!(decisions[0].reason, "scope_missing");
    assert_eq!(decisions[0].action, "draft.prepare");
    assert_eq!(decisions[0].source, "agent.draft.prepare");
    assert_eq!(decisions[0].initiator_kind, "agent");
    assert_eq!(decisions[0].initiator_id, Some(key_id));

    let events = TestApp::ok(app.run(&owner, c, "event.list", empty()).await);
    assert!(events["events"].as_array().unwrap().is_empty());

    // Also verify the REST error response includes code + decision on a real
    // non-Read registry command (`period.create` requires Control scope).
    let req = Request::post(format!("/api/companies/{c}/commands/period.create"))
        .header("authorization", format!("Bearer {raw_key}"))
        .header("content-type", "application/json")
        .body(Body::from(
            json!({
                "input": { "name": "Jan", "start_date": "2026-01-01", "end_date": "2026-01-31" }
            })
            .to_string(),
        ))
        .unwrap();
    let res = visibooks_server::router(app.state.clone()).oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    let body: Value = serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body["error"]["code"], "mutation_not_authorized");
    assert_eq!(body["error"]["decision"]["policy_id"], "AGENT_COMMAND_V1");
    assert_eq!(body["error"]["decision"]["outcome"], "reject");
    assert_eq!(body["error"]["decision"]["reason"], "scope_missing");

    // No period was created, and the rejection was recorded.
    let periods = TestApp::ok(app.run(&owner, c, "period.list", empty()).await);
    assert!(periods["periods"].as_array().unwrap().is_empty());
    let mut tx = app.store.begin(c).await.unwrap();
    let decisions = mutation_decisions::list(&mut tx, None, 50).await.unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(decisions.len(), 2);
}

#[tokio::test]
async fn mutation_decisions_are_immutable_and_rls_isolated() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c_a = app.company(&owner).await;
    let c_b = app.company(&owner).await;
    let (agent_a, _) = app.agent(c_a, &owner, &[Permission::Prepare]).await;

    let res = TestApp::ok(
        commands::run_spec(
            &app.state,
            &agent_a,
            c_a,
            &AGENT_WRITE_SPEC,
            empty(),
            Mode::Commit { confirm_token: None },
            |cx, _input| {
                Box::pin(async move {
                    cx.emit("draft.prepared", None, json!({})).await?;
                    Ok(json!({ "ok": true }))
                })
            },
        )
        .await,
    );
    let decision_id: Uuid = res["mutation_decision_id"].as_str().unwrap().parse().unwrap();

    // UPDATE is refused by trigger.
    let mut tx = app.store.begin(c_a).await.unwrap();
    let update_err = sqlx::query("UPDATE mutation_decisions SET reason = 'changed' WHERE id = $1")
        .bind(decision_id)
        .execute(&mut *tx)
        .await
        .unwrap_err();
    assert!(update_err.to_string().contains("append-only"), "{update_err}");
    tx.rollback().await.unwrap();

    // DELETE is refused by trigger.
    let mut tx = app.store.begin(c_a).await.unwrap();
    let delete_err = sqlx::query("DELETE FROM mutation_decisions WHERE id = $1")
        .bind(decision_id)
        .execute(&mut *tx)
        .await
        .unwrap_err();
    assert!(delete_err.to_string().contains("append-only"), "{delete_err}");
    tx.rollback().await.unwrap();

    // Company B cannot see Company A's decisions.
    let mut tx_b = app.store.begin(c_b).await.unwrap();
    assert!(mutation_decisions::get(&mut tx_b, decision_id).await.unwrap().is_none());
    assert!(mutation_decisions::list(&mut tx_b, None, 50).await.unwrap().is_empty());
    tx_b.rollback().await.unwrap();

    // Unscoped transaction sees zero rows.
    let mut tx_unscoped = app.store.begin_unscoped().await.unwrap();
    let count: i64 = sqlx::query("SELECT count(*) AS n FROM mutation_decisions")
        .fetch_one(&mut *tx_unscoped)
        .await
        .unwrap()
        .get("n");
    tx_unscoped.rollback().await.unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn failed_handler_rolls_back_authorized_decision() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let (agent, _) = app.agent(c, &owner, &[Permission::Prepare]).await;

    let err = commands::run_spec(
        &app.state,
        &agent,
        c,
        &AGENT_WRITE_SPEC,
        empty(),
        Mode::Commit { confirm_token: None },
        |_cx, _input| Box::pin(async { Err(CommandError::Invalid("bad payload".into())) }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), "invalid_input");

    let mut tx = app.store.begin(c).await.unwrap();
    let decisions = mutation_decisions::list(&mut tx, None, 50).await.unwrap();
    tx.rollback().await.unwrap();
    assert!(decisions.is_empty());
}

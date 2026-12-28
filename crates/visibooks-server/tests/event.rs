mod common;

use std::collections::HashSet;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{Duration, TimeZone, Utc};
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::commands::{self, RiskTier};
use visibooks_domain::permissions::{Permission, Role};
use visibooks_server::Actor;
use visibooks_store::events::{self, ActorKind, NewEvent};

fn person_id(actor: &Actor) -> Uuid {
    match actor {
        Actor::Person { person_id } => *person_id,
        _ => panic!("expected Actor::Person"),
    }
}

async fn count_events(app: &TestApp, company: Uuid) -> usize {
    let mut tx = app.store.begin(company).await.unwrap();
    let page = events::list(
        &mut tx,
        events::ListEventsFilter {
            limit: Some(200),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(
        !page.has_more,
        "count_events helper assumes <= 200 events in test company"
    );
    page.events.len()
}

#[tokio::test]
async fn event_list_orders_newest_first_filters_by_kind_since_entity_and_paginates() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let alice = app.person("Alice Books").await;
    let c = app.company(&alice).await;

    let t0 = Utc.with_ymd_and_hms(2026, 2, 1, 10, 0, 0).unwrap();
    app.set_now(t0);
    TestApp::ok(app.run(&alice, c, "company.rename", json!({ "name": "Co 1" })).await);

    app.set_now(t0 + Duration::hours(1));
    let acct = TestApp::ok(
        app.run(
            &alice,
            c,
            "account.create",
            json!({ "name": "Operating Cash", "account_type": "asset" }),
        )
        .await,
    );
    let acct_id: Uuid = acct["account"]["id"].as_str().unwrap().parse().unwrap();

    app.set_now(t0 + Duration::hours(2));
    TestApp::ok(app.run(&alice, c, "company.rename", json!({ "name": "Co 2" })).await);

    app.set_now(t0 + Duration::hours(3));
    TestApp::ok(
        app.run(
            &alice,
            c,
            "account.update",
            json!({ "id": acct_id, "name": "Main Checking" }),
        )
        .await,
    );

    app.set_now(t0 + Duration::hours(4));
    TestApp::ok(app.run(&alice, c, "company.rename", json!({ "name": "Co 3" })).await);

    // Full list: newest first, has_more false, next_before null.
    let all = TestApp::ok(app.run(&alice, c, "event.list", empty()).await);
    let evs = all["events"].as_array().unwrap();
    assert_eq!(evs.len(), 5);
    assert_eq!(all["has_more"], false);
    assert!(all["next_before"].is_null());

    let kinds: Vec<&str> = evs.iter().map(|e| e["kind"].as_str().unwrap()).collect();
    assert_eq!(
        kinds,
        vec![
            "company.renamed",
            "account.updated",
            "company.renamed",
            "account.created",
            "company.renamed",
        ]
    );
    let ids: Vec<i64> = evs.iter().map(|e| e["id"].as_i64().unwrap()).collect();
    assert!(ids.windows(2).all(|w| w[0] > w[1]), "events must be newest first");

    // Filter by kind.
    let renames = TestApp::ok(
        app.run(&alice, c, "event.list", json!({ "kind": "company.renamed" }))
            .await,
    );
    let rename_evs = renames["events"].as_array().unwrap();
    assert_eq!(rename_evs.len(), 3);
    assert_eq!(renames["has_more"], false);
    assert_eq!(rename_evs[0]["payload"]["to"], "Co 3");
    assert_eq!(rename_evs[1]["payload"]["to"], "Co 2");
    assert_eq!(rename_evs[2]["payload"]["to"], "Co 1");

    // Filter by since (inclusive of exact timestamp).
    let since_t2 = (t0 + Duration::hours(2)).to_rfc3339();
    let recent = TestApp::ok(app.run(&alice, c, "event.list", json!({ "since": since_t2 })).await);
    let recent_evs = recent["events"].as_array().unwrap();
    assert_eq!(recent_evs.len(), 3);
    assert_eq!(recent_evs[0]["payload"]["to"], "Co 3");
    assert_eq!(recent_evs[1]["kind"], "account.updated");
    assert_eq!(recent_evs[2]["payload"]["to"], "Co 2");

    // Combined filter: kind + since.
    let recent_renames = TestApp::ok(
        app.run(
            &alice,
            c,
            "event.list",
            json!({ "kind": "company.renamed", "since": since_t2 }),
        )
        .await,
    );
    assert_eq!(recent_renames["events"].as_array().unwrap().len(), 2);

    // Filter by entity_id.
    let acct_evs = TestApp::ok(app.run(&alice, c, "event.list", json!({ "entity_id": acct_id })).await);
    let acct_kinds: Vec<&str> = acct_evs["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert_eq!(acct_kinds, vec!["account.updated", "account.created"]);

    // Cursor pagination with `before` and `limit` = 2 across all 5 events (2 + 2 + 1).
    let p1 = TestApp::ok(app.run(&alice, c, "event.list", json!({ "limit": 2 })).await);
    assert_eq!(p1["events"].as_array().unwrap().len(), 2);
    assert_eq!(p1["has_more"], true);
    let cursor1 = p1["next_before"].as_i64().unwrap();
    assert_eq!(cursor1, p1["events"][1]["id"].as_i64().unwrap());

    let p2 = TestApp::ok(
        app.run(&alice, c, "event.list", json!({ "before": cursor1, "limit": 2 }))
            .await,
    );
    assert_eq!(p2["events"].as_array().unwrap().len(), 2);
    assert_eq!(p2["has_more"], true);
    let cursor2 = p2["next_before"].as_i64().unwrap();
    assert_eq!(cursor2, p2["events"][1]["id"].as_i64().unwrap());

    let p3 = TestApp::ok(
        app.run(&alice, c, "event.list", json!({ "before": cursor2, "limit": 2 }))
            .await,
    );
    assert_eq!(p3["events"].as_array().unwrap().len(), 1);
    assert_eq!(p3["has_more"], false);
    assert!(p3["next_before"].is_null());

    // Reassembled pages match the full list with no duplicates or gaps.
    let mut paged_ids = Vec::new();
    for page in [&p1, &p2, &p3] {
        for e in page["events"].as_array().unwrap() {
            paged_ids.push(e["id"].as_i64().unwrap());
        }
    }
    assert_eq!(paged_ids, ids);

    // Exact boundary: limit == total remaining rows => has_more is false (no off-by-one).
    let exact = TestApp::ok(app.run(&alice, c, "event.list", json!({ "limit": 5 })).await);
    assert_eq!(exact["events"].as_array().unwrap().len(), 5);
    assert_eq!(exact["has_more"], false);
    assert!(exact["next_before"].is_null());
}

#[tokio::test]
async fn event_list_enforces_default_limit_50_and_clamps_to_1_200() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    // Seed 205 events directly in the company's transaction to test default 50 and max 200.
    let mut tx = app.store.begin(c).await.unwrap();
    for i in 0..205_i64 {
        events::append(
            &mut tx,
            NewEvent {
                company_id: c,
                kind: "test.seeded",
                entity_id: None,
                actor_kind: ActorKind::System,
                actor_id: None,
                command: None,
                mutation_decision_id: None,
                run_id: None,
                payload: &json!({ "seq": i }),
                at: app.now() + Duration::seconds(i),
            },
        )
        .await
        .unwrap();
    }
    tx.commit().await.unwrap();

    // Default limit is 50.
    let default_page = TestApp::ok(app.run(&owner, c, "event.list", empty()).await);
    assert_eq!(default_page["events"].as_array().unwrap().len(), 50);
    assert_eq!(default_page["has_more"], true);
    assert!(default_page["next_before"].is_i64());

    // Limit > 200 clamps to 200.
    let max_page = TestApp::ok(app.run(&owner, c, "event.list", json!({ "limit": 500 })).await);
    assert_eq!(max_page["events"].as_array().unwrap().len(), 200);
    assert_eq!(max_page["has_more"], true);

    // Limit < 1 clamps to 1.
    let min_page = TestApp::ok(app.run(&owner, c, "event.list", json!({ "limit": 0 })).await);
    assert_eq!(min_page["events"].as_array().unwrap().len(), 1);
    assert_eq!(min_page["has_more"], true);
}

#[tokio::test]
async fn event_list_includes_actor_kind_id_and_person_name_and_email() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let alice = app.person("Alice Auditor").await;
    let alice_id = person_id(&alice);
    let c = app.company(&alice).await;

    // Person event.
    TestApp::ok(
        app.run(&alice, c, "company.rename", json!({ "name": "Audited LLC" }))
            .await,
    );

    // Agent event (period.create is not person_only; needs Control? Actually check actor via direct append for agent & system).
    let (agent, _) = app.agent(c, &alice, &[Permission::Read, Permission::Prepare]).await;
    let agent_key_id = match agent {
        Actor::Agent { key_id, .. } => key_id,
        _ => unreachable!(),
    };
    let mut tx = app.store.begin(c).await.unwrap();
    events::append(
        &mut tx,
        NewEvent {
            company_id: c,
            kind: "agent.prepared",
            entity_id: None,
            actor_kind: ActorKind::Agent,
            actor_id: Some(agent_key_id),
            command: None,
            mutation_decision_id: None,
            run_id: None,
            payload: &json!({ "note": "prepared" }),
            at: app.now() + Duration::seconds(1),
        },
    )
    .await
    .unwrap();
    events::append(
        &mut tx,
        NewEvent {
            company_id: c,
            kind: "system.housekeeping",
            entity_id: None,
            actor_kind: ActorKind::System,
            actor_id: None,
            command: None,
            mutation_decision_id: None,
            run_id: None,
            payload: &json!({}),
            at: app.now() + Duration::seconds(2),
        },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let list = TestApp::ok(app.run(&alice, c, "event.list", empty()).await);
    let evs = list["events"].as_array().unwrap();
    assert_eq!(evs.len(), 3);

    // System event.
    assert_eq!(evs[0]["kind"], "system.housekeeping");
    assert_eq!(evs[0]["actor_kind"], "system");
    assert!(evs[0]["actor_id"].is_null());
    assert!(evs[0]["actor_name"].is_null());
    assert!(evs[0]["actor_email"].is_null());

    // Agent event.
    assert_eq!(evs[1]["kind"], "agent.prepared");
    assert_eq!(evs[1]["actor_kind"], "agent");
    assert_eq!(evs[1]["actor_id"], agent_key_id.to_string());
    assert!(evs[1]["actor_name"].is_null());
    assert!(evs[1]["actor_email"].is_null());

    // Person event.
    assert_eq!(evs[2]["kind"], "company.renamed");
    assert_eq!(evs[2]["actor_kind"], "person");
    assert_eq!(evs[2]["actor_id"], alice_id.to_string());
    assert_eq!(evs[2]["actor_name"], "Alice Auditor");
    let email = evs[2]["actor_email"].as_str().expect("person email present");
    assert!(email.ends_with("@example.test"), "unexpected email {email}");
}

#[tokio::test]
async fn event_list_validates_inputs_and_enforces_permissions_and_rls() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let viewer = app.person("Viewer").await;
    let stranger = app.person("Stranger").await;
    let c1 = app.company(&owner).await;
    let c2 = app.company(&owner).await;
    app.grant(c1, &viewer, Role::Viewer).await;

    let (read_agent, read_key) = app.agent(c1, &owner, &[Permission::Read]).await;
    let (write_only_agent, _) = app.agent(c1, &owner, &[Permission::Prepare]).await;

    TestApp::ok(app.run(&owner, c1, "company.rename", json!({ "name": "One" })).await);
    TestApp::ok(app.run(&owner, c2, "company.rename", json!({ "name": "Two" })).await);

    // Validation errors.
    assert_eq!(
        code(app.run(&owner, c1, "event.list", json!({ "kind": "   " })).await),
        "invalid_input"
    );
    assert_eq!(
        code(app.run(&owner, c1, "event.list", json!({ "before": 0 })).await),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(&owner, c1, "event.list", json!({ "since": "not-a-timestamp" }))
                .await
        ),
        "invalid_input"
    );
    assert_eq!(
        code(app.run(&owner, c1, "event.list", json!({ "unknown": true })).await),
        "invalid_input"
    );

    // Permissions.
    assert_eq!(code(app.run(&stranger, c1, "event.list", empty()).await), "not_found");
    assert_eq!(
        code(app.run(&write_only_agent, c1, "event.list", empty()).await),
        "forbidden"
    );
    let viewer_res = TestApp::ok(app.run(&viewer, c1, "event.list", empty()).await);
    assert_eq!(viewer_res["events"].as_array().unwrap().len(), 1);
    assert_eq!(viewer_res["events"][0]["payload"]["to"], "One");

    let agent_res = TestApp::ok(app.run(&read_agent, c1, "event.list", empty()).await);
    assert_eq!(agent_res["events"].as_array().unwrap().len(), 1);

    // REST + MCP expose event.list with the extended contract.
    let rest_req = Request::post(format!("/api/companies/{c1}/commands/event.list"))
        .header("authorization", format!("Bearer {read_key}"))
        .header("content-type", "application/json")
        .body(Body::from(
            json!({ "input": { "kind": "company.renamed", "limit": 10 } }).to_string(),
        ))
        .unwrap();
    let rest_res = visibooks_server::router(app.state.clone())
        .oneshot(rest_req)
        .await
        .unwrap();
    assert_eq!(rest_res.status(), StatusCode::OK);
    let rest_body: Value = serde_json::from_slice(&rest_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(rest_body["events"].as_array().unwrap().len(), 1);
    assert_eq!(rest_body["has_more"], false);
    assert_eq!(rest_body["events"][0]["actor_name"], "Owner");

    let mcp_req = Request::post("/mcp")
        .header("authorization", format!("Bearer {read_key}"))
        .header("content-type", "application/json")
        .body(Body::from(
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "event_list",
                    "arguments": { "kind": "company.renamed", "limit": 5 }
                }
            })
            .to_string(),
        ))
        .unwrap();
    let mcp_res = visibooks_server::router(app.state.clone())
        .oneshot(mcp_req)
        .await
        .unwrap();
    let mcp_body: Value = serde_json::from_slice(&mcp_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(
        mcp_body["result"]["structuredContent"]["events"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(mcp_body["result"]["structuredContent"]["has_more"], false);
}

#[tokio::test]
async fn events_for_entity_returns_newest_first_with_actor_details_and_rls() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Detail Owner").await;
    let c1 = app.company(&owner).await;
    let c2 = app.company(&owner).await;

    let acct = TestApp::ok(
        app.run(
            &owner,
            c1,
            "account.create",
            json!({ "name": "Cash", "account_type": "asset" }),
        )
        .await,
    );
    let acct_id: Uuid = acct["account"]["id"].as_str().unwrap().parse().unwrap();

    TestApp::ok(
        app.run(
            &owner,
            c1,
            "account.update",
            json!({ "id": acct_id, "name": "Petty Cash" }),
        )
        .await,
    );
    TestApp::ok(
        app.run(&owner, c1, "account.deactivate", json!({ "id": acct_id }))
            .await,
    );
    // Unrelated event on the same company.
    TestApp::ok(
        app.run(&owner, c1, "company.rename", json!({ "name": "Renamed" }))
            .await,
    );

    let mut tx1 = app.store.begin(c1).await.unwrap();
    let all_for_acct = events::events_for_entity(&mut tx1, acct_id, 50).await.unwrap();
    let kinds: Vec<&str> = all_for_acct.iter().map(|e| e.kind.as_str()).collect();
    assert_eq!(kinds, vec!["account.deactivated", "account.updated", "account.created"]);
    assert_eq!(all_for_acct[0].actor_kind, "person");
    assert_eq!(all_for_acct[0].actor_name.as_deref(), Some("Detail Owner"));
    assert!(all_for_acct[0].actor_email.is_some());

    // Limit is honored and clamped.
    let limited = events::events_for_entity(&mut tx1, acct_id, 2).await.unwrap();
    assert_eq!(limited.len(), 2);
    assert_eq!(limited[0].kind, "account.deactivated");
    assert_eq!(limited[1].kind, "account.updated");
    tx1.rollback().await.unwrap();

    // RLS prevents another company from reading this entity's events.
    let mut tx2 = app.store.begin(c2).await.unwrap();
    let cross = events::events_for_entity(&mut tx2, acct_id, 50).await.unwrap();
    assert!(cross.is_empty());
    tx2.rollback().await.unwrap();
}

#[tokio::test]
async fn database_refuses_both_update_and_delete_on_events() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    TestApp::ok(
        app.run(&owner, c, "company.rename", json!({ "name": "Immutable Co" }))
            .await,
    );

    let mut tx = app.store.begin(c).await.unwrap();
    let update_err = sqlx::query("UPDATE events SET payload = '{}'::jsonb")
        .execute(&mut *tx)
        .await
        .unwrap_err();
    assert!(update_err.to_string().contains("append-only"), "{update_err}");
    tx.rollback().await.unwrap();

    let mut tx = app.store.begin(c).await.unwrap();
    let delete_err = sqlx::query("DELETE FROM events").execute(&mut *tx).await.unwrap_err();
    assert!(delete_err.to_string().contains("append-only"), "{delete_err}");
    tx.rollback().await.unwrap();
}

/// Walks every registered non-Read command in `visibooks_domain::commands::all()`
/// and verifies that:
/// 1. Every successful commit appends at least one event in the same transaction
///    with `command == spec.name` and returns non-empty `event_ids`.
/// 2. Preview rolls back without persisting any events.
/// 3. No-op writes are refused with `no_change` and append zero events.
/// 4. No registered non-Read command can succeed without emitting an event, and
///    no registered Read command ever emits an event.
#[tokio::test]
async fn every_registered_non_read_command_requires_an_event_and_enforces_no_change() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Invariant Owner").await;
    let member = app.person("Member").await;
    let member_id = person_id(&member);

    let mut exercised_writes = HashSet::new();

    for spec in commands::all().filter(|c| c.tier != RiskTier::Read) {
        let c = app.company(&owner).await;
        let before = count_events(&app, c).await;

        // Prepare minimal valid input (and optional no-op input) per command.
        let fixture: Option<(Value, Option<Value>)> = match spec.name {
            "company.rename" => Some((json!({ "name": "New Name" }), Some(json!({ "name": "New Name" })))),
            "grant.set" => Some((
                json!({ "person_id": member_id, "role": "viewer" }),
                Some(json!({ "person_id": member_id, "role": "viewer" })),
            )),
            "grant.remove" => {
                app.grant(c, &member, Role::Viewer).await;
                Some((json!({ "person_id": member_id }), None))
            }
            "agent_key.create" => Some((json!({ "name": "Bot", "scopes": ["read"] }), None)),
            "agent_key.revoke" => {
                let created = TestApp::ok(
                    app.run(
                        &owner,
                        c,
                        "agent_key.create",
                        json!({ "name": "Bot", "scopes": ["read"] }),
                    )
                    .await,
                );
                let key_id = created["agent_key"]["id"].as_str().unwrap().to_owned();
                Some((json!({ "key_id": key_id }), Some(json!({ "key_id": key_id }))))
            }
            "account.create" => Some((json!({ "name": "Cash", "account_type": "asset" }), None)),
            "account.update" => {
                let acct = TestApp::ok(
                    app.run(
                        &owner,
                        c,
                        "account.create",
                        json!({ "name": "Cash", "account_type": "asset" }),
                    )
                    .await,
                );
                let id = acct["account"]["id"].as_str().unwrap().to_owned();
                Some((
                    json!({ "id": id, "name": "Operating Cash" }),
                    Some(json!({ "id": id, "name": "Operating Cash" })),
                ))
            }
            "account.deactivate" => {
                let acct = TestApp::ok(
                    app.run(
                        &owner,
                        c,
                        "account.create",
                        json!({ "name": "Cash", "account_type": "asset" }),
                    )
                    .await,
                );
                let id = acct["account"]["id"].as_str().unwrap().to_owned();
                Some((json!({ "id": id }), Some(json!({ "id": id }))))
            }
            "account.reactivate" => {
                let acct = TestApp::ok(
                    app.run(
                        &owner,
                        c,
                        "account.create",
                        json!({ "name": "Cash", "account_type": "asset" }),
                    )
                    .await,
                );
                let id = acct["account"]["id"].as_str().unwrap().to_owned();
                TestApp::ok(app.run(&owner, c, "account.deactivate", json!({ "id": id })).await);
                Some((json!({ "id": id }), Some(json!({ "id": id }))))
            }
            "account.delete" => {
                let acct = TestApp::ok(
                    app.run(
                        &owner,
                        c,
                        "account.create",
                        json!({ "name": "Temp", "account_type": "expense" }),
                    )
                    .await,
                );
                let id = acct["account"]["id"].as_str().unwrap().to_owned();
                Some((json!({ "id": id }), None))
            }
            "period.create" => Some((
                json!({ "name": "Jan 2026", "start_date": "2026-01-01", "end_date": "2026-01-31" }),
                None,
            )),
            "period.update" => {
                let p = TestApp::ok(
                    app.run(
                        &owner,
                        c,
                        "period.create",
                        json!({ "name": "Jan 2026", "start_date": "2026-01-01", "end_date": "2026-01-31" }),
                    )
                    .await,
                );
                let id = p["period"]["id"].as_str().unwrap().to_owned();
                Some((
                    json!({ "id": id, "name": "January 2026" }),
                    Some(json!({ "id": id, "name": "January 2026" })),
                ))
            }
            "period.delete" => {
                let p = TestApp::ok(
                    app.run(
                        &owner,
                        c,
                        "period.create",
                        json!({ "name": "Jan 2026", "start_date": "2026-01-01", "end_date": "2026-01-31" }),
                    )
                    .await,
                );
                let id = p["period"]["id"].as_str().unwrap().to_owned();
                Some((json!({ "id": id }), None))
            }
            "period.close" => {
                let p = TestApp::ok(
                    app.run(
                        &owner,
                        c,
                        "period.create",
                        json!({ "name": "Jan 2026", "start_date": "2026-01-01", "end_date": "2026-01-31" }),
                    )
                    .await,
                );
                let id = p["period"]["id"].as_str().unwrap().to_owned();
                Some((json!({ "id": id }), None))
            }
            "period.reopen" => {
                let p = TestApp::ok(
                    app.run(
                        &owner,
                        c,
                        "period.create",
                        json!({ "name": "Jan 2026", "start_date": "2026-01-01", "end_date": "2026-01-31" }),
                    )
                    .await,
                );
                let id = p["period"]["id"].as_str().unwrap().to_owned();
                TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": id })).await);
                Some((json!({ "id": id }), None))
            }
            _ => None,
        };

        if let Some((valid_input, noop_input)) = fixture {
            let count_before_cmd = count_events(&app, c).await;

            // Preview must succeed without persisting any event.
            let preview_res = TestApp::ok(app.preview(&owner, c, spec.name, valid_input.clone()).await);
            assert_eq!(preview_res["preview"], true, "preview flag missing for {}", spec.name);
            assert_eq!(
                count_events(&app, c).await,
                count_before_cmd,
                "preview of {} must not persist events",
                spec.name
            );

            // Confirmed commands must refuse commit without confirm_token and emit nothing.
            if spec.tier == RiskTier::Confirmed {
                assert_eq!(
                    code(app.run(&owner, c, spec.name, valid_input.clone()).await),
                    "needs_confirmation",
                    "{} must require confirmation",
                    spec.name
                );
                assert_eq!(
                    count_events(&app, c).await,
                    count_before_cmd,
                    "unconfirmed {} must not persist events",
                    spec.name
                );
            }

            // Real commit must return non-empty event_ids and persist matching events.
            let res = match spec.tier {
                RiskTier::Confirmed => TestApp::ok(app.confirm(&owner, c, spec.name, valid_input).await),
                RiskTier::Routine => TestApp::ok(app.run(&owner, c, spec.name, valid_input).await),
                RiskTier::Read => unreachable!(),
            };
            let event_ids = res["event_ids"]
                .as_array()
                .unwrap_or_else(|| panic!("{} succeeded without event_ids", spec.name));
            assert!(
                !event_ids.is_empty(),
                "{} must append at least one event on commit",
                spec.name
            );

            let count_after_cmd = count_events(&app, c).await;
            assert_eq!(
                count_after_cmd,
                count_before_cmd + event_ids.len(),
                "{} persisted wrong number of events",
                spec.name
            );

            // Verify newest events carry the command name.
            let listed = TestApp::ok(
                app.run(&owner, c, "event.list", json!({ "limit": event_ids.len() }))
                    .await,
            );
            let persisted_ids: Vec<i64> = listed["events"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| {
                    assert_eq!(
                        e["command"], spec.name,
                        "event emitted by {} missing command name",
                        spec.name
                    );
                    e["id"].as_i64().unwrap()
                })
                .collect();
            for eid in event_ids {
                assert!(
                    persisted_ids.contains(&eid.as_i64().unwrap()),
                    "{} returned event id {} not found in event log",
                    spec.name,
                    eid
                );
            }

            // Re-running with no-op input must be refused as `no_change` and append 0 events.
            if let Some(noop) = noop_input {
                assert_eq!(
                    code(app.run(&owner, c, spec.name, noop).await),
                    "no_change",
                    "{} must refuse no-op with no_change",
                    spec.name
                );
                assert_eq!(
                    count_events(&app, c).await,
                    count_after_cmd,
                    "no_change refusal for {} must not persist events",
                    spec.name
                );
            }

            exercised_writes.insert(spec.name);
        } else {
            // Forward-compatibility guard for commands added by other branches:
            // invoking a non-Read command must never succeed without emitting an event.
            let res = app.run(&owner, c, spec.name, empty()).await;
            let after = count_events(&app, c).await;
            match res {
                Ok(v) => {
                    let ids = v["event_ids"]
                        .as_array()
                        .unwrap_or_else(|| panic!("{} succeeded without event_ids", spec.name));
                    assert!(!ids.is_empty(), "{} succeeded with empty event_ids", spec.name);
                    assert_eq!(after, before + ids.len());
                }
                Err(_) => {
                    assert_eq!(after, before, "failed {} must not persist events", spec.name);
                }
            }
        }
    }

    assert!(
        exercised_writes.len() >= 15,
        "expected all baseline non-Read commands to be exercised, got {}",
        exercised_writes.len()
    );

    // Read commands must never append events.
    let c = app.company(&owner).await;
    let before = count_events(&app, c).await;
    for spec in commands::all().filter(|c| c.tier == RiskTier::Read) {
        let _ = app.run(&owner, c, spec.name, empty()).await;
        assert_eq!(
            count_events(&app, c).await,
            before,
            "Read command {} must never append events",
            spec.name
        );
    }
}

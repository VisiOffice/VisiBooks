mod common;

use axum::body::Body;
use axum::http::Request;
use chrono::{TimeZone, Utc};
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::Row;
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::permissions::{Permission, Role};

async fn create_type(app: &TestApp, actor: &visibooks_server::Actor, company: Uuid, input: Value) -> Value {
    TestApp::ok(app.run(actor, company, "segment_type.create", input).await)["segment_type"].clone()
}

async fn create_segment(app: &TestApp, actor: &visibooks_server::Actor, company: Uuid, input: Value) -> Value {
    TestApp::ok(app.run(actor, company, "segment.create", input).await)["segment"].clone()
}

async fn create_account(app: &TestApp, actor: &visibooks_server::Actor, company: Uuid, input: Value) -> Value {
    TestApp::ok(app.run(actor, company, "account.create", input).await)["account"].clone()
}

#[tokio::test]
async fn segment_type_crud_ordering_code_rules_and_rls() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let alice = app.person("Alice").await;
    let a = app.company(&alice).await;
    let b = app.company(&alice).await;

    let t1 = Utc.with_ymd_and_hms(2026, 3, 1, 9, 0, 0).unwrap();
    let t2 = Utc.with_ymd_and_hms(2026, 3, 2, 10, 0, 0).unwrap();
    app.set_now(t1);

    // Create out of position order in company A, plus same code in company B.
    let dept = create_type(
        &app,
        &alice,
        a,
        json!({ "name": "Department", "code": "department", "position": 2 }),
    )
    .await;
    let prop = create_type(
        &app,
        &alice,
        a,
        json!({ "name": "Property", "code": "property", "position": 0 }),
    )
    .await;
    let inactive_type = create_type(
        &app,
        &alice,
        a,
        json!({ "name": "Division", "code": "division", "position": 1, "active": false }),
    )
    .await;
    create_type(&app, &alice, b, json!({ "name": "Dept B", "code": "department" })).await;

    // Add one active and one inactive segment under Property.
    create_segment(
        &app,
        &alice,
        a,
        json!({ "segment_type_id": prop["id"], "name": "721 Oak St", "code": "oak_st" }),
    )
    .await;
    create_segment(
        &app,
        &alice,
        a,
        json!({ "segment_type_id": prop["id"], "name": "Archived Lot", "code": "old_lot", "active": false }),
    )
    .await;

    // Ordering: position ASC, then name ASC.
    let listed = TestApp::ok(app.run(&alice, a, "segment_type.list", empty()).await);
    let codes: Vec<&str> = listed["segment_types"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["code"].as_str().unwrap())
        .collect();
    assert_eq!(codes, vec!["property", "division", "department"]);

    // Nested segments include only active segments (ports Rails segment_types_spec.rb).
    let prop_nested = listed["segment_types"][0]["segments"].as_array().unwrap();
    assert_eq!(prop_nested.len(), 1);
    assert_eq!(prop_nested[0]["name"], "721 Oak St");
    assert_eq!(prop_nested[0]["accepts_postings"], true);

    // Active filter on segment_type.list.
    let active_types = TestApp::ok(app.run(&alice, a, "segment_type.list", json!({ "active": true })).await);
    assert_eq!(active_types["segment_types"].as_array().unwrap().len(), 2);
    let inactive_types = TestApp::ok(
        app.run(&alice, a, "segment_type.list", json!({ "active": false }))
            .await,
    );
    assert_eq!(inactive_types["segment_types"].as_array().unwrap().len(), 1);
    assert_eq!(inactive_types["segment_types"][0]["id"], inactive_type["id"]);

    // Get by id or code, and cross-company isolation.
    let by_id = TestApp::ok(
        app.run(&alice, a, "segment_type.get", json!({ "id": prop["id"] }))
            .await,
    );
    assert_eq!(by_id["segment_type"]["code"], "property");
    assert_eq!(by_id["segment_type"]["segments"].as_array().unwrap().len(), 1);

    let by_code = TestApp::ok(
        app.run(&alice, a, "segment_type.get", json!({ "code": "property" }))
            .await,
    );
    assert_eq!(by_code["segment_type"]["id"], prop["id"]);

    assert_eq!(
        code(
            app.run(&alice, b, "segment_type.get", json!({ "id": prop["id"] }))
                .await
        ),
        "not_found"
    );
    assert_eq!(
        code(app.run(&alice, a, "segment_type.get", empty()).await),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(
                &alice,
                a,
                "segment_type.get",
                json!({ "id": prop["id"], "code": "property" })
            )
            .await
        ),
        "invalid_input"
    );

    // Code format rules (ports Rails segment_type_spec.rb).
    for bad_code in ["123bad", "Bad", "_bad", "bad-code", "bad code", ""] {
        assert_eq!(
            code(
                app.run(
                    &alice,
                    a,
                    "segment_type.create",
                    json!({ "name": "Bad", "code": bad_code })
                )
                .await
            ),
            "invalid_segment_type_code",
            "expected invalid_segment_type_code for {bad_code:?}"
        );
    }

    // Duplicate code per company refused; same code in company B succeeded above.
    assert_eq!(
        code(
            app.run(
                &alice,
                a,
                "segment_type.create",
                json!({ "name": "Dup", "code": "department" })
            )
            .await
        ),
        "duplicate_segment_type_code"
    );

    // Blank name and unknown fields rejected.
    assert_eq!(
        code(
            app.run(
                &alice,
                a,
                "segment_type.create",
                json!({ "name": "   ", "code": "valid_code" })
            )
            .await
        ),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(
                &alice,
                a,
                "segment_type.create",
                json!({ "name": "Extra", "code": "valid_code", "bogus": 1 })
            )
            .await
        ),
        "invalid_input"
    );

    // Update uses clock, logs diff, refuses no_change.
    app.set_now(t2);
    let updated = TestApp::ok(
        app.run(
            &alice,
            a,
            "segment_type.update",
            json!({ "id": dept["id"], "name": "Cost Center", "position": 0 }),
        )
        .await,
    );
    assert_eq!(updated["segment_type"]["name"], "Cost Center");
    assert_eq!(updated["segment_type"]["position"], 0);
    assert_eq!(updated["segment_type"]["updated_at"], json!(t2));

    assert_eq!(
        code(
            app.run(
                &alice,
                a,
                "segment_type.update",
                json!({ "id": dept["id"], "name": "Cost Center" })
            )
            .await
        ),
        "no_change"
    );

    // Unscoped queries see zero rows across all three new tables (forced RLS).
    let mut tx = app.store.begin_unscoped().await.unwrap();
    for table in ["segment_types", "segments", "account_segment_requirements"] {
        let count: i64 = sqlx::query(sqlx::AssertSqlSafe(format!("SELECT count(*) AS n FROM {table}")))
            .fetch_one(&mut *tx)
            .await
            .unwrap()
            .get("n");
        assert_eq!(count, 0, "unscoped query saw rows in {table}");
    }
}

#[tokio::test]
async fn segment_type_enforces_max_five_and_delete_restrictions() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c1 = app.company(&owner).await;
    let c2 = app.company(&owner).await;

    let mut types = Vec::new();
    for i in 0..5 {
        let st = create_type(
            &app,
            &owner,
            c1,
            json!({ "name": format!("Type {i}"), "code": format!("type_{i}") }),
        )
        .await;
        types.push(st);
    }

    // 6th segment type in the same company is refused (ports Rails segment_type_spec.rb).
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "segment_type.create",
                json!({ "name": "Sixth", "code": "sixth" })
            )
            .await
        ),
        "max_segment_types_reached"
    );

    // Another company has its own 5-type cap.
    create_type(&app, &owner, c2, json!({ "name": "Type 0", "code": "type_0" })).await;

    // Attach a segment and an account requirement to types[0].
    let seg = create_segment(
        &app,
        &owner,
        c1,
        json!({ "segment_type_id": types[0]["id"], "name": "Seg 1", "code": "S1" }),
    )
    .await;
    let acct = create_account(
        &app,
        &owner,
        c1,
        json!({ "name": "Repairs", "account_type": "expense" }),
    )
    .await;
    TestApp::ok(
        app.run(
            &owner,
            c1,
            "segment_requirement.set",
            json!({ "account_id": acct["id"], "segment_type_ids": [types[0]["id"]] }),
        )
        .await,
    );

    // Direct delete without confirm_token needs confirmation.
    assert_eq!(
        code(
            app.run(&owner, c1, "segment_type.delete", json!({ "id": types[0]["id"] }))
                .await
        ),
        "needs_confirmation"
    );

    // Even preview/confirm refuses deleting a segment type while segments exist (ports Rails).
    assert_eq!(
        code(
            app.preview(&owner, c1, "segment_type.delete", json!({ "id": types[0]["id"] }))
                .await
        ),
        "conflict"
    );

    // Delete the segment first, then preview & confirm deleting the type.
    TestApp::ok(
        app.confirm(&owner, c1, "segment.delete", json!({ "id": seg["id"] }))
            .await,
    );

    let preview = TestApp::ok(
        app.preview(&owner, c1, "segment_type.delete", json!({ "id": types[0]["id"] }))
            .await,
    );
    assert_eq!(preview["preview"], true);
    assert_eq!(preview["removed_requirements"], 1);

    let deleted = TestApp::ok(
        app.confirm(&owner, c1, "segment_type.delete", json!({ "id": types[0]["id"] }))
            .await,
    );
    assert_eq!(deleted["removed_requirements"], 1);

    // Requirement was cascaded when segment type was deleted.
    let reqs = TestApp::ok(
        app.run(
            &owner,
            c1,
            "segment_requirement.list",
            json!({ "account_id": acct["id"] }),
        )
        .await,
    );
    assert!(reqs["requirements"].as_array().unwrap().is_empty());

    // Now that count is 4, creating a 5th type succeeds again.
    create_type(&app, &owner, c1, json!({ "name": "Fifth", "code": "fifth" })).await;
}

#[tokio::test]
async fn segment_crud_statuses_hierarchy_and_active_listing() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let other_c = app.company(&owner).await;

    let prop = create_type(&app, &owner, c, json!({ "name": "Property", "code": "property" })).await;
    let job = create_type(&app, &owner, c, json!({ "name": "Job", "code": "job" })).await;
    let other_prop = create_type(&app, &owner, other_c, json!({ "name": "Property", "code": "property" })).await;

    // Non-lowercase segment codes like "J-1" are valid (matching Rails).
    let job_seg = create_segment(
        &app,
        &owner,
        c,
        json!({ "segment_type_id": job["id"], "name": "Job One", "code": "J-1" }),
    )
    .await;
    assert_eq!(job_seg["status"], "open");
    assert_eq!(job_seg["accepts_postings"], true);

    // Same code is allowed in a different segment type, refused in the same type.
    let region = create_segment(
        &app,
        &owner,
        c,
        json!({ "segment_type_id": prop["id"], "name": "Region North", "code": "J-1" }),
    )
    .await;
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "segment.create",
                json!({ "segment_type_id": prop["id"], "name": "Dup", "code": "J-1" })
            )
            .await
        ),
        "duplicate_segment_code"
    );

    // Hierarchy: parent in same type works; parent in other type or other company refused.
    let child = create_segment(
        &app,
        &owner,
        c,
        json!({
            "segment_type_id": prop["id"],
            "name": "721 Oak St",
            "code": "oak_st",
            "parent_id": region["id"],
            "status": "active"
        }),
    )
    .await;
    assert_eq!(child["parent_id"], region["id"]);
    assert_eq!(child["status"], "active");
    assert_eq!(child["accepts_postings"], true);

    let grandchild = create_segment(
        &app,
        &owner,
        c,
        json!({
            "segment_type_id": prop["id"],
            "name": "Unit 2B",
            "code": "oak_2b",
            "parent_id": child["id"],
            "status": "complete"
        }),
    )
    .await;
    assert_eq!(grandchild["accepts_postings"], true);

    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "segment.create",
                json!({
                    "segment_type_id": prop["id"],
                    "name": "Wrong Parent",
                    "code": "wrong_p",
                    "parent_id": job_seg["id"]
                })
            )
            .await
        ),
        "parent_wrong_segment_type"
    );

    let foreign_seg = create_segment(
        &app,
        &owner,
        other_c,
        json!({ "segment_type_id": other_prop["id"], "name": "Foreign", "code": "f1" }),
    )
    .await;
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "segment.create",
                json!({
                    "segment_type_id": prop["id"],
                    "name": "Foreign Parent",
                    "code": "fp",
                    "parent_id": foreign_seg["id"]
                })
            )
            .await
        ),
        "parent_not_found"
    );

    // Self-parent and indirect cycles refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "segment.update",
                json!({ "id": region["id"], "parent_id": region["id"] })
            )
            .await
        ),
        "parent_cycle"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "segment.update",
                json!({ "id": region["id"], "parent_id": grandchild["id"] })
            )
            .await
        ),
        "parent_cycle"
    );

    // Closing a segment flips accepts_postings to false; deactivating hides from default listing.
    let closed_seg = create_segment(
        &app,
        &owner,
        c,
        json!({
            "segment_type_id": prop["id"],
            "name": "Old Warehouse",
            "code": "wh_old",
            "status": "closed"
        }),
    )
    .await;
    assert_eq!(closed_seg["status"], "closed");
    assert_eq!(closed_seg["accepts_postings"], false);

    let inactive_seg = create_segment(
        &app,
        &owner,
        c,
        json!({
            "segment_type_id": prop["id"],
            "name": "Hidden Lot",
            "code": "hidden",
            "active": false
        }),
    )
    .await;

    // Default segment.list returns only active segments ordered by name.
    let listed = TestApp::ok(
        app.run(&owner, c, "segment.list", json!({ "segment_type_id": prop["id"] }))
            .await,
    );
    let names: Vec<&str> = listed["segments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["721 Oak St", "Old Warehouse", "Region North", "Unit 2B"]);

    // include_inactive returns inactive segments too.
    let all_prop = TestApp::ok(
        app.run(
            &owner,
            c,
            "segment.list",
            json!({ "segment_type_id": prop["id"], "include_inactive": true }),
        )
        .await,
    );
    assert_eq!(all_prop["segments"].as_array().unwrap().len(), 5);

    // roots_only and status filters.
    let roots = TestApp::ok(
        app.run(
            &owner,
            c,
            "segment.list",
            json!({ "segment_type_id": prop["id"], "roots_only": true }),
        )
        .await,
    );
    let root_names: Vec<&str> = roots["segments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert_eq!(root_names, vec!["Old Warehouse", "Region North"]);

    let closed_only = TestApp::ok(
        app.run(
            &owner,
            c,
            "segment.list",
            json!({ "segment_type_id": prop["id"], "status": "closed" }),
        )
        .await,
    );
    assert_eq!(closed_only["segments"].as_array().unwrap().len(), 1);
    assert_eq!(closed_only["segments"][0]["id"], closed_seg["id"]);

    // Updating parent_id to null clears parent; no-op update refused.
    let cleared_parent = TestApp::ok(
        app.run(
            &owner,
            c,
            "segment.update",
            json!({ "id": grandchild["id"], "parent_id": null }),
        )
        .await,
    );
    assert!(cleared_parent["segment"]["parent_id"].is_null());
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "segment.update",
                json!({ "id": grandchild["id"], "parent_id": null })
            )
            .await
        ),
        "no_change"
    );

    // Deleting a parent segment nullifies direct children's parent_id and reports unlinked_children.
    let preview = TestApp::ok(
        app.preview(&owner, c, "segment.delete", json!({ "id": region["id"] }))
            .await,
    );
    assert_eq!(preview["unlinked_children"], 1);

    let deleted = TestApp::ok(
        app.confirm(&owner, c, "segment.delete", json!({ "id": region["id"] }))
            .await,
    );
    assert_eq!(deleted["unlinked_children"], 1);
    let child_after = TestApp::ok(app.run(&owner, c, "segment.get", json!({ "id": child["id"] })).await);
    assert!(child_after["segment"]["parent_id"].is_null());

    // Delete inactive segment works cleanly.
    TestApp::ok(
        app.confirm(&owner, c, "segment.delete", json!({ "id": inactive_seg["id"] }))
            .await,
    );
}

#[tokio::test]
async fn account_segment_requirements_set_clear_and_cascades() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c1 = app.company(&owner).await;
    let c2 = app.company(&owner).await;

    let acct1 = create_account(
        &app,
        &owner,
        c1,
        json!({ "name": "Repairs", "account_type": "expense" }),
    )
    .await;
    let acct2 = create_account(
        &app,
        &owner,
        c1,
        json!({ "name": "Rent Income", "account_type": "revenue" }),
    )
    .await;
    let other_acct = create_account(&app, &owner, c2, json!({ "name": "Other", "account_type": "expense" })).await;

    let prop = create_type(&app, &owner, c1, json!({ "name": "Property", "code": "property" })).await;
    let dept = create_type(&app, &owner, c1, json!({ "name": "Department", "code": "department" })).await;
    let other_type = create_type(&app, &owner, c2, json!({ "name": "Other Type", "code": "other" })).await;

    // Cross-company references refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "segment_requirement.set",
                json!({ "account_id": other_acct["id"], "segment_type_ids": [prop["id"]] })
            )
            .await
        ),
        "not_found"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "segment_requirement.set",
                json!({ "account_id": acct1["id"], "segment_type_ids": [other_type["id"]] })
            )
            .await
        ),
        "segment_type_not_found"
    );

    // Setting requirements deduplicates input and stores both.
    let set1 = TestApp::ok(
        app.run(
            &owner,
            c1,
            "segment_requirement.set",
            json!({ "account_id": acct1["id"], "segment_type_ids": [prop["id"], dept["id"], prop["id"]] }),
        )
        .await,
    );
    assert_eq!(set1["required_segment_type_ids"].as_array().unwrap().len(), 2);

    // Repeating same set is refused as no_change.
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "segment_requirement.set",
                json!({ "account_id": acct1["id"], "segment_type_ids": [dept["id"], prop["id"]] })
            )
            .await
        ),
        "no_change"
    );

    // Same segment type allowed on another account (ports Rails account_segment_requirement_spec.rb).
    TestApp::ok(
        app.run(
            &owner,
            c1,
            "segment_requirement.set",
            json!({ "account_id": acct2["id"], "segment_type_ids": [prop["id"]] }),
        )
        .await,
    );

    // List filters by account_id and segment_type_id.
    let by_type = TestApp::ok(
        app.run(
            &owner,
            c1,
            "segment_requirement.list",
            json!({ "segment_type_id": prop["id"] }),
        )
        .await,
    );
    assert_eq!(by_type["requirements"].as_array().unwrap().len(), 2);

    // Clear one segment type from acct1.
    let cleared_one = TestApp::ok(
        app.run(
            &owner,
            c1,
            "segment_requirement.clear",
            json!({ "account_id": acct1["id"], "segment_type_id": dept["id"] }),
        )
        .await,
    );
    assert_eq!(cleared_one["removed_segment_type_ids"], json!([dept["id"]]));
    assert_eq!(cleared_one["required_segment_type_ids"], json!([prop["id"]]));

    // Clearing a non-required type is no_change.
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "segment_requirement.clear",
                json!({ "account_id": acct1["id"], "segment_type_id": dept["id"] })
            )
            .await
        ),
        "no_change"
    );

    // Clear all remaining requirements on acct1.
    let cleared_all = TestApp::ok(
        app.run(
            &owner,
            c1,
            "segment_requirement.clear",
            json!({ "account_id": acct1["id"] }),
        )
        .await,
    );
    assert_eq!(cleared_all["removed_segment_type_ids"], json!([prop["id"]]));
    assert_eq!(cleared_all["required_segment_type_ids"], json!([]));

    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "segment_requirement.clear",
                json!({ "account_id": acct1["id"] })
            )
            .await
        ),
        "no_change"
    );

    // Deleting acct2 cascades its requirement cleanly.
    TestApp::ok(
        app.confirm(&owner, c1, "account.delete", json!({ "id": acct2["id"] }))
            .await,
    );
    let after_del = TestApp::ok(app.run(&owner, c1, "segment_requirement.list", empty()).await);
    assert!(after_del["requirements"].as_array().unwrap().is_empty());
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
async fn permissions_and_agent_mcp_boundaries() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let viewer = app.person("Viewer").await;
    let accountant = app.person("Accountant").await;
    let c = app.company(&owner).await;
    app.grant(c, &viewer, Role::Viewer).await;
    app.grant(c, &accountant, Role::Accountant).await;

    // Accountant can create/update/delete segment types, segments, and requirements.
    let prop = create_type(&app, &accountant, c, json!({ "name": "Property", "code": "property" })).await;
    let seg = create_segment(
        &app,
        &accountant,
        c,
        json!({ "segment_type_id": prop["id"], "name": "Oak St", "code": "oak" }),
    )
    .await;
    let acct = create_account(
        &app,
        &accountant,
        c,
        json!({ "name": "Repairs", "account_type": "expense" }),
    )
    .await;
    TestApp::ok(
        app.run(
            &accountant,
            c,
            "segment_requirement.set",
            json!({ "account_id": acct["id"], "segment_type_ids": [prop["id"]] }),
        )
        .await,
    );

    // Viewer can read, refused on writes.
    TestApp::ok(app.run(&viewer, c, "segment_type.list", empty()).await);
    TestApp::ok(app.run(&viewer, c, "segment.list", empty()).await);
    TestApp::ok(app.run(&viewer, c, "segment_requirement.list", empty()).await);
    assert_eq!(
        code(
            app.run(
                &viewer,
                c,
                "segment_type.create",
                json!({ "name": "Dept", "code": "dept" })
            )
            .await
        ),
        "forbidden"
    );
    assert_eq!(
        code(
            app.run(
                &viewer,
                c,
                "segment.create",
                json!({ "segment_type_id": prop["id"], "name": "Elm", "code": "elm" })
            )
            .await
        ),
        "forbidden"
    );
    assert_eq!(
        code(
            app.run(
                &viewer,
                c,
                "segment_requirement.clear",
                json!({ "account_id": acct["id"] })
            )
            .await
        ),
        "forbidden"
    );

    // Agent with Read + Post sees only read tools via MCP (writes are person_only).
    let (agent, key) = app
        .agent(c, &owner, &[Permission::Read, Permission::Prepare, Permission::Post])
        .await;
    let tools_resp = mcp(&app, &key, json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })).await;
    let tool_names: Vec<&str> = tools_resp["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    for expected_read in [
        "segment_type_list",
        "segment_type_get",
        "segment_list",
        "segment_get",
        "segment_requirement_list",
    ] {
        assert!(tool_names.contains(&expected_read), "missing {expected_read}");
    }
    for hidden_write in [
        "segment_type_create",
        "segment_type_update",
        "segment_type_delete",
        "segment_create",
        "segment_update",
        "segment_delete",
        "segment_requirement_set",
        "segment_requirement_clear",
    ] {
        assert!(!tool_names.contains(&hidden_write), "should hide {hidden_write}");
    }

    // Agent can read segments over MCP, but is refused person_only on direct write commands.
    let call = mcp(
        &app,
        &key,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "segment_list", "arguments": { "segment_type_id": prop["id"] } }
        }),
    )
    .await;
    assert_eq!(call["result"]["structuredContent"]["segments"][0]["id"], seg["id"]);
    assert_eq!(
        code(
            app.run(
                &agent,
                c,
                "segment_type.create",
                json!({ "name": "Agent Type", "code": "agent_type" })
            )
            .await
        ),
        "person_only"
    );
}

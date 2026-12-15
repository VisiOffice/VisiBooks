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

async fn enable_segmentation(app: &TestApp, actor: &visibooks_server::Actor, company: Uuid) {
    TestApp::ok(
        app.run(
            actor,
            company,
            "settings.update",
            json!({ "segmentation_enabled": true }),
        )
        .await,
    );
}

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
    enable_segmentation(&app, &alice, a).await;
    enable_segmentation(&app, &alice, b).await;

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

    // Unscoped queries see zero rows across all four segment tables (forced RLS).
    let mut tx = app.store.begin_unscoped().await.unwrap();
    for table in [
        "segment_types",
        "segments",
        "account_segment_requirements",
        "line_segments",
    ] {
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
    enable_segmentation(&app, &owner, c1).await;
    enable_segmentation(&app, &owner, c2).await;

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
    enable_segmentation(&app, &owner, c).await;
    enable_segmentation(&app, &owner, other_c).await;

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
    enable_segmentation(&app, &owner, c1).await;
    enable_segmentation(&app, &owner, c2).await;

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
    enable_segmentation(&app, &owner, c).await;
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
        "report_missing_segments",
        "report_unassigned_lines",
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
        "line_segment_batch_assign",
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

#[tokio::test]
async fn segment_type_create_gated_on_segmentation_enabled() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    // Default company settings have segmentation_enabled = false.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "segment_type.create",
                json!({ "name": "Property", "code": "property" })
            )
            .await
        ),
        "segmentation_disabled"
    );

    // Enabling segmentation allows creating segment types.
    enable_segmentation(&app, &owner, c).await;
    create_type(&app, &owner, c, json!({ "name": "Property", "code": "property" })).await;

    // Disabling segmentation again refuses new segment types.
    TestApp::ok(
        app.run(&owner, c, "settings.update", json!({ "segmentation_enabled": false }))
            .await,
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "segment_type.create",
                json!({ "name": "Department", "code": "department" })
            )
            .await
        ),
        "segmentation_disabled"
    );
}

#[tokio::test]
async fn journal_line_segments_create_update_get_duplicate_delete_guards_and_db_constraints() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c1 = app.company(&owner).await;
    let c2 = app.company(&owner).await;
    enable_segmentation(&app, &owner, c1).await;
    enable_segmentation(&app, &owner, c2).await;

    let cash = create_account(&app, &owner, c1, json!({ "name": "Cash", "account_type": "asset" })).await;
    let repairs = create_account(
        &app,
        &owner,
        c1,
        json!({ "name": "Repairs", "account_type": "expense" }),
    )
    .await;

    let prop_type = create_type(
        &app,
        &owner,
        c1,
        json!({ "name": "Property", "code": "property", "position": 0 }),
    )
    .await;
    let dept_type = create_type(
        &app,
        &owner,
        c1,
        json!({ "name": "Department", "code": "department", "position": 1 }),
    )
    .await;
    let foreign_type = create_type(&app, &owner, c2, json!({ "name": "Property", "code": "property" })).await;

    let oak = create_segment(
        &app,
        &owner,
        c1,
        json!({ "segment_type_id": prop_type["id"], "name": "721 Oak St", "code": "oak" }),
    )
    .await;
    let elm = create_segment(
        &app,
        &owner,
        c1,
        json!({ "segment_type_id": prop_type["id"], "name": "500 Elm Ave", "code": "elm" }),
    )
    .await;
    let ops = create_segment(
        &app,
        &owner,
        c1,
        json!({ "segment_type_id": dept_type["id"], "name": "Operations", "code": "ops" }),
    )
    .await;
    let foreign_seg = create_segment(
        &app,
        &owner,
        c2,
        json!({ "segment_type_id": foreign_type["id"], "name": "Foreign", "code": "f1" }),
    )
    .await;

    // Refuses duplicate segment type on the same line (ports Rails line_segment_spec.rb).
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "journal.create",
                json!({
                    "entry_date": "2026-01-15",
                    "lines": [
                        {
                            "account_id": repairs["id"],
                            "side": "debit",
                            "amount": 10_000,
                            "segments": [
                                { "segment_type_id": prop_type["id"], "segment_id": oak["id"] },
                                { "segment_type_id": prop_type["id"], "segment_id": elm["id"] }
                            ]
                        },
                        { "account_id": cash["id"], "side": "credit", "amount": 10_000 }
                    ]
                })
            )
            .await
        ),
        "duplicate_line_segment_type"
    );

    // Refuses segment belonging to a different segment type (ports Rails line_segment_spec.rb).
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "journal.create",
                json!({
                    "entry_date": "2026-01-15",
                    "lines": [
                        {
                            "account_id": repairs["id"],
                            "side": "debit",
                            "amount": 10_000,
                            "segments": [
                                { "segment_type_id": dept_type["id"], "segment_id": oak["id"] }
                            ]
                        },
                        { "account_id": cash["id"], "side": "credit", "amount": 10_000 }
                    ]
                })
            )
            .await
        ),
        "segment_wrong_type"
    );

    // Refuses foreign / unknown segment id.
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "journal.create",
                json!({
                    "entry_date": "2026-01-15",
                    "lines": [
                        {
                            "account_id": repairs["id"],
                            "side": "debit",
                            "amount": 10_000,
                            "segments": [
                                { "segment_type_id": prop_type["id"], "segment_id": foreign_seg["id"] }
                            ]
                        },
                        { "account_id": cash["id"], "side": "credit", "amount": 10_000 }
                    ]
                })
            )
            .await
        ),
        "unknown_segment"
    );

    // Create draft with two different segment types on line 1 (ports Rails line_segment_spec.rb).
    let created = TestApp::ok(
        app.run(
            &owner,
            c1,
            "journal.create",
            json!({
                "entry_date": "2026-01-15",
                "memo": "Roof repair",
                "lines": [
                    {
                        "account_id": repairs["id"],
                        "side": "debit",
                        "amount": 25_000,
                        "segments": [
                            { "segment_type_id": dept_type["id"], "segment_id": ops["id"] },
                            { "segment_type_id": prop_type["id"], "segment_id": oak["id"] }
                        ]
                    },
                    { "account_id": cash["id"], "side": "credit", "amount": 25_000 }
                ]
            }),
        )
        .await,
    )["journal_entry"]
        .clone();

    // journal.get returns nested segments ordered by type position (Property then Department).
    let fetched =
        TestApp::ok(app.run(&owner, c1, "journal.get", json!({ "id": created["id"] })).await)["journal_entry"].clone();
    let line0_segs = fetched["lines"][0]["segments"].as_array().unwrap();
    assert_eq!(line0_segs.len(), 2);
    assert_eq!(line0_segs[0]["segment_type_id"], prop_type["id"]);
    assert_eq!(line0_segs[0]["segment_id"], oak["id"]);
    assert_eq!(line0_segs[0]["segment_type_name"], "Property");
    assert_eq!(line0_segs[0]["segment_name"], "721 Oak St");
    assert_eq!(line0_segs[1]["segment_type_id"], dept_type["id"]);
    assert_eq!(line0_segs[1]["segment_id"], ops["id"]);
    assert!(fetched["lines"][1]["segments"].as_array().unwrap().is_empty());

    // Updating with identical lines and segments (even in different order) is refused as no_change.
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "journal.update",
                json!({
                    "id": created["id"],
                    "lines": [
                        {
                            "account_id": repairs["id"],
                            "side": "debit",
                            "amount": 25_000,
                            "segments": [
                                { "segment_type_id": prop_type["id"], "segment_id": oak["id"] },
                                { "segment_type_id": dept_type["id"], "segment_id": ops["id"] }
                            ]
                        },
                        { "account_id": cash["id"], "side": "credit", "amount": 25_000 }
                    ]
                })
            )
            .await
        ),
        "no_change"
    );

    // Updating ONLY the segment on line 0 succeeds and advances edit_version.
    let v1 = fetched["edit_version"].as_str().unwrap().to_owned();
    let updated = TestApp::ok(
        app.run(
            &owner,
            c1,
            "journal.update",
            json!({
                "id": created["id"],
                "expected_edit_version": v1,
                "lines": [
                    {
                        "account_id": repairs["id"],
                        "side": "debit",
                        "amount": 25_000,
                        "segments": [
                            { "segment_type_id": prop_type["id"], "segment_id": elm["id"] }
                        ]
                    },
                    { "account_id": cash["id"], "side": "credit", "amount": 25_000 }
                ]
            }),
        )
        .await,
    )["journal_entry"]
        .clone();
    assert_ne!(updated["edit_version"].as_str().unwrap(), v1);
    let updated_segs = updated["lines"][0]["segments"].as_array().unwrap();
    assert_eq!(updated_segs.len(), 1);
    assert_eq!(updated_segs[0]["segment_id"], elm["id"]);

    // Direct SQL insert on line_segments of a draft bumps parent edit_revision,
    // and DB constraints reject duplicate type or wrong type.
    let line0_id = Uuid::parse_str(updated["lines"][0]["id"].as_str().unwrap()).unwrap();
    let prop_type_id = Uuid::parse_str(prop_type["id"].as_str().unwrap()).unwrap();
    let dept_type_id = Uuid::parse_str(dept_type["id"].as_str().unwrap()).unwrap();
    let oak_id = Uuid::parse_str(oak["id"].as_str().unwrap()).unwrap();
    let ops_id = Uuid::parse_str(ops["id"].as_str().unwrap()).unwrap();
    let v2 = updated["edit_version"].as_str().unwrap().to_owned();

    {
        let mut tx = app.store.begin(c1).await.unwrap();
        // Duplicate type per line rejected at DB level.
        let dup_err = sqlx::query(
            "INSERT INTO line_segments (id, company_id, journal_line_id, segment_type_id, segment_id, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, now(), now())",
        )
        .bind(visibooks_store::new_id())
        .bind(c1)
        .bind(line0_id)
        .bind(prop_type_id)
        .bind(oak_id)
        .execute(&mut *tx)
        .await
        .unwrap_err();
        assert!(
            dup_err.to_string().contains("line_segments_line_type_unique"),
            "{dup_err}"
        );
        tx.rollback().await.unwrap();

        let mut tx = app.store.begin(c1).await.unwrap();
        // Segment wrong type rejected at DB level.
        let fk_err = sqlx::query(
            "INSERT INTO line_segments (id, company_id, journal_line_id, segment_type_id, segment_id, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, now(), now())",
        )
        .bind(visibooks_store::new_id())
        .bind(c1)
        .bind(line0_id)
        .bind(dept_type_id)
        .bind(oak_id)
        .execute(&mut *tx)
        .await
        .unwrap_err();
        assert!(fk_err.to_string().contains("line_segments_segment_fk"), "{fk_err}");
        tx.rollback().await.unwrap();

        // Valid SQL insert bumps draft edit_revision.
        let mut tx = app.store.begin(c1).await.unwrap();
        sqlx::query(
            "INSERT INTO line_segments (id, company_id, journal_line_id, segment_type_id, segment_id, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, now(), now())",
        )
        .bind(visibooks_store::new_id())
        .bind(c1)
        .bind(line0_id)
        .bind(dept_type_id)
        .bind(ops_id)
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    let after_sql =
        TestApp::ok(app.run(&owner, c1, "journal.get", json!({ "id": created["id"] })).await)["journal_entry"].clone();
    assert_ne!(after_sql["edit_version"].as_str().unwrap(), v2);
    assert_eq!(after_sql["lines"][0]["segments"].as_array().unwrap().len(), 2);

    // journal.duplicate copies line segments onto the duplicated draft.
    let dup = TestApp::ok(
        app.run(&owner, c1, "journal.duplicate", json!({ "id": created["id"] }))
            .await,
    )["journal_entry"]
        .clone();
    assert_ne!(dup["id"], created["id"]);
    assert_eq!(dup["status"], "draft");
    let dup_segs = dup["lines"][0]["segments"].as_array().unwrap();
    assert_eq!(dup_segs.len(), 2);
    assert_eq!(dup_segs[0]["segment_id"], elm["id"]);
    assert_eq!(dup_segs[1]["segment_id"], ops["id"]);

    // Deleting a segment or segment type with line_segments is refused with conflict (ports Rails specs).
    assert_eq!(
        code(
            app.preview(&owner, c1, "segment.delete", json!({ "id": elm["id"] }))
                .await
        ),
        "conflict"
    );
    assert_eq!(
        code(
            app.preview(&owner, c1, "segment_type.delete", json!({ "id": prop_type["id"] }))
                .await
        ),
        "conflict"
    );

    // Deleting both draft entries cascades line_segments so segment and type can then be deleted.
    TestApp::ok(
        app.run(&owner, c1, "journal.delete", json!({ "id": created["id"] }))
            .await,
    );
    TestApp::ok(app.run(&owner, c1, "journal.delete", json!({ "id": dup["id"] })).await);
    TestApp::ok(
        app.confirm(&owner, c1, "segment.delete", json!({ "id": elm["id"] }))
            .await,
    );
    TestApp::ok(
        app.confirm(&owner, c1, "segment.delete", json!({ "id": oak["id"] }))
            .await,
    );
    TestApp::ok(
        app.confirm(&owner, c1, "segment_type.delete", json!({ "id": prop_type["id"] }))
            .await,
    );
}

#[tokio::test]
async fn journal_post_enforces_required_and_closed_segments_when_enabled() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2000-01-01").await;
    enable_segmentation(&app, &owner, c).await;

    let cash = create_account(&app, &owner, c, json!({ "name": "Cash", "account_type": "asset" })).await;
    let repairs = create_account(&app, &owner, c, json!({ "name": "Repairs", "account_type": "expense" })).await;
    let misc = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Misc Expense", "account_type": "expense" }),
    )
    .await;

    let prop = create_type(&app, &owner, c, json!({ "name": "Property", "code": "property" })).await;
    let job = create_type(&app, &owner, c, json!({ "name": "Job", "code": "job" })).await;

    let oak_active = create_segment(
        &app,
        &owner,
        c,
        json!({ "segment_type_id": prop["id"], "name": "721 Oak St", "code": "oak", "status": "active" }),
    )
    .await;
    let elm_complete = create_segment(
        &app,
        &owner,
        c,
        json!({ "segment_type_id": prop["id"], "name": "500 Elm Ave", "code": "elm", "status": "complete" }),
    )
    .await;
    let closed_job = create_segment(
        &app,
        &owner,
        c,
        json!({ "segment_type_id": job["id"], "name": "Job 99", "code": "J-99", "status": "closed" }),
    )
    .await;

    // Require Property on Repairs.
    TestApp::ok(
        app.run(
            &owner,
            c,
            "segment_requirement.set",
            json!({ "account_id": repairs["id"], "segment_type_ids": [prop["id"]] }),
        )
        .await,
    );

    // 1. Draft missing required segment on line 2 -> refused with missing_required_segment naming line, account, type.
    let missing_draft = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create",
            json!({
                "entry_date": "2026-01-15",
                "lines": [
                    { "account_id": cash["id"], "side": "credit", "amount": 5_000 },
                    { "account_id": repairs["id"], "side": "debit", "amount": 5_000 }
                ]
            }),
        )
        .await,
    )["journal_entry"]
        .clone();

    let err = app
        .run(&owner, c, "journal.post", json!({ "id": missing_draft["id"] }))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "missing_required_segment");
    let msg = err.to_string();
    assert!(msg.contains("line 2"), "{msg}");
    assert!(msg.contains("Repairs"), "{msg}");
    assert!(msg.contains("Property"), "{msg}");

    // 2. Draft using a closed segment (even on an account with no requirements) -> refused with closed_segment.
    let closed_draft = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create",
            json!({
                "entry_date": "2026-01-15",
                "lines": [
                    {
                        "account_id": misc["id"],
                        "side": "debit",
                        "amount": 3_000,
                        "segments": [{ "segment_type_id": job["id"], "segment_id": closed_job["id"] }]
                    },
                    { "account_id": cash["id"], "side": "credit", "amount": 3_000 }
                ]
            }),
        )
        .await,
    )["journal_entry"]
        .clone();

    let err = app
        .run(&owner, c, "journal.post", json!({ "id": closed_draft["id"] }))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "closed_segment");
    let msg = err.to_string();
    assert!(msg.contains("line 1"), "{msg}");
    assert!(msg.contains("Misc Expense"), "{msg}");
    assert!(msg.contains("Job"), "{msg}");
    assert!(msg.contains("Job 99"), "{msg}");

    // 3. Adding required active/complete segment lets it post cleanly.
    let valid_draft = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create",
            json!({
                "entry_date": "2026-01-16",
                "lines": [
                    {
                        "account_id": repairs["id"],
                        "side": "debit",
                        "amount": 8_000,
                        "segments": [{ "segment_type_id": prop["id"], "segment_id": elm_complete["id"] }]
                    },
                    {
                        "account_id": cash["id"],
                        "side": "credit",
                        "amount": 8_000,
                        "segments": [{ "segment_type_id": prop["id"], "segment_id": oak_active["id"] }]
                    }
                ]
            }),
        )
        .await,
    )["journal_entry"]
        .clone();
    let posted = TestApp::ok(
        app.run(&owner, c, "journal.post", json!({ "id": valid_draft["id"] }))
            .await,
    )["journal_entry"]
        .clone();
    assert_eq!(posted["status"], "posted");

    // Duplicating a posted entry copies its line segments onto the new draft.
    let dup_from_posted = TestApp::ok(
        app.run(&owner, c, "journal.duplicate", json!({ "id": posted["id"] }))
            .await,
    )["journal_entry"]
        .clone();
    assert_eq!(dup_from_posted["status"], "draft");
    assert_eq!(
        dup_from_posted["lines"][0]["segments"][0]["segment_id"],
        elm_complete["id"]
    );
    assert_eq!(
        dup_from_posted["lines"][1]["segments"][0]["segment_id"],
        oak_active["id"]
    );

    // 4. When segmentation_enabled is turned off, both missing-required and closed-segment drafts post freely.
    TestApp::ok(
        app.run(&owner, c, "settings.update", json!({ "segmentation_enabled": false }))
            .await,
    );
    TestApp::ok(
        app.run(&owner, c, "journal.post", json!({ "id": missing_draft["id"] }))
            .await,
    );
    TestApp::ok(
        app.run(&owner, c, "journal.post", json!({ "id": closed_draft["id"] }))
            .await,
    );
}

#[tokio::test]
async fn line_segment_batch_assign_posted_and_draft_with_audit_events_and_permissions() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let accountant = app.person("Accountant").await;
    let viewer = app.person("Viewer").await;
    let c1 = app.company(&owner).await;
    app.open_books(&owner, c1, "2000-01-01").await;
    let c2 = app.company(&owner).await;
    enable_segmentation(&app, &owner, c1).await;
    enable_segmentation(&app, &owner, c2).await;
    app.grant(c1, &accountant, Role::Accountant).await;
    app.grant(c1, &viewer, Role::Viewer).await;

    let cash1 = create_account(&app, &owner, c1, json!({ "name": "Cash", "account_type": "asset" })).await;
    let exp1 = create_account(
        &app,
        &owner,
        c1,
        json!({ "name": "Repairs", "account_type": "expense" }),
    )
    .await;
    let cash2 = create_account(&app, &owner, c2, json!({ "name": "Cash 2", "account_type": "asset" })).await;
    let exp2 = create_account(&app, &owner, c2, json!({ "name": "Exp 2", "account_type": "expense" })).await;

    let prop = create_type(&app, &owner, c1, json!({ "name": "Property", "code": "property" })).await;
    let dept = create_type(&app, &owner, c1, json!({ "name": "Department", "code": "department" })).await;
    let oak = create_segment(
        &app,
        &owner,
        c1,
        json!({ "segment_type_id": prop["id"], "name": "721 Oak St", "code": "oak" }),
    )
    .await;
    let elm = create_segment(
        &app,
        &owner,
        c1,
        json!({ "segment_type_id": prop["id"], "name": "500 Elm Ave", "code": "elm" }),
    )
    .await;
    let ops = create_segment(
        &app,
        &owner,
        c1,
        json!({ "segment_type_id": dept["id"], "name": "Ops", "code": "ops" }),
    )
    .await;

    let posted = TestApp::ok(
        app.run(
            &owner,
            c1,
            "journal.create",
            json!({
                "entry_date": "2026-01-10",
                "lines": [
                    { "account_id": exp1["id"], "side": "debit", "amount": 10_000 },
                    { "account_id": cash1["id"], "side": "credit", "amount": 10_000 }
                ]
            }),
        )
        .await,
    )["journal_entry"]
        .clone();
    TestApp::ok(app.run(&owner, c1, "journal.post", json!({ "id": posted["id"] })).await);

    let draft = TestApp::ok(
        app.run(
            &owner,
            c1,
            "journal.create",
            json!({
                "entry_date": "2026-01-12",
                "lines": [
                    { "account_id": exp1["id"], "side": "debit", "amount": 5_000 },
                    { "account_id": cash1["id"], "side": "credit", "amount": 5_000 }
                ]
            }),
        )
        .await,
    )["journal_entry"]
        .clone();

    let foreign_entry = TestApp::ok(
        app.run(
            &owner,
            c2,
            "journal.create",
            json!({
                "entry_date": "2026-01-12",
                "lines": [
                    { "account_id": exp2["id"], "side": "debit", "amount": 1_000 },
                    { "account_id": cash2["id"], "side": "credit", "amount": 1_000 }
                ]
            }),
        )
        .await,
    )["journal_entry"]
        .clone();

    let posted_line0 = posted["lines"][0]["id"].clone();
    let posted_line1 = posted["lines"][1]["id"].clone();
    let draft_line0 = draft["lines"][0]["id"].clone();
    let foreign_line0 = foreign_entry["lines"][0]["id"].clone();

    // Permissions: Viewer refused; Agent refused person_only.
    let (agent, _) = app
        .agent(c1, &owner, &[Permission::Read, Permission::Prepare, Permission::Post])
        .await;
    for (actor, expected) in [(&viewer, "forbidden"), (&agent, "person_only")] {
        assert_eq!(
            code(
                app.run(
                    actor,
                    c1,
                    "line_segment.batch_assign",
                    json!({
                        "segment_type_id": prop["id"],
                        "segment_id": oak["id"],
                        "journal_line_ids": [&posted_line0]
                    })
                )
                .await
            ),
            expected
        );
    }

    // Validation refusals: empty list, wrong segment type, cross-company journal line.
    assert_eq!(
        code(
            app.run(
                &accountant,
                c1,
                "line_segment.batch_assign",
                json!({
                    "segment_type_id": prop["id"],
                    "segment_id": oak["id"],
                    "journal_line_ids": []
                })
            )
            .await
        ),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(
                &accountant,
                c1,
                "line_segment.batch_assign",
                json!({
                    "segment_type_id": prop["id"],
                    "segment_id": ops["id"],
                    "journal_line_ids": [&posted_line0]
                })
            )
            .await
        ),
        "segment_wrong_type"
    );
    assert_eq!(
        code(
            app.run(
                &accountant,
                c1,
                "line_segment.batch_assign",
                json!({
                    "segment_type_id": prop["id"],
                    "segment_id": oak["id"],
                    "journal_line_ids": [&posted_line0, &foreign_line0]
                })
            )
            .await
        ),
        "journal_lines_not_found"
    );

    // Accountant batch-assigns oak to 1 posted line + 1 draft line.
    let res1 = TestApp::ok(
        app.run(
            &accountant,
            c1,
            "line_segment.batch_assign",
            json!({
                "segment_type_id": prop["id"],
                "segment_id": oak["id"],
                "journal_line_ids": [&posted_line0, &draft_line0]
            }),
        )
        .await,
    );
    assert_eq!(res1["created"], 2);
    assert_eq!(res1["updated"], 0);
    assert_eq!(res1["total"], 2);
    assert_eq!(res1["event_ids"].as_array().unwrap().len(), 1);

    // Repeating exact same assignment is refused as no_change.
    assert_eq!(
        code(
            app.run(
                &accountant,
                c1,
                "line_segment.batch_assign",
                json!({
                    "segment_type_id": prop["id"],
                    "segment_id": oak["id"],
                    "journal_line_ids": [&posted_line0, &draft_line0]
                })
            )
            .await
        ),
        "no_change"
    );

    // Reassigning posted_line0 to elm AND assigning posted_line1 to elm creates 1, updates 1.
    let res2 = TestApp::ok(
        app.run(
            &accountant,
            c1,
            "line_segment.batch_assign",
            json!({
                "segment_type_id": prop["id"],
                "segment_id": elm["id"],
                "journal_line_ids": [&posted_line0, &posted_line1]
            }),
        )
        .await,
    );
    assert_eq!(res2["created"], 1);
    assert_eq!(res2["updated"], 1);
    assert_eq!(res2["total"], 2);

    // Posted entry remains posted with untouched amounts and new segment assignments.
    let fetched_posted =
        TestApp::ok(app.run(&owner, c1, "journal.get", json!({ "id": posted["id"] })).await)["journal_entry"].clone();
    assert_eq!(fetched_posted["status"], "posted");
    assert_eq!(fetched_posted["lines"][0]["segments"][0]["segment_id"], elm["id"]);
    assert_eq!(fetched_posted["lines"][1]["segments"][0]["segment_id"], elm["id"]);

    // Audit event was logged with posted_line_count.
    let events = TestApp::ok(
        app.run(
            &owner,
            c1,
            "event.list",
            json!({ "kind": "line_segment.batch_assigned" }),
        )
        .await,
    )["events"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["payload"]["created"], 1);
    assert_eq!(events[0]["payload"]["updated"], 1);
    assert_eq!(events[0]["payload"]["posted_line_count"], 2);
    assert_eq!(events[1]["payload"]["created"], 2);
    assert_eq!(events[1]["payload"]["posted_line_count"], 1);
}

#[tokio::test]
async fn report_missing_segments_and_unassigned_lines() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let viewer = app.person("Viewer").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2000-01-01").await;
    app.grant(c, &viewer, Role::Viewer).await;
    app.set_now(Utc.with_ymd_and_hms(2026, 2, 20, 12, 0, 0).unwrap());

    // 1. report.missing_segments returns unified empty shape when segmentation is off.
    let off_report = TestApp::ok(app.run(&viewer, c, "report.missing_segments", empty()).await);
    assert_eq!(off_report["segmentation_enabled"], false);
    assert_eq!(off_report["gaps"], json!([]));
    assert_eq!(off_report["total_missing"], 0);

    enable_segmentation(&app, &owner, c).await;

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Cash", "number": "1000", "account_type": "asset" }),
    )
    .await;
    let repairs = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Repairs", "number": "5100", "account_type": "expense" }),
    )
    .await;
    let rent = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Rent", "number": "5200", "account_type": "expense" }),
    )
    .await;

    let prop = create_type(&app, &owner, c, json!({ "name": "Property", "code": "property" })).await;
    let dept = create_type(&app, &owner, c, json!({ "name": "Department", "code": "department" })).await;
    let oak = create_segment(
        &app,
        &owner,
        c,
        json!({ "segment_type_id": prop["id"], "name": "721 Oak St", "code": "oak" }),
    )
    .await;
    let ops = create_segment(
        &app,
        &owner,
        c,
        json!({ "segment_type_id": dept["id"], "name": "Ops", "code": "ops" }),
    )
    .await;

    // Create 6 unassigned draft entries on Repairs across Feb 1..6, plus 1 assigned entry on Feb 7.
    let mut repair_line_ids = Vec::new();
    for day in 1..=6u32 {
        let e = TestApp::ok(
            app.run(
                &owner,
                c,
                "journal.create",
                json!({
                    "entry_date": format!("2026-02-{day:02}"),
                    "memo": format!("Repair {day}"),
                    "lines": [
                        { "account_id": repairs["id"], "side": "debit", "amount": 1_000 * i64::from(day) },
                        { "account_id": cash["id"], "side": "credit", "amount": 1_000 * i64::from(day) }
                    ]
                }),
            )
            .await,
        )["journal_entry"]
            .clone();
        repair_line_ids.push(e["lines"][0]["id"].clone());
        // Post days 1..=3 so we have a mix of posted and draft entries.
        if day <= 3 {
            TestApp::ok(app.run(&owner, c, "journal.post", json!({ "id": e["id"] })).await);
        }
    }

    // One assigned posted entry on Repairs (Feb 7) — should NOT count as missing or unassigned for Property.
    let assigned_entry = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create",
            json!({
                "entry_date": "2026-02-07",
                "memo": "Assigned repair",
                "lines": [
                    {
                        "account_id": repairs["id"],
                        "side": "debit",
                        "amount": 9_000,
                        "segments": [{ "segment_type_id": prop["id"], "segment_id": oak["id"] }]
                    },
                    {
                        "account_id": cash["id"],
                        "side": "credit",
                        "amount": 9_000,
                        "segments": [{ "segment_type_id": prop["id"], "segment_id": oak["id"] }]
                    }
                ]
            }),
        )
        .await,
    )["journal_entry"]
        .clone();
    TestApp::ok(
        app.run(&owner, c, "journal.post", json!({ "id": assigned_entry["id"] }))
            .await,
    );

    // One unassigned entry on Rent (only assigned Department, missing Property), plus 1 outside range (Jan 15).
    let rent_feb = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create",
            json!({
                "entry_date": "2026-02-10",
                "memo": "Feb rent",
                "lines": [
                    {
                        "account_id": rent["id"],
                        "side": "debit",
                        "amount": 20_000,
                        "segments": [{ "segment_type_id": dept["id"], "segment_id": ops["id"] }]
                    },
                    { "account_id": cash["id"], "side": "credit", "amount": 20_000 }
                ]
            }),
        )
        .await,
    )["journal_entry"]
        .clone();
    TestApp::ok(
        app.run(&owner, c, "journal.post", json!({ "id": rent_feb["id"] }))
            .await,
    );

    let rent_jan = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create",
            json!({
                "entry_date": "2026-01-15",
                "memo": "Jan rent",
                "lines": [
                    { "account_id": rent["id"], "side": "debit", "amount": 20_000 },
                    { "account_id": cash["id"], "side": "credit", "amount": 20_000 }
                ]
            }),
        )
        .await,
    )["journal_entry"]
        .clone();
    TestApp::ok(
        app.run(&owner, c, "journal.post", json!({ "id": rent_jan["id"] }))
            .await,
    );

    // Now set requirements AFTER creating historical entries (so posted entries exist without required segments).
    TestApp::ok(
        app.run(
            &owner,
            c,
            "segment_requirement.set",
            json!({ "account_id": repairs["id"], "segment_type_ids": [prop["id"]] }),
        )
        .await,
    );
    TestApp::ok(
        app.run(
            &owner,
            c,
            "segment_requirement.set",
            json!({ "account_id": rent["id"], "segment_type_ids": [prop["id"]] }),
        )
        .await,
    );

    // 2. report.missing_segments: sorted by missing_count DESC, includes draft+posted, caps sample_lines at 5 newest.
    let missing = TestApp::ok(app.run(&viewer, c, "report.missing_segments", empty()).await);
    assert_eq!(missing["segmentation_enabled"], true);
    assert_eq!(missing["total_missing"], 8); // 6 on Repairs + 2 on Rent
    let gaps = missing["gaps"].as_array().unwrap();
    assert_eq!(gaps.len(), 2);
    assert_eq!(gaps[0]["account_name"], "Repairs");
    assert_eq!(gaps[0]["segment_type_name"], "Property");
    assert_eq!(gaps[0]["missing_count"], 6);
    let repair_samples = gaps[0]["sample_lines"].as_array().unwrap();
    assert_eq!(repair_samples.len(), 5);
    let sample_dates: Vec<&str> = repair_samples
        .iter()
        .map(|s| s["entry_date"].as_str().unwrap())
        .collect();
    assert_eq!(
        sample_dates,
        vec!["2026-02-06", "2026-02-05", "2026-02-04", "2026-02-03", "2026-02-02"]
    );
    assert_eq!(repair_samples[0]["status"], "draft");
    assert_eq!(repair_samples[3]["status"], "posted");

    assert_eq!(gaps[1]["account_name"], "Rent");
    assert_eq!(gaps[1]["missing_count"], 2);
    assert_eq!(gaps[1]["sample_lines"].as_array().unwrap().len(), 2);

    // 3. Also insert a posted reversing entry in Feb via SQL to verify unassigned_lines excludes reversing entries.
    {
        let mut tx = app.store.begin(c).await.unwrap();
        let period_id: Uuid = sqlx::query_scalar("SELECT id FROM periods WHERE start_date = '2026-02-01'")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        let rev_entry_id = visibooks_store::new_id();
        let cash_uuid = Uuid::parse_str(cash["id"].as_str().unwrap()).unwrap();
        sqlx::query(
            "INSERT INTO journal_entries (id, company_id, period_id, entry_date, memo, status, entry_type, source, kind, posted_at, edit_revision, created_at, updated_at)
             VALUES ($1, $2, $3, '2026-02-11', 'Reversal', 'draft', 'reversing', 'manual', 'normal', NULL, 0, now(), now())",
        )
        .bind(rev_entry_id)
        .bind(c)
        .bind(period_id)
        .execute(&mut *tx)
        .await
        .unwrap();
        for (acct, side) in [(cash_uuid, "debit"), (cash_uuid, "credit")] {
            sqlx::query(
                "INSERT INTO journal_lines (id, company_id, journal_entry_id, account_id, side, amount_cents, position, created_at, updated_at)
                 VALUES ($1, $2, $3, $4, $5, 1000, 1, now(), now())",
            )
            .bind(visibooks_store::new_id())
            .bind(c)
            .bind(rev_entry_id)
            .bind(acct)
            .bind(side)
            .execute(&mut *tx)
            .await
            .unwrap();
        }
        sqlx::query("UPDATE journal_entries SET status = 'posted', posted_at = now() WHERE id = $1")
            .bind(rev_entry_id)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }

    // 4. report.unassigned_lines: defaults to current month (Feb 1..Feb 20), excludes drafts, reversing, Jan, and assigned lines.
    let unassigned = TestApp::ok(
        app.run(
            &viewer,
            c,
            "report.unassigned_lines",
            json!({ "segment_type_id": prop["id"] }),
        )
        .await,
    );
    assert_eq!(unassigned["from"], "2026-02-01");
    assert_eq!(unassigned["to"], "2026-02-20");
    assert_eq!(unassigned["segment_type"]["name"], "Property");
    // Posted non-reversing unassigned lines in Feb:
    // - Repair 1, 2, 3 (each has 2 lines -> 6 lines)
    // - Feb rent (2 lines; line 0 has Department only, NOT Property -> 2 lines)
    // Total = 8 lines. Drafts (Repair 4,5,6), Assigned repair (Feb 7), Jan rent, and Reversal (Feb 11) are excluded!
    assert_eq!(unassigned["total_count"], 8);
    assert_eq!(unassigned["lines"].as_array().unwrap().len(), 8);
    assert_eq!(unassigned["lines"][0]["entry_date"], "2026-02-10");
    assert_eq!(unassigned["lines"][0]["memo"], "Feb rent");

    // Date range validation and unknown segment type.
    assert_eq!(
        code(
            app.run(
                &viewer,
                c,
                "report.unassigned_lines",
                json!({ "segment_type_id": prop["id"], "from": "2026-02-15", "to": "2026-02-01" })
            )
            .await
        ),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(
                &viewer,
                c,
                "report.unassigned_lines",
                json!({ "segment_type_id": Uuid::new_v4() })
            )
            .await
        ),
        "not_found"
    );

    // 5. Batch-assigning all 6 Repair lines clears the Repairs gap completely!
    TestApp::ok(
        app.run(
            &owner,
            c,
            "line_segment.batch_assign",
            json!({
                "segment_type_id": prop["id"],
                "segment_id": oak["id"],
                "journal_line_ids": repair_line_ids
            }),
        )
        .await,
    );
    let missing_after = TestApp::ok(app.run(&viewer, c, "report.missing_segments", empty()).await);
    assert_eq!(missing_after["total_missing"], 2);
    assert_eq!(missing_after["gaps"].as_array().unwrap().len(), 1);
    assert_eq!(missing_after["gaps"][0]["account_name"], "Rent");

    // 6. Verify 200-line limit with accurate total_count on report.unassigned_lines.
    // Create one posted entry in March 2026 with 204 debit lines + 1 credit line = 205 lines.
    let mut many_lines: Vec<Value> = (0..204)
        .map(|i| json!({ "account_id": cash["id"], "side": "debit", "amount": 100, "position": i + 1 }))
        .collect();
    many_lines.push(json!({ "account_id": cash["id"], "side": "credit", "amount": 20_400, "position": 205 }));
    let big_entry = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create",
            json!({
                "entry_date": "2026-03-10",
                "memo": "Big batch",
                "lines": many_lines
            }),
        )
        .await,
    )["journal_entry"]
        .clone();
    TestApp::ok(
        app.run(&owner, c, "journal.post", json!({ "id": big_entry["id"] }))
            .await,
    );

    let big_unassigned = TestApp::ok(
        app.run(
            &viewer,
            c,
            "report.unassigned_lines",
            json!({
                "segment_type_id": prop["id"],
                "from": "2026-03-01",
                "to": "2026-03-31"
            }),
        )
        .await,
    );
    assert_eq!(big_unassigned["total_count"], 205);
    assert_eq!(big_unassigned["lines"].as_array().unwrap().len(), 200);
}

#[tokio::test]
async fn reversal_copies_line_segments_by_position() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2000-01-01").await;
    enable_segmentation(&app, &owner, c).await;
    let cash = create_account(&app, &owner, c, json!({ "name": "Cash", "account_type": "asset" })).await;
    let repairs = create_account(&app, &owner, c, json!({ "name": "Repairs", "account_type": "expense" })).await;
    let prop_type = create_type(&app, &owner, c, json!({ "name": "Property", "code": "property" })).await;
    let oak = create_segment(
        &app,
        &owner,
        c,
        json!({ "segment_type_id": prop_type["id"], "name": "Unit A", "code": "unit_a" }),
    )
    .await;

    let entry = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create",
            json!({
                "entry_date": "2026-01-15",
                "memo": "Repair",
                "lines": [
                    { "account_id": repairs["id"], "side": "debit", "amount": 5000,
                      "segments": [{ "segment_type_id": prop_type["id"], "segment_id": oak["id"] }] },
                    { "account_id": cash["id"], "side": "credit", "amount": 5000 }
                ]
            }),
        )
        .await,
    )["journal_entry"]
        .clone();
    TestApp::ok(app.run(&owner, c, "journal.post", json!({ "id": entry["id"] })).await);

    let reversed = TestApp::ok(
        app.confirm(&owner, c, "journal.reverse", json!({ "id": entry["id"] }))
            .await,
    );
    let rev_lines = reversed["reversal"]["lines"].as_array().unwrap();
    let rev_repairs = rev_lines.iter().find(|l| l["account_id"] == repairs["id"]).unwrap();
    assert_eq!(rev_repairs["side"], "credit");
    let segs = rev_repairs["segments"].as_array().unwrap();
    assert_eq!(segs.len(), 1);
    assert_eq!(segs[0]["segment_id"], oak["id"]);
    let rev_cash = rev_lines.iter().find(|l| l["account_id"] == cash["id"]).unwrap();
    assert!(rev_cash["segments"].as_array().unwrap().is_empty());
}

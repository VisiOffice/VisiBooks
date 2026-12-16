mod common;

use chrono::{TimeZone, Utc};
use common::{TestApp, code, empty};
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::permissions::{Permission, Role};
use visibooks_domain::service::{InvoiceLineOverrides, ResolvedInvoiceLineDefaults, resolve_invoice_line_defaults};
use visibooks_server::Actor;
use visibooks_store::services::{self, NewService, WriteError};

fn id_of(val: &Value, key: &str) -> Uuid {
    val[key]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("missing {key}.id in {val}"))
        .parse()
        .unwrap()
}

async fn create_account(app: &TestApp, actor: &Actor, company: Uuid, input: Value) -> Uuid {
    let res = TestApp::ok(app.run(actor, company, "account.create", input).await);
    id_of(&res, "account")
}

async fn create_service(app: &TestApp, actor: &Actor, company: Uuid, input: Value) -> Value {
    TestApp::ok(app.run(actor, company, "service.create", input).await)["service"].clone()
}

#[tokio::test]
async fn create_validation_and_revenue_account_enforcement() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Alice").await;
    let c = app.company(&owner).await;

    let rev_acct = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Service Revenue", "account_type": "revenue" }),
    )
    .await;
    let exp_acct = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Supplies", "account_type": "expense" }),
    )
    .await;
    let asset_acct = create_account(&app, &owner, c, json!({ "name": "Cash", "account_type": "asset" })).await;

    // Missing or blank name refused.
    assert_eq!(
        code(app.run(&owner, c, "service.create", json!({})).await),
        "invalid_input"
    );
    assert_eq!(
        code(app.run(&owner, c, "service.create", json!({ "name": "   " })).await),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(&owner, c, "service.create", json!({ "name": "a".repeat(201) }))
                .await
        ),
        "invalid_input"
    );

    // Negative unit price refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "service.create",
                json!({ "name": "Discount", "default_unit_price_cents": -1 }),
            )
            .await
        ),
        "invalid_input"
    );

    // Unknown field refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "service.create",
                json!({ "name": "Consulting", "archived": true }),
            )
            .await
        ),
        "invalid_input"
    );

    // Unknown revenue_account_id refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "service.create",
                json!({ "name": "Bad Acct", "revenue_account_id": Uuid::new_v4() }),
            )
            .await
        ),
        "account_not_found"
    );

    // Non-revenue accounts refused.
    for non_rev in [exp_acct, asset_acct] {
        assert_eq!(
            code(
                app.run(
                    &owner,
                    c,
                    "service.create",
                    json!({ "name": "Wrong Type", "revenue_account_id": non_rev }),
                )
                .await
            ),
            "not_revenue_account"
        );
    }

    // DB trigger also enforces revenue account even when calling store directly.
    {
        let mut tx = app.store.begin(c).await.unwrap();
        let err = services::create(
            &mut tx,
            c,
            NewService {
                name: "Direct Non-Revenue",
                description: None,
                default_unit_price_cents: None,
                revenue_account_id: Some(exp_acct),
                default_tax_rate_id: None,
                source: None,
                external_id: None,
            },
            Utc::now(),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, WriteError::NotRevenueAccount), "unexpected error: {err}");
    }

    // Zero price and valid revenue account succeed.
    let free = create_service(
        &app,
        &owner,
        c,
        json!({
            "name": "Initial Consultation",
            "default_unit_price_cents": 0,
            "revenue_account_id": rev_acct,
        }),
    )
    .await;
    assert_eq!(free["default_unit_price_cents"], 0);
    assert_eq!(free["revenue_account_id"], rev_acct.to_string());
}

#[tokio::test]
async fn crud_normalization_patch_semantics_events_and_account_delete() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Alice").await;
    let c = app.company(&owner).await;

    let rev1 = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Consulting Revenue", "account_type": "revenue" }),
    )
    .await;
    let rev2 = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Retainer Revenue", "account_type": "revenue" }),
    )
    .await;
    let exp = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Office Expense", "account_type": "expense" }),
    )
    .await;
    let rate = |name: &str, kind: &str| json!({ "name": name, "rate_millipercent": 8875, "kind": kind });
    let tax_rate_id: Uuid =
        TestApp::ok(app.run(&owner, c, "tax_rate.create", rate("Sales Tax", "sales")).await)["tax_rate"]["id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
    let purchase_rate_id =
        TestApp::ok(app.run(&owner, c, "tax_rate.create", rate("Use Tax", "purchase")).await)["tax_rate"]["id"].clone();
    let archived_rate_id =
        TestApp::ok(app.run(&owner, c, "tax_rate.create", rate("Old Rate", "both")).await)["tax_rate"]["id"].clone();
    TestApp::ok(
        app.run(&owner, c, "tax_rate.archive", json!({ "id": archived_rate_id }))
            .await,
    );

    // A default tax rate must exist in this company, apply to sales, and be active.
    for (bad, code) in [
        (json!(Uuid::now_v7()), "tax_rate_not_found"),
        (purchase_rate_id, "tax_rate_not_for_sales"),
        (archived_rate_id, "tax_rate_archived"),
    ] {
        let res = app
            .run(
                &owner,
                c,
                "service.create",
                json!({ "name": "Bad Tax Service", "default_tax_rate_id": bad }),
            )
            .await;
        assert_eq!(common::code(res), code);
    }

    // Preview rolls back cleanly without persisting.
    let previewed = TestApp::ok(
        app.preview(
            &owner,
            c,
            "service.create",
            json!({ "name": "Preview Service", "default_unit_price_cents": 5000 }),
        )
        .await,
    );
    assert_eq!(previewed["preview"], true);
    assert_eq!(previewed["service"]["name"], "Preview Service");
    let listed_empty = TestApp::ok(app.run(&owner, c, "service.list", empty()).await);
    assert_eq!(listed_empty["services"].as_array().unwrap().len(), 0);

    // Create with surrounding whitespace.
    let created = create_service(
        &app,
        &owner,
        c,
        json!({
            "name": "  Monthly Bookkeeping  ",
            "description": "  Full-service monthly close  ",
            "default_unit_price_cents": 75000,
            "revenue_account_id": rev1,
            "default_tax_rate_id": tax_rate_id,
            "source": "  jobber ",
            "external_id": "  svc-100 ",
        }),
    )
    .await;

    let sid: Uuid = created["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(created["name"], "Monthly Bookkeeping");
    assert_eq!(created["description"], "Full-service monthly close");
    assert_eq!(created["default_unit_price_cents"], 75000);
    assert_eq!(created["revenue_account_id"], rev1.to_string());
    assert_eq!(created["default_tax_rate_id"], tax_rate_id.to_string());
    assert_eq!(created["source"], "jobber");
    assert_eq!(created["external_id"], "svc-100");
    assert!(created["archived_at"].is_null());

    // Fetch via service.get and verify line_defaults bridge helper.
    let fetched = TestApp::ok(app.run(&owner, c, "service.get", json!({ "id": sid })).await);
    assert_eq!(fetched["service"], created);
    assert_eq!(
        code(app.run(&owner, c, "service.get", json!({ "id": Uuid::new_v4() })).await),
        "not_found"
    );

    {
        let mut tx = app.store.begin(c).await.unwrap();
        let stored = services::get_by_id(&mut tx, sid).await.unwrap().unwrap();
        let resolved = resolve_invoice_line_defaults(InvoiceLineOverrides::default(), Some(&stored.line_defaults()));
        assert_eq!(
            resolved,
            ResolvedInvoiceLineDefaults {
                unit_price: Some(Cents(75_000)),
                revenue_account_id: Some(rev1),
                tax_rate_id: Some(tax_rate_id),
            }
        );
    }

    // Update: patch semantics preserve omitted fields, clear explicit nulls and blanks.
    let updated = TestApp::ok(
        app.run(
            &owner,
            c,
            "service.update",
            json!({
                "id": sid,
                "description": "   ",
                "default_unit_price_cents": 85000,
                "revenue_account_id": rev2,
                "default_tax_rate_id": null,
            }),
        )
        .await,
    )["service"]
        .clone();
    assert_eq!(updated["name"], "Monthly Bookkeeping");
    assert!(updated["description"].is_null());
    assert_eq!(updated["default_unit_price_cents"], 85000);
    assert_eq!(updated["revenue_account_id"], rev2.to_string());
    assert!(updated["default_tax_rate_id"].is_null());
    assert_eq!(updated["source"], "jobber");
    assert_eq!(updated["external_id"], "svc-100");

    // Updating revenue_account_id to non-revenue or negative price is refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "service.update",
                json!({ "id": sid, "revenue_account_id": exp }),
            )
            .await
        ),
        "not_revenue_account"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "service.update",
                json!({ "id": sid, "default_unit_price_cents": -5 }),
            )
            .await
        ),
        "invalid_input"
    );

    // No-op update returns no_change.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "service.update",
                json!({ "id": sid, "name": "Monthly Bookkeeping" }),
            )
            .await
        ),
        "no_change"
    );

    // Events emitted for created and updated.
    let events = TestApp::ok(app.run(&owner, c, "event.list", json!({ "limit": 50 })).await);
    let kinds: Vec<&str> = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["kind"].as_str())
        .collect();
    assert!(kinds.contains(&"service.created"));
    assert!(kinds.contains(&"service.updated"));

    // Deleting the revenue account clears revenue_account_id via ON DELETE SET NULL.
    TestApp::ok(app.confirm(&owner, c, "account.delete", json!({ "id": rev2 })).await);
    let after_del = TestApp::ok(app.run(&owner, c, "service.get", json!({ "id": sid })).await);
    assert!(after_del["service"]["revenue_account_id"].is_null());
}

#[tokio::test]
async fn name_uniqueness_is_case_insensitive_and_company_scoped() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Alice").await;
    let c1 = app.company(&owner).await;
    let c2 = app.company(&owner).await;

    let lawn = create_service(&app, &owner, c1, json!({ "name": "Lawn Care" })).await;
    let lawn_id: Uuid = lawn["id"].as_str().unwrap().parse().unwrap();

    // Exact and case-insensitive duplicates in same company refused.
    assert_eq!(
        code(
            app.run(&owner, c1, "service.create", json!({ "name": "Lawn Care" }))
                .await
        ),
        "duplicate_service_name"
    );
    assert_eq!(
        code(
            app.run(&owner, c1, "service.create", json!({ "name": "  lawn care  " }))
                .await
        ),
        "duplicate_service_name"
    );

    // Another service cannot be renamed to collide case-insensitively.
    let snow = create_service(&app, &owner, c1, json!({ "name": "Snow Removal" })).await;
    let snow_id: Uuid = snow["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "service.update",
                json!({ "id": snow_id, "name": "LAWN CARE" }),
            )
            .await
        ),
        "duplicate_service_name"
    );

    // Recasing a service's own name succeeds.
    let recased = TestApp::ok(
        app.run(
            &owner,
            c1,
            "service.update",
            json!({ "id": lawn_id, "name": "lawn care" }),
        )
        .await,
    );
    assert_eq!(recased["service"]["name"], "lawn care");

    // Archiving retains name reservation so unarchiving never collides.
    TestApp::ok(app.run(&owner, c1, "service.archive", json!({ "id": lawn_id })).await);
    assert_eq!(
        code(
            app.run(&owner, c1, "service.create", json!({ "name": "Lawn Care" }))
                .await
        ),
        "duplicate_service_name"
    );

    // Another company can freely use the same name.
    let other_co = create_service(&app, &owner, c2, json!({ "name": "Lawn Care" })).await;
    assert_eq!(other_co["name"], "Lawn Care");
}

#[tokio::test]
async fn external_id_uniqueness_is_scoped_by_company_and_source_and_blanks_are_null() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Alice").await;
    let c1 = app.company(&owner).await;
    let c2 = app.company(&owner).await;

    create_service(
        &app,
        &owner,
        c1,
        json!({ "name": "Svc A", "source": "jobber", "external_id": "ext-1" }),
    )
    .await;

    // Same (source, external_id) in same company -> refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "service.create",
                json!({ "name": "Svc B", "source": "jobber", "external_id": "ext-1" }),
            )
            .await
        ),
        "duplicate_external_id"
    );

    // Different source with same external_id -> allowed.
    create_service(
        &app,
        &owner,
        c1,
        json!({ "name": "Svc C", "source": "stripe", "external_id": "ext-1" }),
    )
    .await;

    // NULL source with same external_id twice -> refused on second.
    create_service(&app, &owner, c1, json!({ "name": "Svc D", "external_id": "nosrc-1" })).await;
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "service.create",
                json!({ "name": "Svc E", "external_id": "nosrc-1" }),
            )
            .await
        ),
        "duplicate_external_id"
    );

    // Blank external_ids normalize to NULL and do not collide.
    let b1 = create_service(
        &app,
        &owner,
        c1,
        json!({ "name": "Blank 1", "source": "  ", "external_id": "   " }),
    )
    .await;
    let b2 = create_service(&app, &owner, c1, json!({ "name": "Blank 2", "external_id": "" })).await;
    assert!(b1["source"].is_null());
    assert!(b1["external_id"].is_null());
    assert!(b2["external_id"].is_null());

    // Another company can reuse the exact same (source, external_id).
    create_service(
        &app,
        &owner,
        c2,
        json!({ "name": "Svc A", "source": "jobber", "external_id": "ext-1" }),
    )
    .await;
}

#[tokio::test]
async fn list_filters_active_include_archived_query_and_archive_lifecycle() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Alice").await;
    let c = app.company(&owner).await;

    let t1 = Utc.with_ymd_and_hms(2026, 5, 10, 14, 30, 0).unwrap();
    app.set_now(t1);

    let beta = create_service(&app, &owner, c, json!({ "name": "beta Advisory" })).await;
    let alpha = create_service(&app, &owner, c, json!({ "name": "Alpha Design" })).await;
    let pct = create_service(&app, &owner, c, json!({ "name": "100% Audit_Check" })).await;

    let alpha_id: Uuid = alpha["id"].as_str().unwrap().parse().unwrap();

    // Default list: sorted case-insensitively by name.
    let all_active = TestApp::ok(app.run(&owner, c, "service.list", empty()).await);
    let names: Vec<&str> = all_active["services"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["100% Audit_Check", "Alpha Design", "beta Advisory"]);

    // Query filters case-insensitively on name and escapes % and _.
    let q_advis = TestApp::ok(app.run(&owner, c, "service.list", json!({ "query": "ADVIS" })).await);
    assert_eq!(q_advis["services"].as_array().unwrap().len(), 1);
    assert_eq!(q_advis["services"][0]["id"], beta["id"]);

    let q_pct = TestApp::ok(app.run(&owner, c, "service.list", json!({ "query": "100%" })).await);
    assert_eq!(q_pct["services"].as_array().unwrap().len(), 1);
    assert_eq!(q_pct["services"][0]["id"], pct["id"]);

    let q_under = TestApp::ok(app.run(&owner, c, "service.list", json!({ "query": "Audit_C" })).await);
    assert_eq!(q_under["services"].as_array().unwrap().len(), 1);
    assert_eq!(q_under["services"][0]["id"], pct["id"]);

    // Archive Alpha using cx.now; hidden from default list, visible with include_archived.
    let t2 = Utc.with_ymd_and_hms(2026, 5, 11, 9, 0, 0).unwrap();
    app.set_now(t2);
    let archived = TestApp::ok(app.run(&owner, c, "service.archive", json!({ "id": alpha_id })).await);
    assert_eq!(archived["service"]["archived_at"], json!(t2));

    // Archiving again is no_change.
    assert_eq!(
        code(app.run(&owner, c, "service.archive", json!({ "id": alpha_id })).await),
        "no_change"
    );

    let active_only = TestApp::ok(app.run(&owner, c, "service.list", empty()).await);
    assert_eq!(active_only["services"].as_array().unwrap().len(), 2);

    let with_archived = TestApp::ok(
        app.run(&owner, c, "service.list", json!({ "include_archived": true }))
            .await,
    );
    assert_eq!(with_archived["services"].as_array().unwrap().len(), 3);

    // Unarchive restores to active list; unarchiving again is no_change.
    let restored = TestApp::ok(app.run(&owner, c, "service.unarchive", json!({ "id": alpha_id })).await);
    assert!(restored["service"]["archived_at"].is_null());
    assert_eq!(
        code(app.run(&owner, c, "service.unarchive", json!({ "id": alpha_id })).await),
        "no_change"
    );

    let after_restore = TestApp::ok(app.run(&owner, c, "service.list", empty()).await);
    assert_eq!(after_restore["services"].as_array().unwrap().len(), 3);

    // Verify archive + unarchive events were emitted.
    let events = TestApp::ok(app.run(&owner, c, "event.list", json!({ "limit": 50 })).await);
    let kinds: Vec<&str> = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["kind"].as_str())
        .collect();
    assert!(kinds.contains(&"service.archived"));
    assert!(kinds.contains(&"service.unarchived"));
}

#[tokio::test]
async fn permissions_rls_isolation_and_no_delete_command() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let viewer = app.person("Viewer").await;
    let accountant = app.person("Accountant").await;
    let stranger = app.person("Stranger").await;

    let c1 = app.company(&owner).await;
    let c2 = app.company(&owner).await;
    app.grant(c1, &viewer, Role::Viewer).await;
    app.grant(c1, &accountant, Role::Accountant).await;

    let svc = create_service(&app, &owner, c1, json!({ "name": "Advisory" })).await;
    let sid: Uuid = svc["id"].as_str().unwrap().parse().unwrap();

    // No service.delete command exists.
    assert_eq!(
        code(app.run(&owner, c1, "service.delete", json!({ "id": sid })).await),
        "unknown_command"
    );

    // Stranger gets not_found.
    assert_eq!(code(app.run(&stranger, c1, "service.list", empty()).await), "not_found");

    // Viewer can read, cannot write.
    TestApp::ok(app.run(&viewer, c1, "service.list", empty()).await);
    TestApp::ok(app.run(&viewer, c1, "service.get", json!({ "id": sid })).await);
    assert_eq!(
        code(app.run(&viewer, c1, "service.create", json!({ "name": "No" })).await),
        "forbidden"
    );
    assert_eq!(
        code(
            app.run(&viewer, c1, "service.update", json!({ "id": sid, "name": "No" }))
                .await
        ),
        "forbidden"
    );
    assert_eq!(
        code(app.run(&viewer, c1, "service.archive", json!({ "id": sid })).await),
        "forbidden"
    );

    // Accountant has Prepare and can create/update/archive/unarchive.
    let acct_svc = create_service(&app, &accountant, c1, json!({ "name": "Accountant Service" })).await;
    let acct_id: Uuid = acct_svc["id"].as_str().unwrap().parse().unwrap();
    TestApp::ok(
        app.run(&accountant, c1, "service.archive", json!({ "id": acct_id }))
            .await,
    );
    TestApp::ok(
        app.run(&accountant, c1, "service.unarchive", json!({ "id": acct_id }))
            .await,
    );

    // Agent with Read only can read, cannot write.
    let (read_agent, _) = app.agent(c1, &owner, &[Permission::Read]).await;
    TestApp::ok(app.run(&read_agent, c1, "service.list", empty()).await);
    assert_eq!(
        code(
            app.run(&read_agent, c1, "service.create", json!({ "name": "Nope" }))
                .await
        ),
        "mutation_not_authorized"
    );

    // Agent with Read + Prepare can create, update, archive, unarchive.
    let (prep_agent, _) = app.agent(c1, &owner, &[Permission::Read, Permission::Prepare]).await;
    let ag_svc = create_service(&app, &prep_agent, c1, json!({ "name": "Agent Service" })).await;
    let ag_id: Uuid = ag_svc["id"].as_str().unwrap().parse().unwrap();
    TestApp::ok(
        app.run(
            &prep_agent,
            c1,
            "service.update",
            json!({ "id": ag_id, "description": "Prepared by agent" }),
        )
        .await,
    );
    TestApp::ok(
        app.run(&prep_agent, c1, "service.archive", json!({ "id": ag_id }))
            .await,
    );
    TestApp::ok(
        app.run(&prep_agent, c1, "service.unarchive", json!({ "id": ag_id }))
            .await,
    );

    // RLS isolation: c2 cannot see or touch c1's services.
    let c2_list = TestApp::ok(app.run(&owner, c2, "service.list", empty()).await);
    assert_eq!(c2_list["services"].as_array().unwrap().len(), 0);
    assert_eq!(
        code(app.run(&owner, c2, "service.get", json!({ "id": sid })).await),
        "not_found"
    );
    assert_eq!(
        code(
            app.run(&owner, c2, "service.update", json!({ "id": sid, "name": "Hijack" }))
                .await
        ),
        "not_found"
    );
    assert_eq!(
        code(app.run(&owner, c2, "service.archive", json!({ "id": sid })).await),
        "not_found"
    );
}

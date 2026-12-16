mod common;

use chrono::{TimeZone, Utc};
use common::{TestApp, code, empty};
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::permissions::{Permission, Role};
use visibooks_domain::tax_rate::{self, TaxAccountDestination, TaxSide};
use visibooks_server::Actor;
use visibooks_store::tax_rates;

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

async fn create_rate(app: &TestApp, actor: &Actor, company: Uuid, input: Value) -> Value {
    TestApp::ok(app.run(actor, company, "tax_rate.create", input).await)["tax_rate"].clone()
}

// Ported from spec/models/books/tax_rate_spec.rb and spec/requests/api/books/tax_rates_spec.rb.
#[tokio::test]
async fn create_defaults_sides_and_recoverable_rules() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Alice").await;
    let c = app.company(&owner).await;

    let liability = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "2200", "name": "Sales Tax Payable", "account_type": "liability", "sub_type": "tax_payable" }),
    )
    .await;
    let input_vat = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1350", "name": "Input VAT Receivable", "account_type": "asset", "sub_type": "other_asset" }),
    )
    .await;

    // Plain sales rate defaults to kind="sales", recoverable=false, is_default=false.
    let plain = create_rate(
        &app,
        &owner,
        c,
        json!({ "name": "  Sales Tax  ", "rate_millipercent": 8250 }),
    )
    .await;
    assert_eq!(plain["name"], "Sales Tax");
    assert_eq!(plain["rate_millipercent"], 8250);
    assert_eq!(plain["kind"], "sales");
    assert_eq!(plain["recoverable"], false);
    assert_eq!(plain["is_default"], false);
    assert!(plain["archived_at"].is_null());
    assert!(plain["collected_account_id"].is_null());
    assert!(plain["reclaimable_account_id"].is_null());

    // Zero rate and high rate (> 100_000 / 100%) are accepted; negative is refused.
    let zero = create_rate(&app, &owner, c, json!({ "name": "Exempt", "rate_millipercent": 0 })).await;
    assert_eq!(zero["rate_millipercent"], 0);
    let high = create_rate(
        &app,
        &owner,
        c,
        json!({ "name": "High Fee", "rate_millipercent": 100_010 }),
    )
    .await;
    assert_eq!(high["rate_millipercent"], 100_010);
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "tax_rate.create",
                json!({ "name": "Neg", "rate_millipercent": -1 })
            )
            .await
        ),
        "invalid_input"
    );

    // Blank name or invalid kind is refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "tax_rate.create",
                json!({ "name": "   ", "rate_millipercent": 5000 })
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
                "tax_rate.create",
                json!({ "name": "Bad Kind", "rate_millipercent": 5000, "kind": "vat" })
            )
            .await
        ),
        "invalid_input"
    );

    // Recoverable on a sales-only rate is refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "tax_rate.create",
                json!({
                    "name": "Nonsense",
                    "rate_millipercent": 20_000,
                    "kind": "sales",
                    "recoverable": true,
                    "reclaimable_account_id": input_vat,
                })
            )
            .await
        ),
        "recoverable_on_sales_only"
    );

    // Recoverable on purchase/both requires reclaimable_account_id.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "tax_rate.create",
                json!({
                    "name": "Missing Reclaimable",
                    "rate_millipercent": 20_000,
                    "kind": "purchase",
                    "recoverable": true,
                })
            )
            .await
        ),
        "reclaimable_account_required"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "tax_rate.create",
                json!({
                    "name": "Missing Reclaimable Both",
                    "rate_millipercent": 20_000,
                    "kind": "both",
                    "recoverable": true,
                })
            )
            .await
        ),
        "reclaimable_account_required"
    );

    // Recoverable purchase rate (VAT) succeeds with reclaimable_account_id.
    let vat_purchase = create_rate(
        &app,
        &owner,
        c,
        json!({
            "name": "VAT Purchases 20%",
            "rate_millipercent": 20_000,
            "kind": "purchase",
            "recoverable": true,
            "reclaimable_account_id": input_vat,
        }),
    )
    .await;
    assert_eq!(vat_purchase["kind"], "purchase");
    assert_eq!(vat_purchase["recoverable"], true);
    assert_eq!(vat_purchase["reclaimable_account_id"], input_vat.to_string());

    // Non-recoverable purchase rate (US sales tax on a bill) succeeds without reclaimable_account_id.
    let us_purchase = create_rate(
        &app,
        &owner,
        c,
        json!({
            "name": "US Purchase Tax",
            "rate_millipercent": 8250,
            "kind": "purchase",
            "recoverable": false,
        }),
    )
    .await;
    assert_eq!(us_purchase["kind"], "purchase");
    assert_eq!(us_purchase["recoverable"], false);

    // Dual-sided recoverable rate with both collected and reclaimable accounts.
    let vat_both = create_rate(
        &app,
        &owner,
        c,
        json!({
            "name": "VAT Standard",
            "rate_millipercent": 20_000,
            "kind": "both",
            "recoverable": true,
            "collected_account_id": liability,
            "reclaimable_account_id": input_vat,
        }),
    )
    .await;
    assert_eq!(vat_both["kind"], "both");
    assert_eq!(vat_both["collected_account_id"], liability.to_string());
    assert_eq!(vat_both["reclaimable_account_id"], input_vat.to_string());

    // Store row -> domain posting account resolution helper check.
    let mut tx = app.store.begin(c).await.unwrap();
    let stored_both = tax_rates::get_by_id(&mut tx, vat_both["id"].as_str().unwrap().parse().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert!(stored_both.is_reclaimable());
    assert_eq!(
        tax_rate::sales_tax_account(stored_both.accounts()),
        Ok(TaxAccountDestination::Account(liability))
    );
    assert_eq!(
        tax_rate::purchase_tax_account(stored_both.accounts()),
        Ok(TaxAccountDestination::Account(input_vat))
    );
}

// Ported from spec/models/books/tax_rate_spec.rb ("account ownership") and tax_rates_spec.rb.
#[tokio::test]
async fn refuses_accounts_belonging_to_another_company() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Alice").await;
    let stranger = app.person("Bob").await;
    let company_a = app.company(&owner).await;
    let company_b = app.company(&stranger).await;

    let stranger_liability = create_account(
        &app,
        &stranger,
        company_b,
        json!({ "number": "2200", "name": "Other Tax Payable", "account_type": "liability", "sub_type": "tax_payable" }),
    )
    .await;
    let own_asset = create_account(
        &app,
        &owner,
        company_a,
        json!({ "number": "1350", "name": "Own Input Tax", "account_type": "asset", "sub_type": "other_asset" }),
    )
    .await;

    // Cross-company collected_account_id refused on create.
    assert_eq!(
        code(
            app.run(
                &owner,
                company_a,
                "tax_rate.create",
                json!({
                    "name": "Leaky Collected",
                    "rate_millipercent": 20_000,
                    "collected_account_id": stranger_liability,
                })
            )
            .await
        ),
        "account_not_found"
    );

    // Cross-company reclaimable_account_id refused on create.
    assert_eq!(
        code(
            app.run(
                &owner,
                company_a,
                "tax_rate.create",
                json!({
                    "name": "Leaky Reclaimable",
                    "rate_millipercent": 20_000,
                    "kind": "purchase",
                    "recoverable": true,
                    "reclaimable_account_id": stranger_liability,
                })
            )
            .await
        ),
        "account_not_found"
    );

    // Own account accepted; switching to stranger account on update is refused.
    let rate = create_rate(
        &app,
        &owner,
        company_a,
        json!({
            "name": "Own VAT",
            "rate_millipercent": 20_000,
            "kind": "purchase",
            "recoverable": true,
            "reclaimable_account_id": own_asset,
        }),
    )
    .await;
    let rate_id = rate["id"].as_str().unwrap();

    assert_eq!(
        code(
            app.run(
                &owner,
                company_a,
                "tax_rate.update",
                json!({ "id": rate_id, "reclaimable_account_id": stranger_liability })
            )
            .await
        ),
        "account_not_found"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                company_a,
                "tax_rate.update",
                json!({ "id": rate_id, "collected_account_id": stranger_liability })
            )
            .await
        ),
        "account_not_found"
    );
}

// Ported from spec/requests/api/books/tax_rates_spec.rb ("listing by side").
#[tokio::test]
async fn list_filters_by_side_and_archive_status() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Alice").await;
    let c = app.company(&owner).await;

    let sales = create_rate(
        &app,
        &owner,
        c,
        json!({ "name": "VAT Sales", "rate_millipercent": 20_000, "kind": "sales" }),
    )
    .await;
    create_rate(
        &app,
        &owner,
        c,
        json!({ "name": "VAT Purchases", "rate_millipercent": 20_000, "kind": "purchase" }),
    )
    .await;
    create_rate(
        &app,
        &owner,
        c,
        json!({ "name": "Reduced", "rate_millipercent": 5000, "kind": "both" }),
    )
    .await;

    let names = |res: Value| -> Vec<String> {
        res["tax_rates"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["name"].as_str().unwrap().to_owned())
            .collect()
    };

    // Default returns all active rates sorted alphabetically.
    assert_eq!(
        names(TestApp::ok(app.run(&owner, c, "tax_rate.list", empty()).await)),
        vec!["Reduced", "VAT Purchases", "VAT Sales"]
    );

    // side=sales returns sales and both.
    assert_eq!(
        names(TestApp::ok(
            app.run(&owner, c, "tax_rate.list", json!({ "side": "sales" })).await
        )),
        vec!["Reduced", "VAT Sales"]
    );

    // side=purchase returns purchase and both.
    assert_eq!(
        names(TestApp::ok(
            app.run(&owner, c, "tax_rate.list", json!({ "side": "purchase" })).await
        )),
        vec!["Reduced", "VAT Purchases"]
    );

    // Invalid side is refused.
    assert_eq!(
        code(app.run(&owner, c, "tax_rate.list", json!({ "side": "both" })).await),
        "invalid_input"
    );

    // Archiving hides from default list and from side-filtered list, visible when include_archived=true.
    let sales_id = sales["id"].as_str().unwrap();
    TestApp::ok(app.run(&owner, c, "tax_rate.archive", json!({ "id": sales_id })).await);

    assert_eq!(
        names(TestApp::ok(app.run(&owner, c, "tax_rate.list", empty()).await)),
        vec!["Reduced", "VAT Purchases"]
    );
    assert_eq!(
        names(TestApp::ok(
            app.run(&owner, c, "tax_rate.list", json!({ "side": "sales" })).await
        )),
        vec!["Reduced"]
    );
    assert_eq!(
        names(TestApp::ok(
            app.run(
                &owner,
                c,
                "tax_rate.list",
                json!({ "side": "sales", "include_archived": true })
            )
            .await
        )),
        vec!["Reduced", "VAT Sales"]
    );

    // Unarchiving brings it back to default lists.
    TestApp::ok(
        app.run(&owner, c, "tax_rate.unarchive", json!({ "id": sales_id }))
            .await,
    );
    assert_eq!(
        names(TestApp::ok(
            app.run(&owner, c, "tax_rate.list", json!({ "side": "sales" })).await
        )),
        vec!["Reduced", "VAT Sales"]
    );
}

#[tokio::test]
async fn default_uniqueness_per_side_with_both_and_archive_clearing() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Alice").await;
    let c = app.company(&owner).await;

    // One default for sales and one default for purchase can coexist.
    let def_sales = create_rate(
        &app,
        &owner,
        c,
        json!({ "name": "Sales Default", "rate_millipercent": 8250, "kind": "sales", "is_default": true }),
    )
    .await;
    let def_purchase = create_rate(
        &app,
        &owner,
        c,
        json!({ "name": "Purchase Default", "rate_millipercent": 7000, "kind": "purchase", "is_default": true }),
    )
    .await;

    // Second sales default is refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "tax_rate.create",
                json!({ "name": "Sales 2", "rate_millipercent": 9000, "kind": "sales", "is_default": true })
            )
            .await
        ),
        "default_already_set"
    );

    // Second purchase default is refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "tax_rate.create",
                json!({ "name": "Purchase 2", "rate_millipercent": 6000, "kind": "purchase", "is_default": true })
            )
            .await
        ),
        "default_already_set"
    );

    // A default with kind="both" collides because both sides are already claimed.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "tax_rate.create",
                json!({ "name": "Both Default", "rate_millipercent": 5000, "kind": "both", "is_default": true })
            )
            .await
        ),
        "default_already_set"
    );

    // Expanding def_sales from sales -> both collides with def_purchase.
    let def_sales_id = def_sales["id"].as_str().unwrap();
    let def_purchase_id = def_purchase["id"].as_str().unwrap();
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "tax_rate.update",
                json!({ "id": def_sales_id, "kind": "both" })
            )
            .await
        ),
        "default_already_set"
    );

    // Archiving a default clears is_default and frees its slot.
    let archived_sales = TestApp::ok(
        app.run(&owner, c, "tax_rate.archive", json!({ "id": def_sales_id }))
            .await,
    );
    assert_eq!(archived_sales["tax_rate"]["is_default"], false);
    assert!(archived_sales["tax_rate"]["archived_at"].is_string());

    // Cannot set is_default=true while archived.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "tax_rate.update",
                json!({ "id": def_sales_id, "is_default": true })
            )
            .await
        ),
        "tax_rate_archived"
    );

    // Still cannot create a `both` default while def_purchase holds the purchase slot.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "tax_rate.create",
                json!({ "name": "Both Default", "rate_millipercent": 5000, "kind": "both", "is_default": true })
            )
            .await
        ),
        "default_already_set"
    );

    // Unset def_purchase -> now a `both` default succeeds and claims BOTH sides!
    TestApp::ok(
        app.run(
            &owner,
            c,
            "tax_rate.update",
            json!({ "id": def_purchase_id, "is_default": false }),
        )
        .await,
    );
    let def_both = create_rate(
        &app,
        &owner,
        c,
        json!({ "name": "Unified Default", "rate_millipercent": 10_000, "kind": "both", "is_default": true }),
    )
    .await;
    let def_both_uuid: Uuid = def_both["id"].as_str().unwrap().parse().unwrap();

    // Store helper finds the `both` default for both sides.
    {
        let mut tx = app.store.begin(c).await.unwrap();
        assert_eq!(
            tax_rates::get_default_for_side(&mut tx, TaxSide::Sales)
                .await
                .unwrap()
                .map(|r| r.id),
            Some(def_both_uuid)
        );
        assert_eq!(
            tax_rates::get_default_for_side(&mut tx, TaxSide::Purchase)
                .await
                .unwrap()
                .map(|r| r.id),
            Some(def_both_uuid)
        );
    }

    // While `both` is default, neither a sales default nor a purchase default can be set.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "tax_rate.create",
                json!({ "name": "Sales Competing", "rate_millipercent": 5000, "kind": "sales", "is_default": true })
            )
            .await
        ),
        "default_already_set"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "tax_rate.create",
                json!({ "name": "Purchase Competing", "rate_millipercent": 5000, "kind": "purchase", "is_default": true })
            )
            .await
        ),
        "default_already_set"
    );

    // Unarchiving def_sales leaves is_default=false (no collision).
    let unarchived = TestApp::ok(
        app.run(&owner, c, "tax_rate.unarchive", json!({ "id": def_sales_id }))
            .await,
    );
    assert_eq!(unarchived["tax_rate"]["is_default"], false);
    assert!(unarchived["tax_rate"]["archived_at"].is_null());
}

#[tokio::test]
async fn uniqueness_update_patches_events_preview_and_no_delete() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Alice").await;
    let c1 = app.company(&owner).await;
    let c2 = app.company(&owner).await;
    app.set_now(Utc.with_ymd_and_hms(2026, 10, 1, 9, 0, 0).unwrap());

    let collected = create_account(
        &app,
        &owner,
        c1,
        json!({ "number": "2200", "name": "Tax Payable", "account_type": "liability", "sub_type": "tax_payable" }),
    )
    .await;
    let reclaimable = create_account(
        &app,
        &owner,
        c1,
        json!({ "number": "1350", "name": "Input Tax", "account_type": "asset", "sub_type": "other_asset" }),
    )
    .await;

    // Preview returns state and rolls back without persisting.
    let preview = TestApp::ok(
        app.preview(
            &owner,
            c1,
            "tax_rate.create",
            json!({ "name": "Preview Only", "rate_millipercent": 5000 }),
        )
        .await,
    );
    assert_eq!(preview["preview"], true);
    assert_eq!(preview["tax_rate"]["name"], "Preview Only");
    assert!(
        TestApp::ok(app.run(&owner, c1, "tax_rate.list", empty()).await)["tax_rates"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    // Create + get.
    let created = create_rate(
        &app,
        &owner,
        c1,
        json!({
            "name": "Standard",
            "rate_millipercent": 8250,
            "collected_account_id": collected,
            "source": "xero",
            "external_id": "TAX001",
        }),
    )
    .await;
    let rate_id = created["id"].as_str().unwrap();

    let fetched = TestApp::ok(app.run(&owner, c1, "tax_rate.get", json!({ "id": rate_id })).await);
    assert_eq!(fetched["tax_rate"], created);

    // Duplicate (name, rate_millipercent) in same company is refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "tax_rate.create",
                json!({ "name": "Standard", "rate_millipercent": 8250 })
            )
            .await
        ),
        "duplicate_tax_rate"
    );

    // Same name with a DIFFERENT rate_millipercent is allowed.
    create_rate(
        &app,
        &owner,
        c1,
        json!({ "name": "Standard", "rate_millipercent": 9000 }),
    )
    .await;

    // Same (name, rate_millipercent) in another company is allowed.
    create_rate(
        &app,
        &owner,
        c2,
        json!({ "name": "Standard", "rate_millipercent": 8250 }),
    )
    .await;

    // External identity uniqueness: same (source, external_id) refused; different source allowed.
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "tax_rate.create",
                json!({ "name": "Dup Ext", "rate_millipercent": 1000, "source": "xero", "external_id": "TAX001" })
            )
            .await
        ),
        "duplicate_external_id"
    );
    create_rate(
        &app,
        &owner,
        c1,
        json!({ "name": "Other Source", "rate_millipercent": 1000, "source": "qbo", "external_id": "TAX001" }),
    )
    .await;

    // Update with no changes returns no_change.
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "tax_rate.update",
                json!({ "id": rate_id, "name": "Standard" })
            )
            .await
        ),
        "no_change"
    );

    // Update: transition to recoverable `both` + clear collected_account_id + clear external_id via null.
    let updated = TestApp::ok(
        app.run(
            &owner,
            c1,
            "tax_rate.update",
            json!({
                "id": rate_id,
                "name": "Standard VAT",
                "rate_millipercent": 20_000,
                "kind": "both",
                "recoverable": true,
                "collected_account_id": null,
                "reclaimable_account_id": reclaimable,
                "source": null,
                "external_id": null,
            }),
        )
        .await,
    );
    assert_eq!(updated["tax_rate"]["name"], "Standard VAT");
    assert_eq!(updated["tax_rate"]["rate_millipercent"], 20_000);
    assert_eq!(updated["tax_rate"]["kind"], "both");
    assert_eq!(updated["tax_rate"]["recoverable"], true);
    assert!(updated["tax_rate"]["collected_account_id"].is_null());
    assert_eq!(updated["tax_rate"]["reclaimable_account_id"], reclaimable.to_string());
    assert!(updated["tax_rate"]["source"].is_null());
    assert!(updated["tax_rate"]["external_id"].is_null());

    // Trying to clear reclaimable_account_id while recoverable=true is refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "tax_rate.update",
                json!({ "id": rate_id, "reclaimable_account_id": null })
            )
            .await
        ),
        "reclaimable_account_required"
    );

    // Trying to switch to kind="sales" while recoverable=true is refused.
    assert_eq!(
        code(
            app.run(&owner, c1, "tax_rate.update", json!({ "id": rate_id, "kind": "sales" }))
                .await
        ),
        "recoverable_on_sales_only"
    );

    // Repeat archive/unarchive return no_change.
    assert_eq!(
        code(
            app.run(&owner, c1, "tax_rate.unarchive", json!({ "id": rate_id }))
                .await
        ),
        "no_change"
    );
    TestApp::ok(app.run(&owner, c1, "tax_rate.archive", json!({ "id": rate_id })).await);
    assert_eq!(
        code(app.run(&owner, c1, "tax_rate.archive", json!({ "id": rate_id })).await),
        "no_change"
    );
    TestApp::ok(
        app.run(&owner, c1, "tax_rate.unarchive", json!({ "id": rate_id }))
            .await,
    );

    // No delete command exists.
    assert_eq!(
        code(app.run(&owner, c1, "tax_rate.delete", json!({ "id": rate_id })).await),
        "unknown_command"
    );

    // Verify event log captured created, updated, archived, unarchived.
    let events = TestApp::ok(app.run(&owner, c1, "event.list", empty()).await);
    let kinds: Vec<&str> = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["entity_id"].as_str() == Some(rate_id))
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert!(kinds.contains(&"tax_rate.created"));
    assert!(kinds.contains(&"tax_rate.updated"));
    assert!(kinds.contains(&"tax_rate.archived"));
    assert!(kinds.contains(&"tax_rate.unarchived"));
}

#[tokio::test]
async fn permissions_agents_and_rls_isolation() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Alice").await;
    let viewer = app.person("Viewer").await;
    let accountant = app.person("Accountant").await;
    let stranger = app.person("Stranger").await;

    let c1 = app.company(&owner).await;
    let c2 = app.company(&stranger).await;
    app.grant(c1, &viewer, Role::Viewer).await;
    app.grant(c1, &accountant, Role::Accountant).await;

    let (read_agent, _) = app.agent(c1, &owner, &[Permission::Read]).await;
    let (prepare_agent, _) = app.agent(c1, &owner, &[Permission::Read, Permission::Prepare]).await;

    // Viewer cannot create; Accountant can.
    assert_eq!(
        code(
            app.run(
                &viewer,
                c1,
                "tax_rate.create",
                json!({ "name": "No", "rate_millipercent": 5000 })
            )
            .await
        ),
        "forbidden"
    );
    let rate = create_rate(
        &app,
        &accountant,
        c1,
        json!({ "name": "State Tax", "rate_millipercent": 6500 }),
    )
    .await;
    let rate_id = rate["id"].as_str().unwrap();

    // Viewer can read (list & get), cannot update/archive.
    TestApp::ok(app.run(&viewer, c1, "tax_rate.list", empty()).await);
    TestApp::ok(app.run(&viewer, c1, "tax_rate.get", json!({ "id": rate_id })).await);
    assert_eq!(
        code(
            app.run(&viewer, c1, "tax_rate.update", json!({ "id": rate_id, "name": "Nope" }))
                .await
        ),
        "forbidden"
    );
    assert_eq!(
        code(app.run(&viewer, c1, "tax_rate.archive", json!({ "id": rate_id })).await),
        "forbidden"
    );

    // Read-only-scope agent can read, cannot write.
    TestApp::ok(app.run(&read_agent, c1, "tax_rate.list", empty()).await);
    TestApp::ok(app.run(&read_agent, c1, "tax_rate.get", json!({ "id": rate_id })).await);
    assert_eq!(
        code(
            app.run(
                &read_agent,
                c1,
                "tax_rate.create",
                json!({ "name": "Agent Denied", "rate_millipercent": 1000 })
            )
            .await
        ),
        "mutation_not_authorized"
    );

    // Agent with Prepare can create, update, archive, unarchive.
    let agent_rate = create_rate(
        &app,
        &prepare_agent,
        c1,
        json!({ "name": "Agent Rate", "rate_millipercent": 7250 }),
    )
    .await;
    let agent_rate_id = agent_rate["id"].as_str().unwrap();
    TestApp::ok(
        app.run(
            &prepare_agent,
            c1,
            "tax_rate.update",
            json!({ "id": agent_rate_id, "rate_millipercent": 7500 }),
        )
        .await,
    );
    TestApp::ok(
        app.run(&prepare_agent, c1, "tax_rate.archive", json!({ "id": agent_rate_id }))
            .await,
    );
    TestApp::ok(
        app.run(&prepare_agent, c1, "tax_rate.unarchive", json!({ "id": agent_rate_id }))
            .await,
    );

    // RLS isolation: Company 2 cannot see or mutate Company 1's tax rate.
    assert_eq!(
        code(app.run(&stranger, c2, "tax_rate.get", json!({ "id": rate_id })).await),
        "not_found"
    );
    assert_eq!(
        code(
            app.run(
                &stranger,
                c2,
                "tax_rate.update",
                json!({ "id": rate_id, "name": "Hacked" })
            )
            .await
        ),
        "not_found"
    );
    assert_eq!(
        code(
            app.run(&stranger, c2, "tax_rate.archive", json!({ "id": rate_id }))
                .await
        ),
        "not_found"
    );
    assert!(
        TestApp::ok(app.run(&stranger, c2, "tax_rate.list", empty()).await)["tax_rates"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

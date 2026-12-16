mod common;

use chrono::{TimeZone, Utc};
use common::{TestApp, code, empty};
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::permissions::{Permission, Role};
use visibooks_server::Actor;
use visibooks_store::contacts;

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

async fn create_contact(app: &TestApp, actor: &Actor, company: Uuid, input: Value) -> Value {
    TestApp::ok(app.run(actor, company, "contact.create", input).await)["contact"].clone()
}

#[tokio::test]
async fn create_requires_name_and_explicit_contact_type_with_no_default() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Alice").await;
    let c = app.company(&owner).await;

    // Omitting contact_type is refused (no silent default to customer).
    assert_eq!(
        code(
            app.run(&owner, c, "contact.create", json!({ "name": "Missing Type LLC" }),)
                .await
        ),
        "invalid_input"
    );

    // Omitting or blank name is refused.
    assert_eq!(
        code(
            app.run(&owner, c, "contact.create", json!({ "contact_type": "customer" }),)
                .await
        ),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "contact.create",
                json!({ "name": "   ", "contact_type": "customer" }),
            )
            .await
        ),
        "invalid_input"
    );

    // Invalid contact_type is refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "contact.create",
                json!({ "name": "Bad Type", "contact_type": "partner" }),
            )
            .await
        ),
        "invalid_input"
    );

    // Non-object billing_address is refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "contact.create",
                json!({
                    "name": "Bad Addr",
                    "contact_type": "customer",
                    "billing_address": ["123 Main St"],
                }),
            )
            .await
        ),
        "invalid_input"
    );

    // Unknown default_expense_account_id is refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "contact.create",
                json!({
                    "name": "Bad Account",
                    "contact_type": "vendor",
                    "default_expense_account_id": Uuid::new_v4(),
                }),
            )
            .await
        ),
        "account_not_found"
    );
}

#[tokio::test]
async fn crud_normalization_tax_id_masking_and_events() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Alice").await;
    let c = app.company(&owner).await;
    let exp_acct = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Office Supplies", "account_type": "expense" }),
    )
    .await;

    let created = create_contact(
        &app,
        &owner,
        c,
        json!({
            "name": "  Northwind Traders  ",
            "contact_type": "vendor",
            "email": "  ap@northwind.test ",
            "email_recipients": ["  billing@northwind.test ", "", "BILLING@northwind.test", "ops@northwind.test"],
            "phone": "  555-0100 ",
            "billing_address": { "line1": "100 Harbor Way", "city": "Portland" },
            "tax_id": "12-3456789",
            "is_1099_eligible": true,
            "default_expense_account_id": exp_acct,
            "source": "  jobber ",
            "external_id": "  ext-42 ",
        }),
    )
    .await;

    let cid: Uuid = created["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(created["name"], "Northwind Traders");
    assert_eq!(created["contact_type"], "vendor");
    assert_eq!(created["email"], "ap@northwind.test");
    assert_eq!(
        created["email_recipients"],
        json!(["billing@northwind.test", "ops@northwind.test"])
    );
    assert_eq!(created["phone"], "555-0100");
    assert_eq!(
        created["billing_address"],
        json!({ "line1": "100 Harbor Way", "city": "Portland" })
    );
    assert_eq!(created["tax_id"], "****6789");
    assert_eq!(created["is_1099_eligible"], true);
    assert_eq!(created["default_expense_account_id"], exp_acct.to_string());
    assert_eq!(created["source"], "jobber");
    assert_eq!(created["external_id"], "ext-42");
    assert!(created["archived_at"].is_null());

    // Raw tax_id is persisted in storage, masked in contact.get, and omitted from contact.list.
    {
        let mut tx = app.store.begin(c).await.unwrap();
        let stored = contacts::get_by_id(&mut tx, cid).await.unwrap().unwrap();
        assert_eq!(stored.tax_id.as_deref(), Some("12-3456789"));
    }

    let listed = TestApp::ok(app.run(&owner, c, "contact.list", empty()).await);
    let rows = listed["contacts"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].get("tax_id").is_none(), "contact.list must never return tax_id");

    let fetched = TestApp::ok(app.run(&owner, c, "contact.get", json!({ "id": cid })).await);
    assert_eq!(fetched["contact"]["tax_id"], "****6789");
    assert_eq!(fetched["summary"]["journal_entry_count"], 0);
    assert_eq!(fetched["summary"]["journal_line_count"], 0);
    assert_eq!(fetched["summary"]["total_debits"], 0);
    assert_eq!(fetched["summary"]["total_credits"], 0);
    assert_eq!(fetched["recent_lines"], json!([]));

    // Update: patch semantics, blank strings clear to null, no-op is no_change.
    let updated = TestApp::ok(
        app.run(
            &owner,
            c,
            "contact.update",
            json!({
                "id": cid,
                "name": "Northwind Supply",
                "contact_type": "both",
                "phone": "   ",
                "tax_id": "99-0001234",
                "billing_address": null,
            }),
        )
        .await,
    )["contact"]
        .clone();
    assert_eq!(updated["name"], "Northwind Supply");
    assert_eq!(updated["contact_type"], "both");
    assert_eq!(updated["email"], "ap@northwind.test");
    assert!(updated["phone"].is_null());
    assert_eq!(updated["billing_address"], json!({}));
    assert_eq!(updated["tax_id"], "****1234");

    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "contact.update",
                json!({ "id": cid, "name": "Northwind Supply" }),
            )
            .await
        ),
        "no_change"
    );

    // Events emitted for created + updated must NEVER contain raw tax_id.
    let events = TestApp::ok(app.run(&owner, c, "event.list", json!({ "limit": 50 })).await);
    let events_text = events.to_string();
    assert!(!events_text.contains("12-3456789"));
    assert!(!events_text.contains("99-0001234"));
    let kinds: Vec<&str> = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["kind"].as_str())
        .collect();
    assert!(kinds.contains(&"contact.created"));
    assert!(kinds.contains(&"contact.updated"));

    // Deleting the default_expense_account clears default_expense_account_id via ON DELETE SET NULL.
    TestApp::ok(
        app.confirm(&owner, c, "account.delete", json!({ "id": exp_acct }))
            .await,
    );
    let after_acct_del = TestApp::ok(app.run(&owner, c, "contact.get", json!({ "id": cid })).await);
    assert!(after_acct_del["contact"]["default_expense_account_id"].is_null());
}

#[tokio::test]
async fn external_id_uniqueness_is_scoped_by_company_and_source_and_blanks_are_null() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Alice").await;
    let c1 = app.company(&owner).await;
    let c2 = app.company(&owner).await;

    // Blank source / external_id normalize to NULL, so multiple blank rows succeed.
    let a = create_contact(
        &app,
        &owner,
        c1,
        json!({ "name": "Blank One", "contact_type": "customer", "source": "  ", "external_id": "" }),
    )
    .await;
    let b = create_contact(
        &app,
        &owner,
        c1,
        json!({ "name": "Blank Two", "contact_type": "customer", "source": "", "external_id": "   " }),
    )
    .await;
    assert!(a["source"].is_null());
    assert!(a["external_id"].is_null());
    assert!(b["source"].is_null());
    assert!(b["external_id"].is_null());

    // (c1, "jobber", "100") succeeds; duplicate in same company+source fails.
    create_contact(
        &app,
        &owner,
        c1,
        json!({ "name": "Jobber 100", "contact_type": "customer", "source": "jobber", "external_id": "100" }),
    )
    .await;
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "contact.create",
                json!({ "name": "Jobber Dup", "contact_type": "customer", "source": "jobber", "external_id": "100" }),
            )
            .await
        ),
        "duplicate_external_id"
    );

    // Same external_id under a DIFFERENT source in c1 succeeds (fixes Rails DB index bug).
    create_contact(
        &app,
        &owner,
        c1,
        json!({ "name": "Quarry 100", "contact_type": "vendor", "source": "quarry", "external_id": "100" }),
    )
    .await;

    // Same external_id with source = NULL succeeds once, then collides on duplicate NULL-source.
    create_contact(
        &app,
        &owner,
        c1,
        json!({ "name": "Legacy 100", "contact_type": "vendor", "external_id": "100" }),
    )
    .await;
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "contact.create",
                json!({ "name": "Legacy 100 Dup", "contact_type": "vendor", "external_id": "100" }),
            )
            .await
        ),
        "duplicate_external_id"
    );

    // Same (source, external_id) in another company succeeds.
    create_contact(
        &app,
        &owner,
        c2,
        json!({ "name": "Other Co Jobber 100", "contact_type": "customer", "source": "jobber", "external_id": "100" }),
    )
    .await;
}

#[tokio::test]
async fn list_filters_sorting_search_and_rls_isolation() {
    let Some(app) = TestApp::new().await else { return };
    let alice = app.person("Alice").await;
    let bob = app.person("Bob").await;
    let c1 = app.company(&alice).await;
    let c2 = app.company(&bob).await;

    let beta = create_contact(
        &app,
        &alice,
        c1,
        json!({ "name": "beta Builders", "contact_type": "vendor", "email": "pay@beta.test" }),
    )
    .await;
    let acme = create_contact(
        &app,
        &alice,
        c1,
        json!({ "name": "Acme Corp", "contact_type": "customer", "email": "ar@acme.test" }),
    )
    .await;
    let gamma = create_contact(
        &app,
        &alice,
        c1,
        json!({ "name": "Gamma 50% Discount", "contact_type": "both", "email": "hello@gamma.test" }),
    )
    .await;
    let archived = create_contact(
        &app,
        &alice,
        c1,
        json!({ "name": "Archived Vendor", "contact_type": "vendor", "email": "old@archived.test" }),
    )
    .await;
    let archived_id: Uuid = archived["id"].as_str().unwrap().parse().unwrap();
    TestApp::ok(
        app.run(&alice, c1, "contact.archive", json!({ "id": archived_id }))
            .await,
    );

    // Contact in Bob's company must never leak into Alice's company.
    let bob_contact = create_contact(
        &app,
        &bob,
        c2,
        json!({ "name": "Bob Secret", "contact_type": "customer" }),
    )
    .await;
    let bob_cid: Uuid = bob_contact["id"].as_str().unwrap().parse().unwrap();

    // Default list: active only, sorted case-insensitively by name.
    let all_active = TestApp::ok(app.run(&alice, c1, "contact.list", empty()).await);
    let names: Vec<&str> = all_active["contacts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["Acme Corp", "beta Builders", "Gamma 50% Discount"]);

    // include_archived = true brings back archived contact in alphabetical order.
    let with_archived = TestApp::ok(
        app.run(&alice, c1, "contact.list", json!({ "include_archived": true }))
            .await,
    );
    let names_with_arch: Vec<&str> = with_archived["contacts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names_with_arch,
        vec!["Acme Corp", "Archived Vendor", "beta Builders", "Gamma 50% Discount"]
    );

    // Filter by type.
    let vendors = TestApp::ok(app.run(&alice, c1, "contact.list", json!({ "type": "vendor" })).await);
    assert_eq!(vendors["contacts"].as_array().unwrap().len(), 1);
    assert_eq!(vendors["contacts"][0]["id"], beta["id"]);

    let both = TestApp::ok(app.run(&alice, c1, "contact.list", json!({ "type": "both" })).await);
    assert_eq!(both["contacts"].as_array().unwrap().len(), 1);
    assert_eq!(both["contacts"][0]["id"], gamma["id"]);

    // Search query matches name or email case-insensitively and escapes LIKE wildcards.
    let by_email = TestApp::ok(app.run(&alice, c1, "contact.list", json!({ "query": "AR@ACME" })).await);
    assert_eq!(by_email["contacts"].as_array().unwrap().len(), 1);
    assert_eq!(by_email["contacts"][0]["id"], acme["id"]);

    let by_percent = TestApp::ok(app.run(&alice, c1, "contact.list", json!({ "query": "50%" })).await);
    assert_eq!(by_percent["contacts"].as_array().unwrap().len(), 1);
    assert_eq!(by_percent["contacts"][0]["id"], gamma["id"]);

    // Cross-company RLS: Alice cannot get, update, archive, or delete Bob's contact.
    assert_eq!(
        code(app.run(&alice, c1, "contact.get", json!({ "id": bob_cid })).await),
        "not_found"
    );
    assert_eq!(
        code(
            app.run(
                &alice,
                c1,
                "contact.update",
                json!({ "id": bob_cid, "name": "Hijacked" }),
            )
            .await
        ),
        "not_found"
    );
    assert_eq!(
        code(app.run(&alice, c1, "contact.archive", json!({ "id": bob_cid })).await),
        "not_found"
    );
}

#[tokio::test]
async fn archive_unarchive_and_delete_in_use_rules() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 10, 15, 0, 0).unwrap());

    let owner = app.person("Alice").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;

    let cash = create_account(&app, &owner, c, json!({ "name": "Cash", "account_type": "asset" })).await;
    let exp = create_account(&app, &owner, c, json!({ "name": "Rent", "account_type": "expense" })).await;

    // Unused contact: archive -> repeat no_change -> unarchive -> repeat no_change -> delete (confirmed).
    let unused = create_contact(
        &app,
        &owner,
        c,
        json!({ "name": "Disposable Vendor", "contact_type": "vendor" }),
    )
    .await;
    let unused_id: Uuid = unused["id"].as_str().unwrap().parse().unwrap();

    let arch = TestApp::ok(app.run(&owner, c, "contact.archive", json!({ "id": unused_id })).await);
    assert_eq!(arch["contact"]["archived_at"], "2026-03-10T15:00:00Z");
    assert_eq!(
        code(app.run(&owner, c, "contact.archive", json!({ "id": unused_id })).await),
        "no_change"
    );

    let unarch = TestApp::ok(
        app.run(&owner, c, "contact.unarchive", json!({ "id": unused_id }))
            .await,
    );
    assert!(unarch["contact"]["archived_at"].is_null());
    assert_eq!(
        code(
            app.run(&owner, c, "contact.unarchive", json!({ "id": unused_id }))
                .await
        ),
        "no_change"
    );

    // contact.delete requires confirmation token.
    assert_eq!(
        code(app.run(&owner, c, "contact.delete", json!({ "id": unused_id })).await),
        "needs_confirmation"
    );
    let del = TestApp::ok(
        app.confirm(&owner, c, "contact.delete", json!({ "id": unused_id }))
            .await,
    );
    assert_eq!(del["deleted"], true);
    assert_eq!(
        code(app.run(&owner, c, "contact.get", json!({ "id": unused_id })).await),
        "not_found"
    );

    // 1. Referenced by journal_entries.contact_id -> contact_in_use.
    let je_contact = create_contact(
        &app,
        &owner,
        c,
        json!({ "name": "Entry Vendor", "contact_type": "vendor" }),
    )
    .await;
    let je_cid: Uuid = je_contact["id"].as_str().unwrap().parse().unwrap();
    TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create",
            json!({
                "entry_date": "2026-03-10",
                "contact_id": je_cid,
                "lines": [
                    { "account_id": exp, "side": "debit", "amount": 5_000 },
                    { "account_id": cash, "side": "credit", "amount": 5_000 },
                ],
            }),
        )
        .await,
    );
    assert_eq!(
        code(app.preview(&owner, c, "contact.delete", json!({ "id": je_cid })).await),
        "contact_in_use"
    );

    // 2. Referenced by journal_lines.contact_id -> contact_in_use.
    let jl_contact = create_contact(
        &app,
        &owner,
        c,
        json!({ "name": "Line Vendor", "contact_type": "vendor" }),
    )
    .await;
    let jl_cid: Uuid = jl_contact["id"].as_str().unwrap().parse().unwrap();
    TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create",
            json!({
                "entry_date": "2026-03-10",
                "lines": [
                    { "account_id": exp, "side": "debit", "amount": 3_000, "contact_id": jl_cid },
                    { "account_id": cash, "side": "credit", "amount": 3_000 },
                ],
            }),
        )
        .await,
    );
    assert_eq!(
        code(app.preview(&owner, c, "contact.delete", json!({ "id": jl_cid })).await),
        "contact_in_use"
    );

    // 3. Referenced by recurring_entry_lines.contact_id -> contact_in_use.
    let rec_contact = create_contact(
        &app,
        &owner,
        c,
        json!({ "name": "Recurring Landlord", "contact_type": "vendor" }),
    )
    .await;
    let rec_cid: Uuid = rec_contact["id"].as_str().unwrap().parse().unwrap();
    TestApp::ok(
        app.run(
            &owner,
            c,
            "recurring.create",
            json!({
                "name": "Monthly Rent",
                "frequency": "monthly",
                "posting_day": 1,
                "start_date": "2026-03-01",
                "lines": [
                    { "account_id": exp, "side": "debit", "amount": 100_000, "contact_id": rec_cid },
                    { "account_id": cash, "side": "credit", "amount": 100_000 },
                ],
            }),
        )
        .await,
    );
    assert_eq!(
        code(app.preview(&owner, c, "contact.delete", json!({ "id": rec_cid })).await),
        "contact_in_use"
    );

    // Events include archived, unarchived, deleted.
    let events = TestApp::ok(app.run(&owner, c, "event.list", json!({ "limit": 100 })).await);
    let kinds: Vec<&str> = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["kind"].as_str())
        .collect();
    assert!(kinds.contains(&"contact.archived"));
    assert!(kinds.contains(&"contact.unarchived"));
    assert!(kinds.contains(&"contact.deleted"));
}

#[tokio::test]
async fn journal_and_recurring_refuse_unknown_or_archived_contacts() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Alice").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;

    let cash = create_account(&app, &owner, c, json!({ "name": "Cash", "account_type": "asset" })).await;
    let exp = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Supplies", "account_type": "expense" }),
    )
    .await;

    let active = create_contact(
        &app,
        &owner,
        c,
        json!({ "name": "Active Supplier", "contact_type": "vendor" }),
    )
    .await;
    let active_id: Uuid = active["id"].as_str().unwrap().parse().unwrap();

    let archived = create_contact(
        &app,
        &owner,
        c,
        json!({ "name": "Former Supplier", "contact_type": "vendor" }),
    )
    .await;
    let archived_id: Uuid = archived["id"].as_str().unwrap().parse().unwrap();
    TestApp::ok(
        app.run(&owner, c, "contact.archive", json!({ "id": archived_id }))
            .await,
    );

    let unknown_id = Uuid::new_v4();

    // journal.create refuses unknown and archived entry-level contact_id.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "journal.create",
                json!({
                    "entry_date": "2026-01-15",
                    "contact_id": unknown_id,
                    "lines": [
                        { "account_id": exp, "side": "debit", "amount": 1_000 },
                        { "account_id": cash, "side": "credit", "amount": 1_000 },
                    ],
                }),
            )
            .await
        ),
        "contact_not_found"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "journal.create",
                json!({
                    "entry_date": "2026-01-15",
                    "contact_id": archived_id,
                    "lines": [
                        { "account_id": exp, "side": "debit", "amount": 1_000 },
                        { "account_id": cash, "side": "credit", "amount": 1_000 },
                    ],
                }),
            )
            .await
        ),
        "contact_archived"
    );

    // journal.create refuses unknown and archived line-level contact_id.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "journal.create",
                json!({
                    "entry_date": "2026-01-15",
                    "lines": [
                        { "account_id": exp, "side": "debit", "amount": 1_000, "contact_id": unknown_id },
                        { "account_id": cash, "side": "credit", "amount": 1_000 },
                    ],
                }),
            )
            .await
        ),
        "contact_not_found"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "journal.create",
                json!({
                    "entry_date": "2026-01-15",
                    "lines": [
                        { "account_id": exp, "side": "debit", "amount": 1_000, "contact_id": archived_id },
                        { "account_id": cash, "side": "credit", "amount": 1_000 },
                    ],
                }),
            )
            .await
        ),
        "contact_archived"
    );

    // Create a valid draft, then test journal.update and journal.set_contact refusals.
    let draft = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create",
            json!({
                "entry_date": "2026-01-15",
                "contact_id": active_id,
                "lines": [
                    { "account_id": exp, "side": "debit", "amount": 1_000, "contact_id": active_id },
                    { "account_id": cash, "side": "credit", "amount": 1_000 },
                ],
            }),
        )
        .await,
    );
    let je_id = id_of(&draft, "journal_entry");

    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "journal.update",
                json!({
                    "id": je_id,
                    "lines": [
                        { "account_id": exp, "side": "debit", "amount": 1_000, "contact_id": unknown_id },
                        { "account_id": cash, "side": "credit", "amount": 1_000 },
                    ],
                }),
            )
            .await
        ),
        "contact_not_found"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "journal.update",
                json!({
                    "id": je_id,
                    "lines": [
                        { "account_id": exp, "side": "debit", "amount": 1_000, "contact_id": archived_id },
                        { "account_id": cash, "side": "credit", "amount": 1_000 },
                    ],
                }),
            )
            .await
        ),
        "contact_archived"
    );

    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "journal.set_contact",
                json!({ "id": je_id, "contact_id": unknown_id }),
            )
            .await
        ),
        "contact_not_found"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "journal.set_contact",
                json!({ "id": je_id, "contact_id": archived_id }),
            )
            .await
        ),
        "contact_archived"
    );

    // recurring.create refuses unknown and archived contact_id.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "recurring.create",
                json!({
                    "name": "Bad Recurring",
                    "frequency": "monthly",
                    "start_date": "2026-01-01",
                    "lines": [
                        { "account_id": exp, "side": "debit", "amount": 1_000, "contact_id": archived_id },
                        { "account_id": cash, "side": "credit", "amount": 1_000 },
                    ],
                }),
            )
            .await
        ),
        "contact_archived"
    );

    // Post the entry, then archive its contact: clearing contact via set_contact(null)
    // and reversing the entry must both still succeed.
    TestApp::ok(app.run(&owner, c, "journal.post", json!({ "id": je_id })).await);
    TestApp::ok(app.run(&owner, c, "contact.archive", json!({ "id": active_id })).await);

    let rev = TestApp::ok(app.confirm(&owner, c, "journal.reverse", json!({ "id": je_id })).await);
    assert_eq!(rev["reversal"]["status"], "posted");

    let cleared = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.set_contact",
            json!({ "id": je_id, "contact_id": null }),
        )
        .await,
    );
    assert!(cleared["journal_entry"]["contact_id"].is_null());
}

#[tokio::test]
async fn contact_get_summarizes_posted_and_reversed_lines_by_side() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Alice").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;

    let cash = create_account(&app, &owner, c, json!({ "name": "Cash", "account_type": "asset" })).await;
    let exp = create_account(&app, &owner, c, json!({ "name": "Hosting", "account_type": "expense" })).await;
    let rev = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Consulting", "account_type": "revenue" }),
    )
    .await;

    let contact = create_contact(
        &app,
        &owner,
        c,
        json!({ "name": "Dual Partner", "contact_type": "both" }),
    )
    .await;
    let cid: Uuid = contact["id"].as_str().unwrap().parse().unwrap();

    // Draft entry tagged to contact: MUST NOT appear in posted summary.
    TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create",
            json!({
                "entry_date": "2026-01-10",
                "contact_id": cid,
                "lines": [
                    { "account_id": exp, "side": "debit", "amount": 99_900 },
                    { "account_id": cash, "side": "credit", "amount": 99_900 },
                ],
            }),
        )
        .await,
    );

    // Posted entry tagged at entry level ($120 debit exp, $120 credit cash -> 2 lines).
    let e1 = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                c,
                "journal.create",
                json!({
                    "entry_date": "2026-01-12",
                    "memo": "Hosting bill",
                    "contact_id": cid,
                    "lines": [
                        { "account_id": exp, "side": "debit", "amount": 12_000 },
                        { "account_id": cash, "side": "credit", "amount": 12_000 },
                    ],
                }),
            )
            .await,
        ),
        "journal_entry",
    );
    TestApp::ok(app.run(&owner, c, "journal.post", json!({ "id": e1 })).await);

    // Posted entry tagged ONLY on one line ($50 credit revenue -> 1 line attributed to contact).
    let e2 = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                c,
                "journal.create",
                json!({
                    "entry_date": "2026-01-14",
                    "memo": "Mixed receipt",
                    "lines": [
                        { "account_id": cash, "side": "debit", "amount": 5_000 },
                        { "account_id": rev, "side": "credit", "amount": 5_000, "contact_id": cid },
                    ],
                }),
            )
            .await,
        ),
        "journal_entry",
    );
    TestApp::ok(app.run(&owner, c, "journal.post", json!({ "id": e2 })).await);

    let detail = TestApp::ok(app.run(&owner, c, "contact.get", json!({ "id": cid })).await);
    assert_eq!(detail["summary"]["journal_entry_count"], 2);
    assert_eq!(detail["summary"]["journal_line_count"], 3);
    assert_eq!(detail["summary"]["total_debits"], 12_000);
    assert_eq!(detail["summary"]["total_credits"], 17_000);
    assert_eq!(detail["recent_lines"].as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn permissions_allow_agents_to_prepare_contacts_but_only_people_may_delete() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Alice").await;
    let viewer = app.person("Victor").await;
    let c = app.company(&owner).await;
    app.grant(c, &viewer, Role::Viewer).await;

    let (prep_agent, _) = app.agent(c, &owner, &[Permission::Read, Permission::Prepare]).await;
    let (read_agent, _) = app.agent(c, &owner, &[Permission::Read]).await;

    // Agent with Prepare can create, update, archive, unarchive, list, and get.
    let created = create_contact(
        &app,
        &prep_agent,
        c,
        json!({ "name": "Agent Created", "contact_type": "vendor" }),
    )
    .await;
    let cid: Uuid = created["id"].as_str().unwrap().parse().unwrap();

    TestApp::ok(
        app.run(
            &prep_agent,
            c,
            "contact.update",
            json!({ "id": cid, "phone": "555-1234" }),
        )
        .await,
    );
    TestApp::ok(app.run(&prep_agent, c, "contact.archive", json!({ "id": cid })).await);
    TestApp::ok(app.run(&prep_agent, c, "contact.unarchive", json!({ "id": cid })).await);
    TestApp::ok(app.run(&prep_agent, c, "contact.list", empty()).await);
    TestApp::ok(app.run(&prep_agent, c, "contact.get", json!({ "id": cid })).await);

    // Agent CANNOT delete (person_only).
    let del_err = code(
        app.confirm(&prep_agent, c, "contact.delete", json!({ "id": cid }))
            .await,
    );
    assert!(
        matches!(del_err, "person_only" | "mutation_not_authorized"),
        "expected person_only or mutation_not_authorized, got {del_err}"
    );

    // Read-only agent cannot create.
    assert_eq!(
        code(
            app.run(
                &read_agent,
                c,
                "contact.create",
                json!({ "name": "No Write", "contact_type": "customer" }),
            )
            .await
        ),
        "mutation_not_authorized"
    );

    // Viewer can list & get, cannot mutate.
    TestApp::ok(app.run(&viewer, c, "contact.list", empty()).await);
    TestApp::ok(app.run(&viewer, c, "contact.get", json!({ "id": cid })).await);
    assert_eq!(
        code(
            app.run(
                &viewer,
                c,
                "contact.create",
                json!({ "name": "Viewer Fail", "contact_type": "customer" }),
            )
            .await
        ),
        "forbidden"
    );
    assert_eq!(
        code(app.run(&viewer, c, "contact.archive", json!({ "id": cid })).await),
        "forbidden"
    );
    assert_eq!(
        code(app.preview(&viewer, c, "contact.delete", json!({ "id": cid })).await),
        "forbidden"
    );

    // Owner (person) can delete.
    let del = TestApp::ok(app.confirm(&owner, c, "contact.delete", json!({ "id": cid })).await);
    assert_eq!(del["deleted"], true);
}

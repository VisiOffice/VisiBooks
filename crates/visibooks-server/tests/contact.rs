mod common;

use std::collections::BTreeSet;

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
use visibooks_server::Actor;
use visibooks_store::contacts::{self, CONTACT_REFERENCES};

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
        json!({ "name": "Lakeside 100", "contact_type": "vendor", "source": "sync_erp", "external_id": "100" }),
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

// ── Issue #67: Contact merge and duplicate detection ─────────────────────────

async fn mcp(app: &TestApp, key: &str, body: Value) -> Value {
    let req = Request::post("/mcp")
        .header("authorization", format!("Bearer {key}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let res = visibooks_server::router(app.state.clone()).oneshot(req).await.unwrap();
    serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap()
}

fn parse_mcp_tool_error(res: &Value) -> Value {
    assert_eq!(res["result"]["isError"], true, "expected MCP tool error, got: {res}");
    let text = res["result"]["content"][0]["text"]
        .as_str()
        .expect("error content text");
    serde_json::from_str(text).expect("tool error JSON")
}

type ContactColumn = (String, String);

/// Checks a discovered set of `(table, column)` contact references against
/// `CONTACT_REFERENCES`, returning any unhandled or stale entries.
fn diff_contact_references(discovered: &BTreeSet<ContactColumn>) -> (Vec<ContactColumn>, Vec<ContactColumn>) {
    let declared: BTreeSet<ContactColumn> = CONTACT_REFERENCES
        .iter()
        .map(|r| (r.table.to_owned(), r.column.to_owned()))
        .collect();
    let missing: Vec<ContactColumn> = discovered.difference(&declared).cloned().collect();
    let stale: Vec<ContactColumn> = declared.difference(discovered).cloned().collect();
    (missing, stale)
}

/// Schema guard: every table column named `contact_id` / `*_contact_id` AND
/// every foreign key pointing to `contacts(id)` must appear in
/// `visibooks_store::contacts::CONTACT_REFERENCES` so `contact.merge` can never
/// miss a new referencing table.
#[tokio::test]
async fn every_contact_reference_is_handled_by_merge() {
    let Some(app) = TestApp::new().await else { return };

    let named_cols = sqlx::query(
        "SELECT c.relname AS table_name, a.attname AS column_name
         FROM pg_class c
         JOIN pg_namespace n ON n.oid = c.relnamespace
         JOIN pg_attribute a ON a.attrelid = c.oid
         WHERE n.nspname = 'public'
           AND c.relkind = 'r'
           AND a.attnum > 0
           AND NOT a.attisdropped
           AND (a.attname = 'contact_id' OR a.attname LIKE '%\\_contact\\_id' ESCAPE '\\')
         ORDER BY c.relname, a.attname",
    )
    .fetch_all(app.store.pool())
    .await
    .unwrap();

    let fk_cols = sqlx::query(
        "SELECT src.relname AS table_name, src_att.attname AS column_name
         FROM pg_constraint con
         JOIN pg_class src ON src.oid = con.conrelid
         JOIN pg_namespace src_ns ON src_ns.oid = src.relnamespace
         JOIN pg_class dst ON dst.oid = con.confrelid
         JOIN pg_namespace dst_ns ON dst_ns.oid = dst.relnamespace
         JOIN LATERAL unnest(con.conkey, con.confkey) AS cols(src_attnum, dst_attnum) ON true
         JOIN pg_attribute src_att ON src_att.attrelid = src.oid AND src_att.attnum = cols.src_attnum
         JOIN pg_attribute dst_att ON dst_att.attrelid = dst.oid AND dst_att.attnum = cols.dst_attnum
         WHERE con.contype = 'f'
           AND src_ns.nspname = 'public'
           AND dst_ns.nspname = 'public'
           AND dst.relname = 'contacts'
           AND dst_att.attname = 'id'
         ORDER BY src.relname, src_att.attname",
    )
    .fetch_all(app.store.pool())
    .await
    .unwrap();

    let mut discovered = BTreeSet::new();
    for r in named_cols.iter().chain(fk_cols.iter()) {
        discovered.insert((r.get::<String, _>("table_name"), r.get::<String, _>("column_name")));
    }

    assert!(
        discovered.contains(&("journal_entries".into(), "contact_id".into())),
        "expected journal_entries.contact_id in schema"
    );
    assert!(
        discovered.contains(&("journal_lines".into(), "contact_id".into())),
        "expected journal_lines.contact_id in schema"
    );
    assert!(
        discovered.contains(&("recurring_entry_lines".into(), "contact_id".into())),
        "expected recurring_entry_lines.contact_id in schema"
    );

    let (missing, stale) = diff_contact_references(&discovered);
    assert!(
        missing.is_empty(),
        "Schema has contact reference(s) missing from visibooks_store::contacts::CONTACT_REFERENCES: {missing:?}. Add one line per table to CONTACT_REFERENCES."
    );
    assert!(
        stale.is_empty(),
        "CONTACT_REFERENCES declares column(s) that do not exist in schema: {stale:?}"
    );

    // Self-check that an unmapped future column is caught.
    let mut with_unhandled = discovered.clone();
    with_unhandled.insert(("future_bills".into(), "contact_id".into()));
    let (missing_check, _) = diff_contact_references(&with_unhandled);
    assert_eq!(missing_check, vec![("future_bills".into(), "contact_id".into())]);
}

#[tokio::test]
async fn merge_preview_and_commit_moves_all_references_fills_blanks_masks_tax_id_and_deletes_merged() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 15, 12, 0, 0).unwrap());
    let owner = app.person("Alice").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Checking", "number": "1010", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let exp = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Disposal Expense", "number": "6100", "account_type": "expense", "sub_type": "other_expense" }),
    )
    .await;

    // Survivor is externally sourced with email set; other fillable fields are blank.
    let survivor = create_contact(
        &app,
        &owner,
        c,
        json!({
            "name": "Northwind Salvage",
            "contact_type": "vendor",
            "email": "orders@upstream.test",
            "source": "sync_erp",
            "external_id": "erp_vendor_35",
        }),
    )
    .await;
    let survivor_id: Uuid = survivor["id"].as_str().unwrap().parse().unwrap();

    // Merged is a manual duplicate carrying phone, raw tax_id, default expense account,
    // billing address, 1099 flag, and a conflicting email (which must NOT overwrite survivor's).
    let merged = create_contact(
        &app,
        &owner,
        c,
        json!({
            "name": "Northwind Salvage / CopperWorks",
            "contact_type": "vendor",
            "email": "ignored@duplicate.example",
            "phone": "555-010-2026",
            "tax_id": "12-3456789",
            "default_expense_account_id": exp,
            "billing_address": { "line1": "100 Harbor Way", "city": "Portland" },
            "is_1099_eligible": true,
        }),
    )
    .await;
    let merged_id: Uuid = merged["id"].as_str().unwrap().parse().unwrap();

    // 1. Journal entry in Jan 2026 (posted, then period closed!) with entry-level AND line-level contact_id.
    let closed_entry = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create",
            json!({
                "entry_date": "2026-01-15",
                "memo": "Jan haul",
                "contact_id": merged_id,
                "lines": [
                    { "account_id": exp, "side": "debit", "amount": 10_000, "contact_id": merged_id },
                    { "account_id": cash, "side": "credit", "amount": 10_000 },
                ]
            }),
        )
        .await,
    );
    let closed_entry_id = id_of(&closed_entry, "journal_entry");
    TestApp::ok(
        app.run(&owner, c, "journal.post", json!({ "id": closed_entry_id }))
            .await,
    );
    let periods = TestApp::ok(app.run(&owner, c, "period.list", empty()).await);
    let jan_period_id: Uuid = periods["periods"][0]["id"].as_str().unwrap().parse().unwrap();
    TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": jan_period_id })).await);

    // 2. Posted entry in Feb 2026 that is later reversed (covers both reversed entry & reversal entry/lines).
    let rev_orig = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create",
            json!({
                "entry_date": "2026-02-10",
                "memo": "Feb haul reversed",
                "contact_id": merged_id,
                "lines": [
                    { "account_id": exp, "side": "debit", "amount": 5_000, "contact_id": merged_id },
                    { "account_id": cash, "side": "credit", "amount": 5_000 },
                ]
            }),
        )
        .await,
    );
    let rev_orig_id = id_of(&rev_orig, "journal_entry");
    TestApp::ok(app.run(&owner, c, "journal.post", json!({ "id": rev_orig_id })).await);
    TestApp::ok(
        app.confirm(&owner, c, "journal.reverse", json!({ "id": rev_orig_id }))
            .await,
    );

    // 3. Draft journal entry with entry-level AND line-level contact_id.
    let draft_entry = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create",
            json!({
                "entry_date": "2026-03-05",
                "memo": "Draft haul",
                "contact_id": merged_id,
                "lines": [
                    { "account_id": exp, "side": "debit", "amount": 2_500, "contact_id": merged_id },
                    { "account_id": cash, "side": "credit", "amount": 2_500 },
                ]
            }),
        )
        .await,
    );
    let draft_entry_id = id_of(&draft_entry, "journal_entry");

    // 4. Recurring entry line referencing merged_id.
    TestApp::ok(
        app.run(
            &owner,
            c,
            "recurring.create",
            json!({
                "name": "Monthly Recycling",
                "frequency": "monthly",
                "posting_day": 1,
                "start_date": "2026-03-01",
                "lines": [
                    { "account_id": exp, "side": "debit", "amount": 7_500, "contact_id": merged_id },
                    { "account_id": cash, "side": "credit", "amount": 7_500 },
                ]
            }),
        )
        .await,
    );

    let merge_input = json!({
        "survivor_contact_id": survivor_id,
        "merged_contact_id": merged_id,
    });

    // Direct commit without confirm_token is refused.
    assert_eq!(
        code(app.run(&owner, c, "contact.merge", merge_input.clone()).await),
        "needs_confirmation"
    );

    // Preview returns the full report + confirm_token, masks tax_id, and touches nothing.
    let preview = TestApp::ok(app.preview(&owner, c, "contact.merge", merge_input.clone()).await);
    assert_eq!(preview["preview"], true);
    let token = preview["confirm_token"]
        .as_str()
        .expect("preview returns confirm_token")
        .to_owned();
    assert_eq!(preview["survivor"]["id"], survivor_id.to_string());
    assert_eq!(preview["survivor"]["email"], "orders@upstream.test");
    assert_eq!(preview["survivor"]["phone"], "555-010-2026");
    assert_eq!(preview["survivor"]["tax_id"], "****6789");
    assert_eq!(preview["survivor"]["is_1099_eligible"], true);
    assert_eq!(preview["merged"]["id"], merged_id.to_string());
    assert_eq!(preview["merged"]["tax_id"], "****6789");
    assert!(
        !preview.to_string().contains("12-3456789"),
        "preview must never expose raw tax_id: {preview}"
    );
    assert_eq!(
        preview["fills"],
        json!([
            "phone",
            "tax_id",
            "default_expense_account_id",
            "billing_address",
            "is_1099_eligible"
        ])
    );
    // closed_entry + rev_orig + draft_entry = 3 journal_entries (reversal entry has contact_id copied or not? check >= 3).
    let expected_je_moves = preview["moves"]["journal_entries"].as_u64().unwrap();
    let expected_jl_moves = preview["moves"]["journal_lines"].as_u64().unwrap();
    assert!(expected_je_moves >= 3, "preview moves: {}", preview["moves"]);
    assert!(expected_jl_moves >= 3, "preview moves: {}", preview["moves"]);
    assert_eq!(preview["moves"]["recurring_entry_lines"], 1);
    assert_eq!(preview["dropped_as_duplicate"], json!({}));

    // Verify preview rolled back everything.
    let still_merged = TestApp::ok(app.run(&owner, c, "contact.get", json!({ "id": merged_id })).await);
    assert_eq!(still_merged["contact"]["id"], merged_id.to_string());
    let still_survivor = TestApp::ok(app.run(&owner, c, "contact.get", json!({ "id": survivor_id })).await);
    assert!(still_survivor["contact"]["phone"].is_null());
    assert!(still_survivor["contact"]["tax_id"].is_null());
    assert_eq!(still_survivor["contact"]["is_1099_eligible"], false);

    // Commit with confirm_token.
    let committed = TestApp::ok(
        visibooks_server::commands::run(
            &app.state,
            &owner,
            c,
            "contact.merge",
            merge_input,
            visibooks_server::commands::Mode::Commit {
                confirm_token: Some(token),
            },
        )
        .await,
    );
    assert_eq!(committed["moves"], preview["moves"]);
    assert_eq!(committed["fills"], preview["fills"]);
    assert_eq!(committed["survivor"]["tax_id"], "****6789");
    assert!(
        !committed.to_string().contains("12-3456789"),
        "commit response must never expose raw tax_id: {committed}"
    );

    // Merged contact is deleted.
    assert_eq!(
        code(app.run(&owner, c, "contact.get", json!({ "id": merged_id })).await),
        "not_found"
    );

    // Survivor has filled fields, kept its own email, and stored raw tax_id (masked on read).
    let after = TestApp::ok(app.run(&owner, c, "contact.get", json!({ "id": survivor_id })).await);
    assert_eq!(after["contact"]["email"], "orders@upstream.test");
    assert_eq!(after["contact"]["phone"], "555-010-2026");
    assert_eq!(after["contact"]["tax_id"], "****6789");
    assert_eq!(after["contact"]["default_expense_account_id"], exp.to_string());
    assert_eq!(
        after["contact"]["billing_address"],
        json!({ "line1": "100 Harbor Way", "city": "Portland" })
    );
    assert_eq!(after["contact"]["is_1099_eligible"], true);
    assert!(
        after["summary"]["journal_entry_count"].as_u64().unwrap() >= 2,
        "survivor should inherit posted/reversed entries: {}",
        after["summary"]
    );

    {
        let mut tx = app.store.begin(c).await.unwrap();
        let stored = contacts::get_by_id(&mut tx, survivor_id).await.unwrap().unwrap();
        assert_eq!(stored.tax_id.as_deref(), Some("12-3456789"));
        let counts = contacts::reference_counts_for_contacts(&mut tx, &[survivor_id])
            .await
            .unwrap();
        assert_eq!(counts[&survivor_id]["journal_entries"], expected_je_moves);
        assert_eq!(counts[&survivor_id]["journal_lines"], expected_jl_moves);
        assert_eq!(counts[&survivor_id]["recurring_entry_lines"], 1);

        // Verify draft entry also moved.
        let draft_contact: Option<Uuid> = sqlx::query("SELECT contact_id FROM journal_entries WHERE id = $1")
            .bind(draft_entry_id)
            .fetch_one(&mut *tx)
            .await
            .unwrap()
            .get("contact_id");
        assert_eq!(draft_contact, Some(survivor_id));

        // Verify journal_lines immutability trigger STILL refuses non-contact edits on posted lines!
        let err = sqlx::query("UPDATE journal_lines SET amount_cents = 99999 WHERE journal_entry_id = $1")
            .bind(closed_entry_id)
            .execute(&mut *tx)
            .await
            .expect_err("posted line amount must remain immutable");
        assert!(
            err.to_string()
                .contains("cannot modify lines of a posted journal entry")
        );
        tx.rollback().await.ok();
    }

    // Verify contact.merged event exists and never leaks raw tax_id.
    let events = TestApp::ok(app.run(&owner, c, "event.list", empty()).await);
    let merge_events: Vec<&Value> = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "contact.merged")
        .collect();
    assert_eq!(merge_events.len(), 1);
    assert_eq!(
        merge_events[0]["payload"]["survivor_contact_id"],
        survivor_id.to_string()
    );
    assert_eq!(merge_events[0]["payload"]["merged_contact_id"], merged_id.to_string());
    assert_eq!(merge_events[0]["payload"]["survivor"]["tax_id"], "****6789");
    assert_eq!(merge_events[0]["payload"]["merged"]["tax_id"], "****6789");
    assert!(
        !merge_events[0].to_string().contains("12-3456789"),
        "contact.merged event must never contain raw tax_id: {}",
        merge_events[0]
    );

    // Ledger invariants remain healthy after contact merge.
    let inv = TestApp::ok(app.run(&owner, c, "ledger.check_invariants", empty()).await);
    assert_eq!(inv["ok"], true);
}

#[tokio::test]
async fn merge_refuses_self_external_sources_cross_company_and_unauthorized_callers() {
    let Some(app) = TestApp::new().await else { return };
    let alice = app.person("Alice").await;
    let bob = app.person("Bob").await;
    let viewer = app.person("Viewer").await;
    let c1 = app.company(&alice).await;
    let c2 = app.company(&bob).await;
    app.grant(c1, &viewer, Role::Viewer).await;
    let (read_agent, _) = app.agent(c1, &alice, &[Permission::Read]).await;
    let (prep_agent, _) = app.agent(c1, &alice, &[Permission::Read, Permission::Prepare]).await;

    let manual = create_contact(
        &app,
        &alice,
        c1,
        json!({ "name": "Northwind Salvage / CopperWorks", "contact_type": "vendor" }),
    )
    .await;
    let manual_id: Uuid = manual["id"].as_str().unwrap().parse().unwrap();

    let manual_2 = create_contact(
        &app,
        &alice,
        c1,
        json!({ "name": "Northwind Salvage Dup", "contact_type": "vendor" }),
    )
    .await;
    let manual_2_id: Uuid = manual_2["id"].as_str().unwrap().parse().unwrap();

    let synced = create_contact(
        &app,
        &alice,
        c1,
        json!({
            "name": "Northwind Salvage",
            "contact_type": "vendor",
            "source": "sync_erp",
            "external_id": "erp_vendor_35",
        }),
    )
    .await;
    let synced_id: Uuid = synced["id"].as_str().unwrap().parse().unwrap();

    let synced_2 = create_contact(
        &app,
        &alice,
        c1,
        json!({
            "name": "Northwind Salvage East",
            "contact_type": "vendor",
            "source": "jobber",
            "external_id": "jobber_99",
        }),
    )
    .await;
    let synced_2_id: Uuid = synced_2["id"].as_str().unwrap().parse().unwrap();

    let source_only = create_contact(
        &app,
        &alice,
        c1,
        json!({ "name": "Source Only Vendor", "contact_type": "vendor", "source": "sync_erp" }),
    )
    .await;
    let source_only_id: Uuid = source_only["id"].as_str().unwrap().parse().unwrap();

    let ext_id_only = create_contact(
        &app,
        &alice,
        c1,
        json!({ "name": "ExtId Only Vendor", "contact_type": "vendor", "external_id": "ext-42" }),
    )
    .await;
    let ext_id_only_id: Uuid = ext_id_only["id"].as_str().unwrap().parse().unwrap();

    let stranger = create_contact(
        &app,
        &bob,
        c2,
        json!({ "name": "Northwind Salvage", "contact_type": "vendor" }),
    )
    .await;
    let stranger_id: Uuid = stranger["id"].as_str().unwrap().parse().unwrap();

    // 1. Self-merge refused with same_contact.
    assert_eq!(
        code(
            app.preview(
                &alice,
                c1,
                "contact.merge",
                json!({ "survivor_contact_id": manual_id, "merged_contact_id": manual_id }),
            )
            .await
        ),
        "same_contact"
    );

    // 2. Destroying an externally-sourced contact is refused with swap-direction hint.
    let err = app
        .preview(
            &alice,
            c1,
            "contact.merge",
            json!({ "survivor_contact_id": manual_id, "merged_contact_id": synced_id }),
        )
        .await
        .expect_err("must refuse destroying external contact");
    assert_eq!(err.code(), "external_contact_would_be_destroyed");
    assert!(
        err.to_string().contains(&format!("keep {synced_id}")),
        "hint should suggest keeping synced contact: {err}"
    );
    assert!(
        err.to_string().contains(&format!("merge {manual_id}")),
        "hint should suggest merging manual contact into synced: {err}"
    );
    // Synced contact still exists.
    TestApp::ok(app.run(&alice, c1, "contact.get", json!({ "id": synced_id })).await);

    // 3. Source-only or external_id-only on merged contact are also refused.
    assert_eq!(
        code(
            app.preview(
                &alice,
                c1,
                "contact.merge",
                json!({ "survivor_contact_id": manual_id, "merged_contact_id": source_only_id }),
            )
            .await
        ),
        "external_contact_would_be_destroyed"
    );
    assert_eq!(
        code(
            app.preview(
                &alice,
                c1,
                "contact.merge",
                json!({ "survivor_contact_id": manual_id, "merged_contact_id": ext_id_only_id }),
            )
            .await
        ),
        "external_contact_would_be_destroyed"
    );

    // 4. Both externally sourced -> refused with fix-upstream hint.
    let both_err = app
        .preview(
            &alice,
            c1,
            "contact.merge",
            json!({ "survivor_contact_id": synced_id, "merged_contact_id": synced_2_id }),
        )
        .await
        .expect_err("must refuse when both are external");
    assert_eq!(both_err.code(), "external_contact_would_be_destroyed");
    assert!(
        both_err.to_string().contains("both contacts are externally sourced"),
        "expected both-external hint: {both_err}"
    );
    assert!(
        both_err.to_string().contains("fix it upstream"),
        "expected upstream hint: {both_err}"
    );

    // 5. Cross-company contact reads as not_found under RLS.
    assert_eq!(
        code(
            app.preview(
                &alice,
                c1,
                "contact.merge",
                json!({ "survivor_contact_id": synced_id, "merged_contact_id": stranger_id }),
            )
            .await
        ),
        "not_found"
    );
    assert_eq!(
        code(
            app.preview(
                &alice,
                c1,
                "contact.merge",
                json!({ "survivor_contact_id": stranger_id, "merged_contact_id": manual_id }),
            )
            .await
        ),
        "not_found"
    );
    assert_eq!(
        code(
            app.preview(
                &alice,
                c1,
                "contact.merge",
                json!({ "survivor_contact_id": synced_id, "merged_contact_id": Uuid::now_v7() }),
            )
            .await
        ),
        "not_found"
    );

    // 6. Permissions: Viewer and read-only agent cannot merge; Prepare agent CAN preview and commit.
    assert_eq!(
        code(
            app.preview(
                &viewer,
                c1,
                "contact.merge",
                json!({ "survivor_contact_id": synced_id, "merged_contact_id": manual_2_id }),
            )
            .await
        ),
        "forbidden"
    );
    assert_eq!(
        code(
            app.preview(
                &read_agent,
                c1,
                "contact.merge",
                json!({ "survivor_contact_id": synced_id, "merged_contact_id": manual_2_id }),
            )
            .await
        ),
        "mutation_not_authorized"
    );

    let agent_res = TestApp::ok(
        app.confirm(
            &prep_agent,
            c1,
            "contact.merge",
            json!({ "survivor_contact_id": synced_id, "merged_contact_id": manual_2_id }),
        )
        .await,
    );
    assert_eq!(agent_res["survivor"]["id"], synced_id.to_string());
    assert_eq!(agent_res["merged"]["id"], manual_2_id.to_string());
    assert!(agent_res["mutation_decision_id"].is_string());
    assert_eq!(
        code(app.run(&alice, c1, "contact.get", json!({ "id": manual_2_id })).await),
        "not_found"
    );
}

#[tokio::test]
async fn duplicates_and_fuzzy_list_match_rails_rules_and_include_reference_counts() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 15, 12, 0, 0).unwrap());
    let owner = app.person("Alice").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Checking", "number": "1010", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let exp = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Disposal Expense", "number": "6100", "account_type": "expense", "sub_type": "other_expense" }),
    )
    .await;

    let synced = create_contact(
        &app,
        &owner,
        c,
        json!({
            "name": "Northwind Salvage",
            "contact_type": "vendor",
            "email": "orders@upstream.test",
            "tax_id": "12-3456789",
            "source": "sync_erp",
            "external_id": "erp_vendor_35",
        }),
    )
    .await;
    let synced_id: Uuid = synced["id"].as_str().unwrap().parse().unwrap();

    let inbox_copy = create_contact(
        &app,
        &owner,
        c,
        json!({
            "name": "Northwind Salvage / CopperWorks",
            "contact_type": "vendor",
            "phone": "555-010-2026",
        }),
    )
    .await;
    let inbox_id: Uuid = inbox_copy["id"].as_str().unwrap().parse().unwrap();

    let cedar_1 = create_contact(
        &app,
        &owner,
        c,
        json!({ "name": "Cedar Storage", "contact_type": "vendor" }),
    )
    .await;
    let cedar_2 = create_contact(
        &app,
        &owner,
        c,
        json!({ "name": "Cedar-Storage", "contact_type": "vendor" }),
    )
    .await;

    // Short names (< 4) and short containment (< 6) must NOT be grouped.
    create_contact(&app, &owner, c, json!({ "name": "AB", "contact_type": "vendor" })).await;
    create_contact(&app, &owner, c, json!({ "name": "A-B", "contact_type": "vendor" })).await;
    create_contact(&app, &owner, c, json!({ "name": "Acme", "contact_type": "customer" })).await;
    create_contact(
        &app,
        &owner,
        c,
        json!({ "name": "Acme Optical", "contact_type": "customer" }),
    )
    .await;

    // Archived duplicate is excluded unless include_archived = true.
    let archived_cedar = create_contact(
        &app,
        &owner,
        c,
        json!({ "name": "CedarStorage", "contact_type": "vendor" }),
    )
    .await;
    let archived_cedar_id: Uuid = archived_cedar["id"].as_str().unwrap().parse().unwrap();
    TestApp::ok(
        app.run(&owner, c, "contact.archive", json!({ "id": archived_cedar_id }))
            .await,
    );

    // Attach references so counts are non-zero:
    // - synced: 1 journal_entry + 1 recurring_entry_line
    // - inbox_copy: 2 journal_lines
    TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create",
            json!({
                "entry_date": "2026-03-01",
                "contact_id": synced_id,
                "lines": [
                    { "account_id": exp, "side": "debit", "amount": 1_000, "contact_id": inbox_id },
                    { "account_id": cash, "side": "credit", "amount": 1_000, "contact_id": inbox_id },
                ]
            }),
        )
        .await,
    );
    TestApp::ok(
        app.run(
            &owner,
            c,
            "recurring.create",
            json!({
                "name": "Monthly Synced",
                "frequency": "monthly",
                "posting_day": 1,
                "start_date": "2026-03-01",
                "lines": [
                    { "account_id": exp, "side": "debit", "amount": 2_000, "contact_id": synced_id },
                    { "account_id": cash, "side": "credit", "amount": 2_000 },
                ]
            }),
        )
        .await,
    );

    // 1. No query -> duplicate groups with counts, never exposing tax_id.
    let dupes = TestApp::ok(app.run(&owner, c, "contact.duplicates", empty()).await);
    assert_eq!(dupes["count"], 2);
    assert!(
        !dupes.to_string().contains("12-3456789") && !dupes.to_string().contains("tax_id"),
        "contact.duplicates must never return tax_id: {dupes}"
    );
    let groups: Vec<Vec<String>> = dupes["duplicate_groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| {
            let mut names: Vec<String> = g
                .as_array()
                .unwrap()
                .iter()
                .map(|c| c["name"].as_str().unwrap().to_owned())
                .collect();
            names.sort();
            names
        })
        .collect();
    assert_eq!(
        groups,
        vec![
            vec!["Cedar Storage".to_owned(), "Cedar-Storage".to_owned()],
            vec![
                "Northwind Salvage".to_owned(),
                "Northwind Salvage / CopperWorks".to_owned()
            ],
        ]
    );
    let aaa_group = &dupes["duplicate_groups"][1];
    assert_eq!(aaa_group[0]["id"], synced_id.to_string());
    assert_eq!(aaa_group[0]["source"], "sync_erp");
    assert_eq!(aaa_group[0]["counts"]["journal_entries"], 1);
    assert_eq!(aaa_group[0]["counts"]["journal_lines"], 0);
    assert_eq!(aaa_group[0]["counts"]["recurring_entry_lines"], 1);
    assert_eq!(aaa_group[1]["id"], inbox_id.to_string());
    assert_eq!(aaa_group[1]["counts"]["journal_entries"], 0);
    assert_eq!(aaa_group[1]["counts"]["journal_lines"], 2);
    assert_eq!(aaa_group[1]["counts"]["recurring_entry_lines"], 0);

    // include_archived brings the archived Cedar Storage into the exact Cedar group (size 3).
    let with_arch = TestApp::ok(
        app.run(&owner, c, "contact.duplicates", json!({ "include_archived": true }))
            .await,
    );
    let cedar_group = with_arch["duplicate_groups"][0].as_array().unwrap();
    assert_eq!(cedar_group.len(), 3);
    assert!(cedar_group.iter().any(|r| r["id"] == cedar_1["id"]));
    assert!(cedar_group.iter().any(|r| r["id"] == cedar_2["id"]));
    assert!(
        cedar_group
            .iter()
            .any(|r| r["id"] == archived_cedar_id.to_string() && r["archived"] == true)
    );

    // Filter by type: customer has no duplicate groups (Acme vs Acme Optical is < 6 chars).
    let cust_dupes = TestApp::ok(
        app.run(&owner, c, "contact.duplicates", json!({ "type": "customer" }))
            .await,
    );
    assert_eq!(cust_dupes["count"], 0);

    // 2. Query literal match returns both AAA records with counts and match="literal".
    let lit = TestApp::ok(
        app.run(&owner, c, "contact.duplicates", json!({ "query": "Northwind Salvage" }))
            .await,
    );
    assert_eq!(lit["query"], "Northwind Salvage");
    assert_eq!(lit["count"], 2);
    let lit_rows = lit["contacts"].as_array().unwrap();
    assert_eq!(lit_rows[0]["id"], synced_id.to_string());
    assert_eq!(lit_rows[0]["match"], "literal");
    assert_eq!(lit_rows[0]["counts"]["journal_entries"], 1);
    assert_eq!(lit_rows[1]["id"], inbox_id.to_string());
    assert_eq!(lit_rows[1]["match"], "literal");
    assert_eq!(lit_rows[1]["counts"]["journal_lines"], 2);

    // 3. Query fuzzy match reaches "Northwind Salvage / CopperWorks" from "Copper Works".
    let fuzzy = TestApp::ok(
        app.run(&owner, c, "contact.duplicates", json!({ "query": "Copper Works" }))
            .await,
    );
    assert_eq!(fuzzy["count"], 1);
    assert_eq!(fuzzy["contacts"][0]["id"], inbox_id.to_string());
    assert_eq!(fuzzy["contacts"][0]["match"], "fuzzy");

    // 4. contact.list query also finds the fuzzy containment match and omits tax_id.
    let list_fuzzy = TestApp::ok(
        app.run(&owner, c, "contact.list", json!({ "query": "Copper Works" }))
            .await,
    );
    let list_rows = list_fuzzy["contacts"].as_array().unwrap();
    assert_eq!(list_rows.len(), 1);
    assert_eq!(list_rows[0]["id"], inbox_id.to_string());
    assert!(list_rows[0].get("tax_id").is_none());

    // 5. Limit bounds are validated.
    let limited = TestApp::ok(app.run(&owner, c, "contact.duplicates", json!({ "limit": 1 })).await);
    assert_eq!(limited["count"], 1);
    assert_eq!(
        code(app.run(&owner, c, "contact.duplicates", json!({ "limit": 0 })).await),
        "invalid_input"
    );
    assert_eq!(
        code(app.run(&owner, c, "contact.duplicates", json!({ "limit": 101 })).await),
        "invalid_input"
    );
}

#[tokio::test]
async fn mcp_find_contacts_and_merge_contacts_verbs() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 15, 12, 0, 0).unwrap());
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Checking", "number": "1010", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let exp = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Supplies", "number": "6200", "account_type": "expense", "sub_type": "other_expense" }),
    )
    .await;

    let synced = create_contact(
        &app,
        &owner,
        c,
        json!({
            "name": "Northwind Salvage",
            "contact_type": "vendor",
            "email": "orders@upstream.test",
            "source": "sync_erp",
            "external_id": "erp_vendor_35",
        }),
    )
    .await;
    let synced_id: Uuid = synced["id"].as_str().unwrap().parse().unwrap();

    let inbox_copy = create_contact(
        &app,
        &owner,
        c,
        json!({
            "name": "Northwind Salvage / CopperWorks",
            "contact_type": "vendor",
            "phone": "555-010-2026",
        }),
    )
    .await;
    let inbox_id: Uuid = inbox_copy["id"].as_str().unwrap().parse().unwrap();

    TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create",
            json!({
                "entry_date": "2026-03-01",
                "contact_id": inbox_id,
                "lines": [
                    { "account_id": exp, "side": "debit", "amount": 4_000 },
                    { "account_id": cash, "side": "credit", "amount": 4_000 },
                ]
            }),
        )
        .await,
    );

    let (_, read_key) = app.agent(c, &owner, &[Permission::Read]).await;
    let (_, prep_key) = app.agent(c, &owner, &[Permission::Read, Permission::Prepare]).await;

    // Read agent sees find_contacts (read-only) and NOT merge_contacts.
    let read_list = mcp(
        &app,
        &read_key,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
    )
    .await;
    let read_tools = read_list["result"]["tools"].as_array().unwrap();
    let find_tool = read_tools
        .iter()
        .find(|t| t["name"] == "find_contacts")
        .expect("find_contacts should be listed for read agent");
    assert_eq!(find_tool["annotations"]["readOnlyHint"], true);
    assert_eq!(find_tool["inputSchema"]["properties"]["entity"]["type"], "string");
    assert!(find_tool["inputSchema"]["properties"]["q"].is_object());
    assert!(
        !read_tools.iter().any(|t| t["name"] == "merge_contacts"),
        "read agent must not see merge_contacts"
    );

    // Prepare agent sees merge_contacts with dry_run default=true and confirm_token.
    let prep_list = mcp(
        &app,
        &prep_key,
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
    )
    .await;
    let prep_tools = prep_list["result"]["tools"].as_array().unwrap();
    let merge_tool = prep_tools
        .iter()
        .find(|t| t["name"] == "merge_contacts")
        .expect("merge_contacts should be listed for prepare agent");
    assert_eq!(merge_tool["annotations"]["readOnlyHint"], false);
    assert_eq!(merge_tool["inputSchema"]["properties"]["dry_run"]["default"], true);
    assert_eq!(
        merge_tool["inputSchema"]["properties"]["confirm_token"]["type"],
        "string"
    );

    // 1. find_contacts with no q returns duplicate_groups (ignoring legacy entity param).
    let found_groups = mcp(
        &app,
        &read_key,
        json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": { "name": "find_contacts", "arguments": { "entity": "Legacy Co" } }
        }),
    )
    .await;
    assert_eq!(found_groups["result"]["structuredContent"]["count"], 1);
    assert_eq!(
        found_groups["result"]["structuredContent"]["duplicate_groups"][0]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // 2. find_contacts with Rails `q` and `contact_type` returns fuzzy match with counts.
    let found_fuzzy = mcp(
        &app,
        &read_key,
        json!({
            "jsonrpc": "2.0", "id": 4, "method": "tools/call",
            "params": {
                "name": "find_contacts",
                "arguments": { "entity": "Legacy Co", "q": "Copper Works", "contact_type": "vendor" }
            }
        }),
    )
    .await;
    let sc = &found_fuzzy["result"]["structuredContent"];
    assert_eq!(sc["count"], 1);
    assert_eq!(sc["contacts"][0]["id"], inbox_id.to_string());
    assert_eq!(sc["contacts"][0]["match"], "fuzzy");
    assert_eq!(sc["contacts"][0]["counts"]["journal_entries"], 1);

    // 3. Read agent calling merge_contacts is refused.
    let read_merge = mcp(
        &app,
        &read_key,
        json!({
            "jsonrpc": "2.0", "id": 5, "method": "tools/call",
            "params": {
                "name": "merge_contacts",
                "arguments": { "survivor_contact_id": synced_id, "merged_contact_id": inbox_id }
            }
        }),
    )
    .await;
    assert_eq!(parse_mcp_tool_error(&read_merge)["code"], "mutation_not_authorized");

    // 4. merge_contacts dry-runs by default (no dry_run/preview arg): returns report + confirm_token, touches nothing.
    let dry = mcp(
        &app,
        &prep_key,
        json!({
            "jsonrpc": "2.0", "id": 6, "method": "tools/call",
            "params": {
                "name": "merge_contacts",
                "arguments": {
                    "entity": "Legacy Co",
                    "survivor_contact_id": synced_id,
                    "merged_contact_id": inbox_id
                }
            }
        }),
    )
    .await;
    let dry_sc = &dry["result"]["structuredContent"];
    assert_eq!(dry_sc["preview"], true);
    assert_eq!(dry_sc["moves"]["journal_entries"], 1);
    assert_eq!(dry_sc["fills"], json!(["phone"]));
    let token = dry_sc["confirm_token"]
        .as_str()
        .expect("dry run returns confirm_token")
        .to_owned();
    // Merged contact still exists after dry run.
    TestApp::ok(app.run(&owner, c, "contact.get", json!({ "id": inbox_id })).await);

    // 5. merge_contacts with dry_run=false but no confirm_token is refused with needs_confirmation.
    let no_tok = mcp(
        &app,
        &prep_key,
        json!({
            "jsonrpc": "2.0", "id": 7, "method": "tools/call",
            "params": {
                "name": "merge_contacts",
                "arguments": {
                    "survivor_contact_id": synced_id,
                    "merged_contact_id": inbox_id,
                    "dry_run": false
                }
            }
        }),
    )
    .await;
    assert_eq!(parse_mcp_tool_error(&no_tok)["code"], "needs_confirmation");

    // 6. merge_contacts with dry_run=false and confirm_token executes the merge.
    let live = mcp(
        &app,
        &prep_key,
        json!({
            "jsonrpc": "2.0", "id": 8, "method": "tools/call",
            "params": {
                "name": "merge_contacts",
                "arguments": {
                    "entity": "Legacy Co",
                    "survivor_contact_id": synced_id,
                    "merged_contact_id": inbox_id,
                    "dry_run": false,
                    "confirm_token": token
                }
            }
        }),
    )
    .await;
    let live_sc = &live["result"]["structuredContent"];
    assert!(live_sc.get("preview").is_none());
    assert_eq!(live_sc["moves"]["journal_entries"], 1);
    assert_eq!(live_sc["fills"], json!(["phone"]));
    assert_eq!(live_sc["survivor"]["phone"], "555-010-2026");
    assert_eq!(live_sc["survivor"]["email"], "orders@upstream.test");
    assert!(live_sc["mutation_decision_id"].is_string());

    // Merged contact is gone and survivor now holds the moved entry.
    assert_eq!(
        code(app.run(&owner, c, "contact.get", json!({ "id": inbox_id })).await),
        "not_found"
    );
}

/// Issue #282 part 3: `contact.merge` remains allowed when the merged contact
/// is referenced by journal entries or lines in closed periods (unlike
/// `journal.set_contact`, which refuses with `period_closed`), and explicitly
/// reports how many closed-period entries and lines are reassigned in both its
/// preview and its `contact.merged` audit event.
#[tokio::test]
async fn merge_contact_in_closed_period_allowed_and_reports_closed_period_counts() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 15, 12, 0, 0).unwrap());
    let owner = app.person("Alice").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Checking", "number": "1010", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let exp = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Freight Expense", "number": "6200", "account_type": "expense", "sub_type": "other_expense" }),
    )
    .await;

    let survivor = create_contact(
        &app,
        &owner,
        c,
        json!({ "name": "Cascadia Freight Co", "contact_type": "vendor" }),
    )
    .await;
    let survivor_id: Uuid = survivor["id"].as_str().unwrap().parse().unwrap();

    let merged = create_contact(
        &app,
        &owner,
        c,
        json!({ "name": "Cascadia Freight Dup", "contact_type": "vendor" }),
    )
    .await;
    let merged_id: Uuid = merged["id"].as_str().unwrap().parse().unwrap();

    // Closed-period entry #1: entry-level contact_id + 2 lines with line-level contact_id.
    let closed_e1 = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                c,
                "journal.create",
                json!({
                    "entry_date": "2026-01-10",
                    "memo": "Jan shipment A",
                    "contact_id": merged_id,
                    "lines": [
                        { "account_id": exp, "side": "debit", "amount": 6_000, "contact_id": merged_id },
                        { "account_id": exp, "side": "debit", "amount": 4_000, "contact_id": merged_id },
                        { "account_id": cash, "side": "credit", "amount": 10_000 },
                    ],
                }),
            )
            .await,
        ),
        "journal_entry",
    );
    TestApp::ok(app.run(&owner, c, "journal.post", json!({ "id": closed_e1 })).await);

    // Closed-period entry #2: no entry-level contact_id, 1 line with line-level contact_id.
    let closed_e2 = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                c,
                "journal.create",
                json!({
                    "entry_date": "2026-01-20",
                    "memo": "Jan shipment B",
                    "lines": [
                        { "account_id": exp, "side": "debit", "amount": 5_000, "contact_id": merged_id },
                        { "account_id": cash, "side": "credit", "amount": 5_000 },
                    ],
                }),
            )
            .await,
        ),
        "journal_entry",
    );
    TestApp::ok(app.run(&owner, c, "journal.post", json!({ "id": closed_e2 })).await);

    // Close January 2026.
    let periods = TestApp::ok(app.run(&owner, c, "period.list", empty()).await);
    let jan_period_id: Uuid = periods["periods"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["start_date"] == "2026-01-01")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": jan_period_id })).await);

    // Direct contact reassignment in a closed period is refused by journal.set_contact.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "journal.set_contact",
                json!({ "id": closed_e1, "contact_id": survivor_id }),
            )
            .await
        ),
        "period_closed"
    );

    // Open-period entry in Feb 2026: 1 entry + 1 line (must NOT inflate closed_period_moves).
    let open_e = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                c,
                "journal.create",
                json!({
                    "entry_date": "2026-02-12",
                    "memo": "Feb shipment",
                    "contact_id": merged_id,
                    "lines": [
                        { "account_id": exp, "side": "debit", "amount": 8_000, "contact_id": merged_id },
                        { "account_id": cash, "side": "credit", "amount": 8_000 },
                    ],
                }),
            )
            .await,
        ),
        "journal_entry",
    );
    TestApp::ok(app.run(&owner, c, "journal.post", json!({ "id": open_e })).await);

    let tb_before = TestApp::ok(
        app.run(&owner, c, "report.trial_balance", json!({ "as_of": "2026-01-31" }))
            .await,
    );

    let merge_input = json!({
        "survivor_contact_id": survivor_id,
        "merged_contact_id": merged_id,
    });

    // Preview shows exact closed-period counts (1 entry, 3 lines) separately from total moves (2 entries, 4 lines).
    let preview = TestApp::ok(app.preview(&owner, c, "contact.merge", merge_input.clone()).await);
    assert_eq!(preview["preview"], true);
    assert_eq!(preview["moves"]["journal_entries"], 2);
    assert_eq!(preview["moves"]["journal_lines"], 4);
    assert_eq!(
        preview["closed_period_moves"],
        json!({ "journal_entries": 1, "journal_lines": 3 })
    );
    let token = preview["confirm_token"].as_str().unwrap().to_owned();

    // Preview rolled back: closed_e1 still points to merged_id.
    let before_commit = TestApp::ok(app.run(&owner, c, "journal.get", json!({ "id": closed_e1 })).await);
    assert_eq!(before_commit["journal_entry"]["contact_id"], merged_id.to_string());

    // Commit succeeds and returns the same closed_period_moves counts.
    let committed = TestApp::ok(
        visibooks_server::commands::run(
            &app.state,
            &owner,
            c,
            "contact.merge",
            merge_input,
            visibooks_server::commands::Mode::Commit {
                confirm_token: Some(token),
            },
        )
        .await,
    );
    assert_eq!(
        committed["closed_period_moves"],
        json!({ "journal_entries": 1, "journal_lines": 3 })
    );

    // Closed-period entry & lines now point to survivor_id while trial balance amounts are unchanged.
    let after_e1 = TestApp::ok(app.run(&owner, c, "journal.get", json!({ "id": closed_e1 })).await);
    assert_eq!(after_e1["journal_entry"]["contact_id"], survivor_id.to_string());
    let after_e2 = TestApp::ok(app.run(&owner, c, "journal.get", json!({ "id": closed_e2 })).await);
    assert_eq!(
        after_e2["journal_entry"]["lines"][0]["contact_id"],
        survivor_id.to_string()
    );
    let tb_after = TestApp::ok(
        app.run(&owner, c, "report.trial_balance", json!({ "as_of": "2026-01-31" }))
            .await,
    );
    assert_eq!(tb_after["accounts"], tb_before["accounts"]);

    // The contact.merged audit event records closed_period_moves.
    let events = TestApp::ok(app.run(&owner, c, "event.list", empty()).await);
    let merge_event = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "contact.merged" && e["payload"]["merged_contact_id"] == merged_id.to_string())
        .expect("contact.merged event");
    assert_eq!(
        merge_event["payload"]["closed_period_moves"],
        json!({ "journal_entries": 1, "journal_lines": 3 })
    );

    // Merging a contact only used in an open period reports zero closed_period_moves.
    let open_dup = create_contact(
        &app,
        &owner,
        c,
        json!({ "name": "Cascadia Freight Open Dup", "contact_type": "vendor" }),
    )
    .await;
    let open_dup_id: Uuid = open_dup["id"].as_str().unwrap().parse().unwrap();
    let open_only_e = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                c,
                "journal.create",
                json!({
                    "entry_date": "2026-02-18",
                    "memo": "Feb only",
                    "contact_id": open_dup_id,
                    "lines": [
                        { "account_id": exp, "side": "debit", "amount": 2_000, "contact_id": open_dup_id },
                        { "account_id": cash, "side": "credit", "amount": 2_000 },
                    ],
                }),
            )
            .await,
        ),
        "journal_entry",
    );
    TestApp::ok(app.run(&owner, c, "journal.post", json!({ "id": open_only_e })).await);

    let open_merge_input = json!({
        "survivor_contact_id": survivor_id,
        "merged_contact_id": open_dup_id,
    });
    let open_preview = TestApp::ok(app.preview(&owner, c, "contact.merge", open_merge_input.clone()).await);
    assert_eq!(
        open_preview["closed_period_moves"],
        json!({ "journal_entries": 0, "journal_lines": 0 })
    );
    let open_committed = TestApp::ok(app.confirm(&owner, c, "contact.merge", open_merge_input).await);
    assert_eq!(
        open_committed["closed_period_moves"],
        json!({ "journal_entries": 0, "journal_lines": 0 })
    );

    let inv = TestApp::ok(app.run(&owner, c, "ledger.check_invariants", empty()).await);
    assert_eq!(inv["ok"], true);
}
